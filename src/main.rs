//! memex CLI — thin wrapper over the `memex` library.
//!
//! No business logic here: parse args, call library functions, format output,
//! map errors to exit codes and JSON envelopes.

use clap::{Parser, Subcommand};
use memex::error::MemexError;
use memex::query::{search, SearchOptions, SearchReason, TOKEN_BUDGET_SEARCH};
use memex::safety::{scan_text, masked_preview};
use memex::store::{Memex, NewFact};
use rusqlite::params;
use serde::Serialize;
use std::env;
use std::process;

const DB_DEFAULT: &str = "/home/anas/.local/share/opencode/memory/memory.db";
const ENVELOPE_VERSION: u32 = 5;

#[derive(Parser)]
#[command(name = "memex")]
#[command(about = "Agent-facing memory library CLI")]
#[command(version = env!("CARGO_PKG_VERSION"))]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Database path (default: $DB_DEFAULT or $MEMV3_DB)
    #[arg(long, global = true)]
    db: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Search facts (bounded token output, adaptive packing).
    Search {
        /// Query string (one or more words).
        query: Vec<String>,
        /// Project scope (0 = global, or a project id).
        #[arg(long)]
        project: Option<i64>,
        /// Maximum number of results.
        #[arg(short, long, default_value_t = 20)]
        limit: usize,
        /// Include quarantined facts in results.
        #[arg(long)]
        include_quarantined: bool,
        /// Do not record exposure telemetry.
        #[arg(long)]
        no_touch: bool,
    },
    /// Show a single fact by id.
    Show {
        /// Fact id.
        id: i64,
    },
    /// Remember (insert) a new fact.
    Remember {
        /// Fact content.
        content: String,
        /// Human-readable topic key.
        #[arg(long)]
        topic_key: Option<String>,
        /// Project id.
        #[arg(long, default_value_t = 0)]
        project_id: i64,
        /// Status: active, superseded, quarantined.
        #[arg(long, default_value_t = String::from("active"))]
        status: String,
        /// Trust level: self, trusted, untrusted.
        #[arg(long, default_value_t = String::from("self"))]
        trust: String,
        /// Origin: user, agent, session, observer, import, tool, web, email, file, legacy.
        #[arg(long, default_value_t = String::from("user"))]
        origin: String,
        /// Origin reference (source document/conversation).
        #[arg(long)]
        origin_ref: Option<String>,
        /// Claim key for dedup across sources.
        #[arg(long)]
        claim_key: Option<String>,
        /// Confidence (0.0-1.0).
        #[arg(long, default_value_t = 0.5)]
        confidence: f64,
    },
    /// Resume: list recent facts for resuming work.
    Resume {
        /// Project scope.
        #[arg(long)]
        project: Option<i64>,
        /// Maximum number of results.
        #[arg(short, long, default_value_t = 10)]
        limit: usize,
    },
    /// Index: list active fact topic keys.
    Index {
        /// Project scope.
        #[arg(long)]
        project: Option<i64>,
    },
    /// Quarantine or unquarantine a fact.
    Quarantine {
        /// Fact id.
        id: i64,
        /// Action: quarantine or unquarantine.
        #[arg(long, default_value_t = String::from("quarantine"))]
        action: String,
    },
    /// Doctor: integrity check on the database.
    Doctor,
    /// Telemetry stats (dropped events, etc.).
    TelemetryStats,
}

#[derive(Serialize)]
struct Envelope<T: Serialize> {
    envelope_version: u32,
    ok: bool,
    command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorBody>,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct ErrorBody {
    code: String,
    message: String,
    retryable: bool,
    recovery: String,
    detail: serde_json::Value,
}

fn main() -> Result<(), CliError> {
    let cli = Cli::parse();
    let db_path = cli.db
        .or_else(|| env::var("MEMV3_DB").ok())
        .unwrap_or_else(|| DB_DEFAULT.to_string());

    let result = run_command(&cli.command, &db_path);

    match result {
        Ok(env) => {
            let json = serde_json::to_string(&env)?;
            println!("{json}");
            process::exit(0);
        }
        Err(env) => {
            let json = serde_json::to_string(&env)?;
            eprintln!("{json}");
            process::exit(env.exit_code.into());
        }
    }
}

fn run_command(cmd: &Commands, db_path: &str) -> Result<Envelope<serde_json::Value>, CliError> {
    let mut memex = Memex::open(db_path)?;

    match cmd {
        Commands::Search {
            query,
            project,
            limit,
            include_quarantined,
            no_touch,
        } => {
            let query_str = query.join(" ");
            let options = SearchOptions {
                project_id: *project,
                limit: *limit,
                include_quarantined: *include_quarantined,
                no_touch: *no_touch,
            };
            let (hits, reason, omitted, est_tokens) = search(&memex, &query_str, options)?;

            // Note: CLI one-shot invocations don't run a background telemetry writer.
            // Library users manage Telemetry::start() and enqueue exposure events themselves.
            let _ = (reason, omitted, est_tokens);

            let data = serde_json::json!({
                "query": query_str,
                "reason": match reason {
                    SearchReason::And => "and",
                    SearchReason::Or => "or",
                    SearchReason::Empty => "empty",
                },
                "rows": hits.iter().map(|h| serde_json::json!({
                    "id": h.id,
                    "project_id": h.project_id,
                    "topic_key": h.topic_key,
                    "excerpt": h.excerpt,
                    "updated_at": h.updated_at,
                    "confidence": h.confidence,
                    "quarantined": h.quarantined,
                    "sources": h.sources,
                    "staleness": h.staleness,
                })).collect::<Vec<_>>(),
                "omitted_by_budget": omitted,
                "est_tokens": est_tokens,
            });

            let meta = serde_json::json!({
                "token_budget": TOKEN_BUDGET_SEARCH,
                "est_tokens": est_tokens,
            });

            Ok(Envelope {
                envelope_version: ENVELOPE_VERSION,
                ok: true,
                command: "search".to_string(),
                data: Some(data),
                error: None,
                meta: Some(meta),
            })
        }
        Commands::Show { id } => {
            let fact = memex.get_fact(*id)?
                .ok_or_else(|| MemexError::NotFound(format!("fact {id} not found")))?;
            let data = serde_json::json!({
                "id": fact.id,
                "project_id": fact.project_id,
                "topic_key": fact.topic_key,
                "content": fact.content,
                "status": fact.status,
                "trust": fact.trust,
                "origin": fact.origin,
                "origin_ref": fact.origin_ref,
                "claim_key": fact.claim_key,
                "confidence": fact.confidence,
                "updated_at": fact.updated_at,
                "created_at": fact.created_at,
                "superseded_by": fact.superseded_by,
                "derived_from": fact.derived_from,
            });
            Ok(Envelope {
                envelope_version: ENVELOPE_VERSION,
                ok: true,
                command: "show".to_string(),
                data: Some(data),
                error: None,
                meta: None,
            })
        }
        Commands::Remember {
            content,
            topic_key,
            project_id,
            status,
            trust,
            origin,
            origin_ref,
            claim_key,
            confidence,
        } => {
            // Safety scan at ingestion boundary.
            let verdict = scan_text(content);
            if !verdict.secret_hits.is_empty() {
                let detail: serde_json::Value = verdict
                    .secret_hits
                    .iter()
                    .map(|h| {
                        let preview = masked_preview(content, h);
                        serde_json::json!({
                            "pattern": h.pattern_name,
                            "span": [h.span_start, h.span_end],
                            "masked_preview_length": preview.length,
                        })
                    })
                    .collect();
                return Err(CliError::from(MemexError::InvalidArgument(
                    "secret detected in fact content; ingestion refused".to_string(),
                )).with_detail(detail)
                 .with_code("refused_secret"));
            }

            let topic_key = topic_key.clone().unwrap_or_else(|| {
                // Derive a topic key from the first few words of content.
                let words: Vec<&str> = content.split_whitespace().take(6).collect();
                format!("fact/{}", words.join("-").to_lowercase())
            });

            let new_fact = NewFact {
                project_id: *project_id,
                topic_key,
                content: content.clone(),
                status: status.clone(),
                trust: trust.clone(),
                origin: origin.clone(),
                origin_ref: origin_ref.clone(),
                claim_key: claim_key.clone(),
                confidence: *confidence,
                superseded_by: None,
                derived_from: None,
            };

            let id = memex.insert_fact(&new_fact)?;

            let data = serde_json::json!({
                "id": id,
                "topic_key": new_fact.topic_key,
                "warnings": verdict.warnings,
            });

            Ok(Envelope {
                envelope_version: ENVELOPE_VERSION,
                ok: true,
                command: "remember".to_string(),
                data: Some(data),
                error: None,
                meta: None,
            })
        }
        Commands::Resume { project, limit } => {
            // Resume: list recent active facts ordered by updated_at.
            let project_clause = if let Some(p) = project {
                format!("AND f.project_id IN (0, {p})")
            } else {
                String::new()
            };
            let status_clause = "('active')";
            let sql = format!(
                "SELECT id, project_id, topic_key, content, status, trust, origin, origin_ref, claim_key, confidence, updated_at, created_at, superseded_by, derived_from
                 FROM facts f
                 WHERE f.status IN {status_clause} {project_clause}
                 ORDER BY updated_at DESC
                 LIMIT ?1"
            );
            let mut stmt = memex.read().prepare(&sql)?;
            let rows = stmt.query_map(params![limit], |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, i64>(0)?,
                    "project_id": row.get::<_, i64>(1)?,
                    "topic_key": row.get::<_, String>(2)?,
                    "content": row.get::<_, String>(3)?,
                    "status": row.get::<_, String>(4)?,
                    "trust": row.get::<_, String>(5)?,
                    "origin": row.get::<_, String>(6)?,
                    "origin_ref": row.get::<_, Option<String>>(7)?,
                    "claim_key": row.get::<_, Option<String>>(8)?,
                    "confidence": row.get::<_, f64>(9)?,
                    "updated_at": row.get::<_, String>(10)?,
                    "created_at": row.get::<_, String>(11)?,
                    "superseded_by": row.get::<_, Option<i64>>(12)?,
                    "derived_from": row.get::<_, Option<i64>>(13)?,
                }))
            })?;
            let mut facts = Vec::new();
            for row in rows {
                facts.push(row?);
            }
            let data = serde_json::json!({
                "project": project,
                "facts": facts,
            });
            Ok(Envelope {
                envelope_version: ENVELOPE_VERSION,
                ok: true,
                command: "resume".to_string(),
                data: Some(data),
                error: None,
                meta: None,
            })
        }
        Commands::Index { project } => {
            let project_clause = if let Some(p) = project {
                format!("AND project_id IN (0, {p})")
            } else {
                String::new()
            };
            let sql = format!(
                "SELECT topic_key, status, updated_at FROM facts
                 WHERE status = 'active' {project_clause}
                 ORDER BY topic_key
                 LIMIT 100"
            );
            let mut stmt = memex.read().prepare(&sql)?;
            let rows = stmt.query_map([], |row| {
                Ok(serde_json::json!({
                    "topic_key": row.get::<_, String>(0)?,
                    "status": row.get::<_, String>(1)?,
                    "updated_at": row.get::<_, String>(2)?,
                }))
            })?;
            let mut topics = Vec::new();
            for row in rows {
                topics.push(row?);
            }
            let data = serde_json::json!({
                "project": project,
                "topics": topics,
            });
            Ok(Envelope {
                envelope_version: ENVELOPE_VERSION,
                ok: true,
                command: "index".to_string(),
                data: Some(data),
                error: None,
                meta: None,
            })
        }
        Commands::Quarantine { id, action } => {
            match action.as_str() {
                "quarantine" => memex.quarantine(*id)?,
                "unquarantine" => {
                    // Reactivate: set status back to active (caller must ensure correctness).
                    memex.write().execute(
                        "UPDATE facts SET status = 'active' WHERE id = ?1",
                        params![*id],
                    )?;
                }
                _ => {
                    return Err(CliError::from(MemexError::InvalidArgument(
                        "action must be 'quarantine' or 'unquarantine'".to_string(),
                    )))
                }
            }
            let data = serde_json::json!({
                "id": id,
                "action": action,
            });
            Ok(Envelope {
                envelope_version: ENVELOPE_VERSION,
                ok: true,
                command: "quarantine".to_string(),
                data: Some(data),
                error: None,
                meta: None,
            })
        }
        Commands::Doctor => {
            let quick_check = memex.quick_check()?;
            let fts_ok = memex.fts_integrity_check()?;
            let schema_version: i32 = memex.read().query_row("PRAGMA user_version", [], |r| r.get(0))?;
            let fact_count: i64 = memex.read().query_row("SELECT count(*) FROM facts", [], |r| r.get(0))?;
            let data = serde_json::json!({
                "quick_check": quick_check,
                "fts_integrity": fts_ok,
                "schema_version": schema_version,
                "fact_count": fact_count,
                "db_path": memex.path(),
            });
            Ok(Envelope {
                envelope_version: ENVELOPE_VERSION,
                ok: quick_check == "ok" && fts_ok,
                command: "doctor".to_string(),
                data: Some(data),
                error: if quick_check != "ok" || !fts_ok {
                    Some(ErrorBody {
                        code: "store_corrupt".to_string(),
                        message: "database integrity check failed".to_string(),
                        retryable: false,
                        recovery: "restore from backup".to_string(),
                        detail: serde_json::json!({}),
                    })
                } else {
                    None
                },
                meta: None,
            })
        }
        Commands::TelemetryStats => {
            // CLI one-shot: telemetry is managed by library users, not the CLI.
            // Return a placeholder indicating telemetry is async.
            let data = serde_json::json!({
                "note": "telemetry is managed by library users via Telemetry::start(); CLI one-shot calls do not run a background writer",
            });
            Ok(Envelope {
                envelope_version: ENVELOPE_VERSION,
                ok: true,
                command: "telemetry-stats".to_string(),
                data: Some(data),
                error: None,
                meta: None,
            })
        }
    }
}

/// CLI-specific error wrapper with exit code and structured detail.
#[derive(Debug, Serialize)]
struct CliError {
    exit_code: u8,
    code: String,
    message: String,
    retryable: bool,
    recovery: String,
    detail: serde_json::Value,
}

impl CliError {
    fn from(err: MemexError) -> Self {
        let (exit_code, code, recovery) = match &err {
            MemexError::NotFound(_) => (2, "not_found".to_string(), "correct_input".to_string()),
            MemexError::InvalidArgument(_) => (1, "usage".to_string(), "correct_input".to_string()),
            MemexError::Io(_) => (1, "io".to_string(), "retry".to_string()),
            MemexError::Serde(_) => (1, "serialization".to_string(), "correct_input".to_string()),
            MemexError::Corrupt(_) => (1, "store_corrupt".to_string(), "restore_from_backup".to_string()),
            MemexError::Internal(_) => (3, "internal".to_string(), "contact_support".to_string()),
        };
        CliError {
            exit_code,
            code,
            message: err.to_string(),
            retryable: false,
            recovery,
            detail: serde_json::json!({}),
        }
    }

    fn with_code(mut self, code: &str) -> Self {
        self.code = code.to_string();
        self
    }

    fn with_detail(mut self, detail: serde_json::Value) -> Self {
        self.detail = detail;
        self
    }
}

impl From<MemexError> for CliError {
    fn from(err: MemexError) -> Self {
        Self::from(err)
    }
}

impl From<rusqlite::Error> for CliError {
    fn from(err: rusqlite::Error) -> Self {
        MemexError::from(err).into()
    }
}

impl From<std::io::Error> for CliError {
    fn from(err: std::io::Error) -> Self {
        MemexError::from(err).into()
    }
}

impl From<serde_json::Error> for CliError {
    fn from(err: serde_json::Error) -> Self {
        MemexError::from(err).into()
    }
}

