//! SQLite store layer: WAL-mode connection management, fact CRUD,
//! FTS5 external-content sync via triggers, and schema versioning.

use crate::error::{MemexError, MemexResult};
use rusqlite::{params, Connection, OpenFlags};
/// Default path for the live database.
pub const DB_DEFAULT: &str = "/home/anas/.local/share/opencode/memory/memory.db";

/// Current schema version, stored in `PRAGMA user_version`.
pub const SCHEMA_VERSION: u32 = 5;

/// Maximum milliseconds to wait for the database write lock.
const BUSY_TIMEOUT_MS: u32 = 30_000;

/// A single fact row.
#[derive(Debug, Clone)]
pub struct Fact {
    pub id: i64,
    pub project_id: i64,
    pub topic_key: String,
    pub content: String,
    pub status: String,
    pub trust: String,
    pub origin: String,
    pub origin_ref: Option<String>,
    pub claim_key: Option<String>,
    pub confidence: f64,
    pub updated_at: String,
    pub created_at: String,
    pub superseded_by: Option<i64>,
    pub derived_from: Option<i64>,
}

/// Handle to an open memex database.
///
/// Holds separate read and write connections so searches never block
/// on write transactions and vice versa.
pub struct Memex {
    read_conn: Connection,
    write_conn: Connection,
    path: String,
}

/// Options for [`Memex::open_with_options`].
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenOptions {
    /// If true, open the database read-only with `immutable=1` (no -wal/-shm sidecars).
    /// Safe only when no other process is writing for the connection's lifetime.
    pub read_only: bool,
}

impl Memex {
    /// Open (or create) a memex database at `path`.
    pub fn open(path: &str) -> MemexResult<Self> {
        Self::open_with_options(path, OpenOptions::default())
    }

    /// Open a database with custom options.
    pub fn open_with_options(path: &str, options: OpenOptions) -> MemexResult<Self> {
        let read_conn = connect(path, options.read_only)?;
        let write_conn = connect(path, false)?; // write connection always read-write

        let mut memex = Memex {
            read_conn,
            write_conn,
            path: path.to_string(),
        };

        // Run schema validation and migration inside the write connection.
        memex.migrate()?;

        Ok(memex)
    }

    /// Return a reference to the read connection (for searches/shows).
    pub fn read(&self) -> &Connection {
        &self.read_conn
    }

    /// Return a mutable reference to the write connection (for inserts/updates).
    pub fn write(&mut self) -> &mut Connection {
        &mut self.write_conn
    }

    /// Path of the open database.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Run schema validation and apply migrations.
    fn migrate(&mut self) -> MemexResult<()> {
        let current: i32 = self
            .write_conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap_or(0);

        // If user_version is 0 but the DB already has v4 columns (from the
        // previous meta-table-based schema), set user_version to 4 so we
        // don't try to re-add columns that already exist.
        if current == 0 {
            let has_col: bool = self
                .write_conn
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('facts') WHERE name = 'last_confirmed_use_at'",
                    [],
                    |r| {
                        let count: i64 = r.get(0)?;
                        Ok(count > 0)
                    },
                )
                .unwrap_or(false);
            if has_col {
                self.write_conn
                    .execute("PRAGMA user_version = 4", [])?;
            }
        }

        let _version = crate::migration::migrate(&mut self.write_conn)?;
        Ok(())
    }

    // ----- Fact CRUD -----

    /// Insert a new fact. Returns the new row id.
    pub fn insert_fact(&mut self, fact: &NewFact) -> MemexResult<i64> {
        let tx = self.write_conn.transaction()?;
        let now = now_utc()?;
        let id: i64 = tx.query_row(
            "INSERT INTO facts (project_id, topic_key, content, status, trust, origin, origin_ref, claim_key, confidence, created_at, updated_at, superseded_by, derived_from)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12)
             RETURNING id",
            params![
                fact.project_id,
                fact.topic_key,
                fact.content,
                fact.status,
                fact.trust,
                fact.origin,
                fact.origin_ref,
                fact.claim_key,
                fact.confidence,
                now,
                fact.superseded_by,
                fact.derived_from,
            ],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// Look up a fact by id.
    pub fn get_fact(&self, id: i64) -> MemexResult<Option<Fact>> {
        let row = self
            .read_conn
            .query_row(
                "SELECT id, project_id, topic_key, content, status, trust, origin, origin_ref, claim_key, confidence, updated_at, created_at, superseded_by, derived_from
                 FROM facts WHERE id = ?1",
                params![id],
                |row| Ok(Fact {
                    id: row.get(0)?,
                    project_id: row.get(1)?,
                    topic_key: row.get(2)?,
                    content: row.get(3)?,
                    status: row.get(4)?,
                    trust: row.get(5)?,
                    origin: row.get(6)?,
                    origin_ref: row.get(7)?,
                    claim_key: row.get(8)?,
                    confidence: row.get(9)?,
                    updated_at: row.get(10)?,
                    created_at: row.get(11)?,
                    superseded_by: row.get(12)?,
                    derived_from: row.get(13)?,
                }),
            );
        match row {
            Ok(f) => Ok(Some(f)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(MemexError::from(e)),
        }
    }

    /// Mark a fact as superseded by another fact id (same transaction).
    pub fn supersede(&mut self, fact_id: i64, superseded_by: i64) -> MemexResult<()> {
        self.write_conn.execute(
            "UPDATE facts SET superseded_by = ?1, status = 'superseded' WHERE id = ?2",
            params![superseded_by, fact_id],
        )?;
        Ok(())
    }

    /// Mark a fact as quarantined.
    pub fn quarantine(&mut self, fact_id: i64) -> MemexResult<()> {
        self.write_conn.execute(
            "UPDATE facts SET status = 'quarantined' WHERE id = ?1",
            params![fact_id],
        )?;
        Ok(())
    }

    /// Run `PRAGMA quick_check` and return "ok" on success.
    pub fn quick_check(&self) -> MemexResult<String> {
        let row: String = self
            .read_conn
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        if row != "ok" {
            return Err(MemexError::Corrupt(row));
        }
        Ok(row)
    }

    /// Run FTS5 integrity-check (rank=1) against the content table.
    /// Returns true if the index is consistent with the content table.
    pub fn fts_integrity_check(&self) -> MemexResult<bool> {
        match self
            .read_conn
            .execute("INSERT INTO facts_fts(facts_fts, rank) VALUES('integrity-check', 1)", [])
        {
            Ok(_) => Ok(true),
            Err(rusqlite::Error::SqliteFailure(_, _)) => Ok(false),
            Err(e) => Err(MemexError::from(e)),
        }
    }
}

impl Drop for Memex {
    fn drop(&mut self) {
        // rusqlite Connection::Drop handles cleanup; no explicit close needed.
        // Connection::close() takes ownership, which we can't do from &mut self.
    }
}

/// Parameters for inserting a new fact.
#[derive(Debug, Clone)]
pub struct NewFact {
    pub project_id: i64,
    pub topic_key: String,
    pub content: String,
    pub status: String,
    pub trust: String,
    pub origin: String,
    pub origin_ref: Option<String>,
    pub claim_key: Option<String>,
    pub confidence: f64,
    pub superseded_by: Option<i64>,
    pub derived_from: Option<i64>,
}

impl Default for NewFact {
    fn default() -> Self {
        NewFact {
            project_id: 0,
            topic_key: String::new(),
            content: String::new(),
            status: "active".to_string(),
            trust: "self".to_string(),
            origin: "user".to_string(),
            origin_ref: None,
            claim_key: None,
            confidence: 0.5,
            superseded_by: None,
            derived_from: None,
        }
    }
}

/// Open a read-write SQLite connection with WAL optimizations.
fn connect(path: &str, read_only: bool) -> MemexResult<Connection> {
    let mut flags = OpenFlags::empty();
    if read_only {
        flags.insert(OpenFlags::SQLITE_OPEN_READ_ONLY);
    } else {
        flags.insert(OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE);
    }

    // URI filenames use '?' to start the query string, so reject paths that
    // contain '?' or '#' which would break URI parsing.
    if read_only && (path.contains('?') || path.contains('#') || path.contains(' ')) {
        return Err(MemexError::InvalidArgument(format!(
            "database path '{path}' contains characters not allowed in a file URI"
        )));
    }

    let uri = if read_only {
        format!("file:{}?mode=ro&immutable=1", path)
    } else {
        path.to_string()
    };

    let db = Connection::open_with_flags(&uri, flags)
        .map_err(|e| MemexError::Internal(format!("cannot open {}: {}", path, e)))?;

    // Enable WAL mode on the write connection; read-only connections inherit it.
    if !read_only {
        db.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| MemexError::Internal(format!("cannot set WAL mode: {e}")))?;
    }

    db.pragma_update(None, "foreign_keys", "ON")
        .map_err(|e| MemexError::Internal(format!("cannot set foreign_keys: {e}")))?;
    db.pragma_update(None, "busy_timeout", BUSY_TIMEOUT_MS as i32)
        .map_err(|e| MemexError::Internal(format!("cannot set busy_timeout: {e}")))?;
    db.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| MemexError::Internal(format!("cannot set synchronous: {e}")))?;
    db.pragma_update(None, "temp_store", "MEMORY")
        .map_err(|e| MemexError::Internal(format!("cannot set temp_store: {e}")))?;
    db.pragma_update(None, "mmap_size", 268435456i64) // 256 MiB
        .map_err(|e| MemexError::Internal(format!("cannot set mmap_size: {e}")))?;

    Ok(db)
}

/// Current UTC timestamp in RFC3339 form.
fn now_utc() -> MemexResult<String> {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| MemexError::Internal(format!("system time error: {e}")))?;
    let secs = d.as_secs() as i64;
    let dt = chrono::DateTime::from_timestamp(secs, 0)
        .ok_or_else(|| MemexError::Internal("invalid timestamp".to_string()))?;
    Ok(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}
