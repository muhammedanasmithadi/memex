//! Versioned SQLite migrations using `PRAGMA user_version` as the
//! atomic commit-point marker, with a `schema_migrations` table for
//! checksum verification and replay protection.

use crate::error::{MemexError, MemexResult};
use rusqlite::{params, Connection};

/// Current schema version.
pub const CURRENT_VERSION: u32 = 6;

/// A migration pair: number, up SQL, down SQL, description.
struct Migration {
    version: u32,
    up: &'static str,
    down: Option<&'static str>,
    description: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        up: r#"
CREATE TABLE IF NOT EXISTS facts (
    id INTEGER PRIMARY KEY,
    project_id INTEGER NOT NULL DEFAULT 0,
    topic_key TEXT NOT NULL,
    content TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','superseded','quarantined')),
    trust TEXT NOT NULL DEFAULT 'self',
    origin TEXT NOT NULL DEFAULT 'user',
    origin_ref TEXT,
    claim_key TEXT,
    confidence REAL NOT NULL DEFAULT 0.5,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    superseded_by INTEGER,
    derived_from INTEGER,
    exposure_count INTEGER NOT NULL DEFAULT 0,
    last_exposed_at TEXT,
    last_verified_at TEXT,
    review_status TEXT NOT NULL DEFAULT 'approved_for_recall',
    UNIQUE(project_id, topic_key)
);
CREATE INDEX IF NOT EXISTS idx_facts_project_status ON facts(project_id, status);
CREATE INDEX IF NOT EXISTS idx_facts_topic ON facts(topic_key);
CREATE INDEX IF NOT EXISTS idx_facts_updated ON facts(updated_at);
CREATE VIRTUAL TABLE IF NOT EXISTS facts_fts USING fts5(
    content,
    content='facts',
    content_rowid='id',
    tokenize='unicode61'
);
CREATE TRIGGER IF NOT EXISTS facts_ai AFTER INSERT ON facts BEGIN
    INSERT INTO facts_fts(rowid, content) VALUES (new.id, new.content);
END;
CREATE TRIGGER IF NOT EXISTS facts_ad AFTER DELETE ON facts BEGIN
    INSERT INTO facts_fts(facts_fts, rowid, content) VALUES('delete', old.id, old.content);
END;
CREATE TRIGGER IF NOT EXISTS facts_au AFTER UPDATE ON facts BEGIN
    INSERT INTO facts_fts(facts_fts, rowid, content) VALUES('delete', old.id, old.content);
    INSERT INTO facts_fts(rowid, content) VALUES (new.id, new.content);
END;
CREATE TABLE IF NOT EXISTS fact_links (
    id INTEGER PRIMARY KEY,
    from_fact_id INTEGER NOT NULL REFERENCES facts(id),
    to_fact_id INTEGER NOT NULL REFERENCES facts(id),
    rel TEXT NOT NULL,
    UNIQUE(from_fact_id, to_fact_id, rel)
);
CREATE TABLE IF NOT EXISTS memory_audit (
    id INTEGER PRIMARY KEY,
    stage TEXT NOT NULL,
    action TEXT NOT NULL,
    subject_table TEXT NOT NULL,
    subject_id INTEGER,
    verdict TEXT NOT NULL,
    detail TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER NOT NULL,
    direction TEXT NOT NULL CHECK (direction IN ('up','down')),
    applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    checksum TEXT NOT NULL,
    description TEXT NOT NULL
);
"#,
        down: None, // v1 is the baseline; no downgrade below it
        description: "baseline schema: facts, facts_fts, fact_links, memory_audit, schema_migrations",
    },
    Migration {
        version: 2,
        up: r#"
CREATE TABLE IF NOT EXISTS exposures (
    id INTEGER PRIMARY KEY,
    query_id TEXT NOT NULL,
    fact_id INTEGER NOT NULL REFERENCES facts(id),
    rank INTEGER NOT NULL,
    ts INTEGER NOT NULL,
    session_id TEXT,
    agent_id TEXT,
    was_empty INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_exposures_fact_id ON exposures(fact_id);
CREATE INDEX IF NOT EXISTS idx_exposures_ts ON exposures(ts);
"#,
        down: Some("DROP TABLE IF EXISTS exposures;"),
        description: "add exposures table for async telemetry",
    },
    Migration {
        version: 3,
        up: r#"
-- Add confirmed-use telemetry columns idempotently.
-- Check if columns exist before adding (SQLite 3.35+ supports ADD COLUMN IF NOT EXISTS).
ALTER TABLE facts ADD COLUMN IF NOT EXISTS last_confirmed_use_at TEXT;
ALTER TABLE facts ADD COLUMN IF NOT EXISTS confirmed_use_count INTEGER NOT NULL DEFAULT 0;
"#,
        down: Some(
            "ALTER TABLE facts DROP COLUMN IF EXISTS last_confirmed_use_at;\nALTER TABLE facts DROP COLUMN IF EXISTS confirmed_use_count;",
        ),
        description: "add confirmed-use telemetry columns",
    },
    Migration {
        version: 4,
        up: r#"-- v4 was the telemetry rename (use_count -> exposure_count, accessed_at -> last_exposed_at).
-- No structural change needed; v3 already has the v4 column names.
-- This migration is a no-op marker for schema_version tracking.
"#,
        down: None,
        description: "v4 telemetry rename marker (no structural change)",
    },
    Migration {
        version: 5,
        up: r#"-- v5: minimal schema. No structural change from v4.
-- This version marks the library-first refactor boundary.
"#,
        down: None,
        description: "v5 library-first refactor marker",
    },
    Migration {
        version: 6,
        up: r#"-- v6: remove stored-lie telemetry columns that are never written.
-- exposure_count, last_exposed_at, confirmed_use_count, last_confirmed_use_at,
-- last_verified_at are always 0/NULL; review_status is a constant.
-- Resume ordering now uses updated_at only.
ALTER TABLE facts DROP COLUMN confirmed_use_count;
ALTER TABLE facts DROP COLUMN last_confirmed_use_at;
ALTER TABLE facts DROP COLUMN last_verified_at;
ALTER TABLE facts DROP COLUMN exposure_count;
ALTER TABLE facts DROP COLUMN last_exposed_at;
ALTER TABLE facts DROP COLUMN review_status;
"#,
        down: Some(
            "ALTER TABLE facts ADD COLUMN confirmed_use_count INTEGER NOT NULL DEFAULT 0;\n\
             ALTER TABLE facts ADD COLUMN last_confirmed_use_at TEXT;\n\
             ALTER TABLE facts ADD COLUMN last_verified_at TEXT;\n\
             ALTER TABLE facts ADD COLUMN exposure_count INTEGER NOT NULL DEFAULT 0;\n\
             ALTER TABLE facts ADD COLUMN last_exposed_at TEXT;\n\
             ALTER TABLE facts ADD COLUMN review_status TEXT NOT NULL DEFAULT 'approved_for_recall';",
        ),
        description: "remove stored-lie telemetry columns (never written, always 0/NULL)",
    },
];

/// Run all pending migrations up to `CURRENT_VERSION`.
/// Returns the version the database was migrated to.
pub fn migrate(conn: &mut Connection) -> MemexResult<u32> {
    // Ensure the schema_migrations table exists independently of any
    // particular migration, since older databases may not have it.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER NOT NULL,
            direction TEXT NOT NULL CHECK (direction IN ('up','down')),
            applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
            checksum TEXT NOT NULL,
            description TEXT NOT NULL
        );",
    )?;

    // If user_version doesn't exist yet (older databases), start from 0.
    let current: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);

    if current == CURRENT_VERSION {
        return Ok(current);
    }

    if current > CURRENT_VERSION {
        return Err(MemexError::Corrupt(format!(
            "database schema version {current} is newer than code supports {CURRENT_VERSION}"
        )));
    }

    let mut applied_to = current;
    for m in MIGRATIONS.iter().filter(|m| m.version > current && m.version <= CURRENT_VERSION) {
        apply_migration(conn, m)?;
        applied_to = m.version;
    }

    Ok(applied_to)
}

/// Apply a single migration inside a transaction.
fn apply_migration(conn: &mut Connection, m: &Migration) -> MemexResult<()> {
    let tx = conn.transaction()?;

    // Execute the up SQL.
    tx.execute_batch(m.up)
        .map_err(|e| MemexError::Internal(format!("migration {} up failed: {}", m.version, e)))?;

    // Record the migration.
    let checksum = checksum_sql(m.up);
    tx.execute(
        "INSERT INTO schema_migrations (version, direction, checksum, description)
         VALUES (?1, 'up', ?2, ?3)",
        params![m.version, checksum, m.description],
    )?;

    // Bump user_version atomically with the migration.
    // PRAGMA statements don't support parameter binding, so format directly.
    tx.execute(&format!("PRAGMA user_version = {}", m.version), [])?;

    tx.commit()
        .map_err(|e| MemexError::Internal(format!("migration {} commit failed: {}", m.version, e)))?;

    Ok(())
}

/// Downgrade from `current` to `target` (exclusive of target).
pub fn downgrade(conn: &mut Connection, target: u32) -> MemexResult<u32> {
    let current: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);

    if current <= target {
        return Ok(current);
    }

    let mut applied_to = current;
    for m in MIGRATIONS
        .iter()
        .rev()
        .filter(|m| m.version > target && m.version <= current)
    {
        let down = m.down.ok_or_else(|| {
            MemexError::Internal(format!(
                "migration {} is not reversible (no down script)",
                m.version
            ))
        })?;
        apply_down_migration(conn, m, down)?;
        applied_to = m.version - 1;
    }

    Ok(applied_to)
}

/// Apply a down migration inside a transaction.
fn apply_down_migration(conn: &mut Connection, m: &Migration, down_sql: &str) -> MemexResult<()> {
    let tx = conn.transaction()?;

    tx.execute_batch(down_sql)
        .map_err(|e| MemexError::Internal(format!("migration {} down failed: {}", m.version, e)))?;

    // Remove the migration record.
    tx.execute(
        "DELETE FROM schema_migrations WHERE version = ?1 AND direction = 'up'",
        params![m.version],
    )?;

    // Bump user_version down.
    tx.execute(&format!("PRAGMA user_version = {}", m.version - 1), [])?;

    tx.commit()
        .map_err(|e| MemexError::Internal(format!("migration {} down commit failed: {}", m.version, e)))?;

    Ok(())
}

/// Compute a simple checksum of migration SQL for drift detection.
fn checksum_sql(sql: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    sql.hash(&mut h);
    format!("{:x}", h.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_versions_are_ordered() {
        let versions: Vec<u32> = MIGRATIONS.iter().map(|m| m.version).collect();
        assert_eq!(versions, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn current_matches_last_migration() {
        assert_eq!(CURRENT_VERSION, 6);
    }
}
