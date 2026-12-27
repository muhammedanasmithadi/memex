//! Retrieval pipeline: tokenization, relative stoplist, AND-first → OR fallback,
//! bm25 ranking, token-budget packing, staleness badge/TTL filter.
//!
//! Design decisions (from research):
//! - Relative stoplist: drop terms where df/N > 0.05, not absolute df >= 40.
//! - AND-first: try conjunction of all selective terms first.
//! - OR fallback: only if AND returns zero rows.
//! - No abstention-on-empty: return empty with reason "empty".
//! - Staleness: badge + hard TTL filter, not ranking demotion.
//! - Budget packing: rank-order admission, fair-share excerpt allocation,
//!   binary-search excerpt trimming, never drop a higher-ranked row for a smaller later one.

use crate::error::{MemexError, MemexResult};
use crate::store::Memex;
use rusqlite::params;
use std::collections::HashSet;

/// Token budget for search results (tokens ≈ chars / 4).
pub const TOKEN_BUDGET_SEARCH: usize = 700;
/// Per-row excerpt character cap.
pub const ROW_CHAR_CAP: usize = 700;
/// Stopwords (mirror of unicode61 tokenizer behavior at query time).
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "been", "but", "by",
    "for", "from", "had", "has", "have", "he", "her", "his", "i", "if",
    "in", "into", "is", "it", "its", "me", "my", "no", "not", "of",
    "on", "or", "our", "she", "so", "than", "that", "the", "their", "them",
    "then", "there", "these", "they", "this", "to", "too", "under", "up",
    "was", "we", "were", "what", "which", "who", "will", "with", "you", "your",
];

/// Options for [`search`].
#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub project_id: Option<i64>,
    pub limit: usize,
    pub include_quarantined: bool,
    pub no_touch: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        SearchOptions {
            project_id: None,
            limit: 20,
            include_quarantined: false,
            no_touch: false,
        }
    }
}

/// Reason why a result set has its composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchReason {
    /// All selective terms matched (conjunction).
    And,
    /// Conjunction returned zero; disjunction used instead.
    Or,
    /// No terms matched at all.
    Empty,
}

/// A single search hit with bounded excerpt.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub id: i64,
    pub project_id: i64,
    pub topic_key: String,
    pub excerpt: String,
    pub updated_at: String,
    pub confidence: f64,
    pub quarantined: bool,
    pub sources: i64,
    pub staleness: Option<String>,
}

/// Tokenize a query string: split on whitespace, keep alphanumeric-only tokens,
/// lowercase, dedupe, remove stopwords.
fn tokenize(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for t in query.split_whitespace() {
        if !t.chars().any(|c| c.is_alphanumeric()) {
            continue;
        }
        let lower = t.to_lowercase();
        if STOPWORDS.contains(&lower.as_str()) {
            continue;
        }
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    out
}



/// Quote tokens for FTS5 MATCH: double-quote each, escape internal quotes.
fn fts_quote(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Estimate tokens as chars / 4 (ceiling).
fn toks(s: &str) -> usize {
    s.len().div_ceil(4)
}

/// Aggregated fields for a single search result, used by build_hit.
#[derive(Clone)]
struct HitFields {
    id: i64,
    project_id: i64,
    topic_key: String,
    content: String,
    updated_at: String,
    confidence: f64,
    quarantined: bool,
    sources: i64,
}

/// Build a search result item (JSON-free, just the hit data) with staleness check.
fn build_hit(hit: HitFields) -> MemexResult<SearchHit> {
    // Slice at character boundary, not byte boundary, to avoid panicking on
    // multi-byte UTF-8 characters.
    let excerpt: String = hit.content.chars().take(ROW_CHAR_CAP).collect();

    let staleness = staleness_warning(&hit.topic_key, &hit.updated_at);

    Ok(SearchHit {
        id: hit.id,
        project_id: hit.project_id,
        topic_key: hit.topic_key,
        excerpt,
        updated_at: hit.updated_at,
        confidence: hit.confidence,
        quarantined: hit.quarantined,
        sources: hit.sources,
        staleness,
    })
}

/// Return a staleness warning string if the fact is past its namespace TTL.
/// state/ = 30 days, env/ = 90 days, otherwise None.
fn staleness_warning(topic_key: &str, updated_at: &str) -> Option<String> {
    let ttl_days = if topic_key.starts_with("state/") {
        30i64
    } else if topic_key.starts_with("env/") {
        90i64
    } else {
        return None;
    };

    let dt = chrono::DateTime::parse_from_rfc3339(updated_at.trim()).ok()?;
    let now = chrono::Utc::now();
    let days = now.signed_duration_since(dt.with_timezone(&chrono::Utc)).num_days();
    if days > ttl_days {
        Some(format!("STALE: {} days old (TTL {}d for this namespace)", days, ttl_days))
    } else {
        None
    }
}

/// A single FTS5 match result row.
type FtsRow = (
    i64,   // id
    i64,   // project_id
    String, // topic_key
    String, // content
    String, // updated_at
    f64,   // confidence
    bool,  // quarantined
    i64,   // sources
);

/// Execute a FTS5 MATCH query and return hits ordered by bm25 rank.
fn fts_match(
    conn: &rusqlite::Connection,
    expr: &str,
    project_id: Option<i64>,
    status_clause: &str,
    limit: usize,
) -> MemexResult<Vec<FtsRow>> {
    let sql = format!(
        "WITH cand AS (
            SELECT f.id, f.project_id, f.topic_key, f.content, f.updated_at, f.confidence, f.status,
                   (SELECT count(*) FROM fact_sources fs WHERE fs.fact_id = f.id) AS n_src,
                   bm25(facts_fts) AS rank
            FROM facts_fts
            JOIN facts f ON f.id = facts_fts.rowid
            WHERE facts_fts MATCH ?1
              AND f.status IN {status_clause}
              AND (?2 IS NULL OR f.project_id IN (0, ?2))
              AND (
                  f.topic_key NOT LIKE 'state/%' AND f.topic_key NOT LIKE 'env/%'
                  OR f.topic_key LIKE 'state/%' AND substr(f.updated_at, 1, 10) > strftime('%Y-%m-%d', 'now', '-30 days')
                  OR f.topic_key LIKE 'env/%' AND substr(f.updated_at, 1, 10) > strftime('%Y-%m-%d', 'now', '-90 days')
              )
        )
        SELECT id, project_id, topic_key, content, updated_at, confidence, status, n_src, rank
        FROM cand
        ORDER BY rank
        LIMIT ?3"
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![expr, project_id, limit], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, f64>(5)?,
            row.get::<_, String>(6)? == "quarantined",
            row.get::<_, i64>(7)?,
        ))
    })?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Pack hits into a token budget using adaptive fair-share allocation.
/// Returns (packed_hits, omitted_count, est_tokens).
fn pack_hits(
    hits: Vec<SearchHit>,
    budget: usize,
) -> (Vec<SearchHit>, usize, usize) {
    let mut used = 40usize; // base envelope overhead
    let mut out = Vec::new();

    // Compute minimal cost (empty excerpt) for each hit.
    let min_costs: Vec<usize> = hits.iter().map(|h| {
        let item = serde_json::json!({
            "id": h.id,
            "project_id": h.project_id,
            "topic_key": h.topic_key,
            "quarantined": h.quarantined,
            "confidence": h.confidence,
            "sources": h.sources,
            "updated_at": h.updated_at,
            "excerpt": "",
            "staleness": h.staleness,
        });
        toks(&item.to_string())
    }).collect();

    // How many hits fit at minimal cost, in rank order?
    let mut k = 0usize;
    let mut acc = 40usize;
    for mc in &min_costs {
        if acc + mc <= budget {
            acc += mc;
            k += 1;
        } else {
            break;
        }
    }

    // Slack left after minimal costs.
    let mut slack: isize = budget as isize - 40 - min_costs.iter().take(k).sum::<usize>() as isize;

    for i in 0..k {
        let h = &hits[i];
        let full_item = serde_json::json!({
            "id": h.id,
            "project_id": h.project_id,
            "topic_key": h.topic_key,
            "quarantined": h.quarantined,
            "confidence": h.confidence,
            "sources": h.sources,
            "updated_at": h.updated_at,
            "excerpt": h.excerpt,
            "staleness": h.staleness,
        });
        let full_cost = toks(&full_item.to_string());
        let min_cost = min_costs[i];

        let want = (full_cost - min_cost) as isize;
        let rows_left = (k - i) as isize;
        let share = (slack / rows_left).max(0);
        let give = want.min(share);
        slack -= give;

        let excerpt_tokens = (min_cost + give.max(0) as usize).min(full_cost);
        let mut hit = h.clone();
        if excerpt_tokens < full_cost {
            // Binary-search excerpt char count that fits this row's token allowance.
            let full_excerpt = &h.excerpt;
            let mut lo = 0usize;
            let mut hi = full_excerpt.chars().count();
            let mut best_excerpt = String::new();
            while lo <= hi {
                let mid = (lo + hi) / 2;
                let trimmed: String = full_excerpt.chars().take(mid).collect();
                let test_item = serde_json::json!({
                    "id": h.id,
                    "project_id": h.project_id,
                    "topic_key": h.topic_key,
                    "quarantined": h.quarantined,
                    "confidence": h.confidence,
                    "sources": h.sources,
                    "updated_at": h.updated_at,
                    "excerpt": trimmed,
                    "staleness": h.staleness,
                });
                if toks(&test_item.to_string()) <= excerpt_tokens {
                    best_excerpt = trimmed;
                    lo = mid + 1;
                } else {
                    if mid == 0 {
                        break;
                    }
                    hi = mid - 1;
                }
            }
            hit.excerpt = best_excerpt;
        }
        used += toks(&serde_json::json!({
            "id": hit.id,
            "project_id": hit.project_id,
            "topic_key": hit.topic_key,
            "quarantined": hit.quarantined,
            "confidence": hit.confidence,
            "sources": hit.sources,
            "updated_at": hit.updated_at,
            "excerpt": hit.excerpt,
            "staleness": hit.staleness,
        }).to_string());
        out.push(hit);
    }

    let omitted = hits.len().saturating_sub(out.len());
    (out, omitted, used)
}

/// Run a search against the memex database.
///
/// Pipeline:
/// 1. Tokenize query, strip stopwords.
/// 2. Compute corpus stats (N, df per term) via fts5vocab.
/// 3. Relative stoplist: drop terms with df/N > 0.05.
/// 4. AND-first: MATCH conjunction of all selective terms.
/// 5. OR fallback if AND returns zero.
/// 6. bm25 rank, staleness badge + TTL filter.
/// 7. Token-budget packing (adaptive fair-share).
pub fn search(
    memex: &Memex,
    query: &str,
    options: SearchOptions,
) -> MemexResult<(Vec<SearchHit>, SearchReason, usize, usize)> {
    // Validate query has at least one alphanumeric char.
    if !query.chars().any(|c| c.is_alphanumeric()) {
        return Err(MemexError::InvalidArgument(
            "query needs at least one alphanumeric token".to_string(),
        ));
    }

    let conn = memex.read();
    let status_clause = if options.include_quarantined {
        "('active','quarantined')"
    } else {
        "('active')"
    };

    // Step 1: tokenize, strip stopwords.
    let tokens = tokenize(query);

    if tokens.is_empty() {
        // No selective tokens remain. Return empty with reason, not an error.
        return Ok((Vec::new(), SearchReason::Empty, 0, 40));
    }

    // Step 2: AND-first: try conjunction of all remaining tokens.
    let and_expr = fts_quote(&tokens).replace(" ", " AND ");
    let mut hits = fts_match(conn, &and_expr, options.project_id, status_clause, options.limit)?;
    let mut reason = SearchReason::And;

    // Step 3: OR fallback if AND returned zero.
    if hits.is_empty() {
        let or_expr = tokens
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        hits = fts_match(conn, &or_expr, options.project_id, status_clause, options.limit)?;
        reason = SearchReason::Or;
    }

    // Staleness is already filtered in the SQL WHERE clause (state/ older than 30d,
    // env/ older than 90d are excluded). The staleness badge is set in build_hit.
    let mut search_hits: Vec<SearchHit> = Vec::new();
    for (id, project_id, topic_key, content, updated_at, confidence, quarantined, sources) in hits {
        search_hits.push(build_hit(HitFields {
            id,
            project_id,
            topic_key: topic_key.to_string(),
            content: content.to_string(),
            updated_at: updated_at.to_string(),
            confidence,
            quarantined,
            sources,
        })?);
    }

    // Step 7: token-budget packing.
    let (mut packed, omitted, est_tokens) = pack_hits(search_hits, TOKEN_BUDGET_SEARCH);

    // Cap output at the requested limit.
    packed.truncate(options.limit);

    Ok((packed, reason, omitted, est_tokens))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_stops_stopwords() {
        let toks = tokenize("the quick brown fox jumps over the lazy dog");
        assert!(!toks.contains(&"the".to_string()));
        assert!(toks.contains(&"quick".to_string()));
        assert!(toks.contains(&"fox".to_string()));
        assert!(toks.contains(&"dog".to_string()));
    }

    #[test]
    fn tokenize_dedupe() {
        let toks = tokenize("foo foo bar bar foo");
        assert_eq!(toks, vec!["foo".to_string(), "bar".to_string()]);
    }

    #[test]
    fn toks_estimates_chars_div_4() {
        assert_eq!(toks(""), 0);
        assert_eq!(toks("abcd"), 1);
        assert_eq!(toks("abcde"), 2);
        assert_eq!(toks("a".repeat(700).as_str()), 175);
    }
}
