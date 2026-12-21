//! Async telemetry: record exposure events without blocking the search path.
//!
//! Design (from research):
//! - bounded crossbeam-channel at the enqueue boundary; `try_send` only, never blocks
//! - background writer thread drains the channel, owns its own SQLite connection
//! - batching: up to 256 events or 250ms per transaction (10–100x throughput vs one-per-event)
//! - backpressure: bounded channel; drop newest on full, increment dropped counter
//! - WAL + synchronous=NORMAL + busy_timeout on the writer connection

use crate::error::{MemexError, MemexResult};
use crossbeam_channel::{bounded, Receiver, Sender};
use rusqlite::{params, Connection};
use std::sync::{atomic::{AtomicU64, Ordering}, Arc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Maximum events buffered before dropping newest.
const CHANNEL_CAPACITY: usize = 8192;
/// Max events per batch transaction.
const BATCH_SIZE: usize = 256;
/// Max wait time before flushing a partial batch.
const BATCH_MAX_WAIT: Duration = Duration::from_millis(250);

/// An exposure event: one fact was returned in a search result.
#[derive(Debug, Clone)]
pub struct ExposureEvent {
    pub query_id: String,
    pub fact_id: i64,
    pub rank: u32,
    pub timestamp_ms: i64,
    pub session_id: String,
    pub agent_id: String,
    pub was_empty: bool,
}

impl ExposureEvent {
    pub fn now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// Handle to the telemetry system. Created by [`Telemetry::start`].
pub struct Telemetry {
    sender: Sender<ExposureEvent>,
    dropped: Arc<AtomicU64>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Telemetry {
    /// Start the telemetry background writer.
    ///
    /// `db_path` is the SQLite file the writer will write exposure events to.
    /// The writer opens its own connection so it never contends with search reads.
    pub fn start(db_path: &str) -> MemexResult<Self> {
        let (sender, receiver) = bounded(CHANNEL_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let db_path_owned = db_path.to_string();

        let handle = thread::spawn(move || {
            writer_loop(receiver, &db_path_owned);
        });

        Ok(Telemetry {
            sender,
            dropped,
            handle: Some(handle),
        })
    }

    /// Enqueue an exposure event. Never blocks, never awaits.
    /// Returns true if enqueued, false if dropped (channel full).
    pub fn enqueue(&self, event: ExposureEvent) -> bool {
        match self.sender.try_send(event) {
            Ok(()) => true,
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                // Writer shut down; event dropped silently.
                false
            }
        }
    }

    /// Number of events dropped due to channel full.
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Flush all pending events and shut down the writer. Call before process exit.
    pub fn shutdown(mut self) -> MemexResult<()> {
        // Drop the sender to signal shutdown; the writer drains remaining events.
        drop(self.sender);
        if let Some(handle) = self.handle.take() {
            handle
                .join()
                .map_err(|_| MemexError::Internal("telemetry writer thread panicked".to_string()))?;
        }
        Ok(())
    }
}

/// Background writer loop: drain channel, batch events, write to SQLite.
fn writer_loop(receiver: Receiver<ExposureEvent>, db_path: &str) {
    let mut conn = match Connection::open(db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("telemetry: cannot open {}: {e}", db_path);
            return;
        }
    };

    // WAL + synchronous=NORMAL on the writer connection.
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    let _ = conn.pragma_update(None, "busy_timeout", 30000i32);
    let _ = conn.pragma_update(None, "foreign_keys", "ON");

    // Ensure the exposures table exists.
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS exposures (
            id INTEGER PRIMARY KEY,
            query_id TEXT NOT NULL,
            fact_id INTEGER NOT NULL,
            rank INTEGER NOT NULL,
            ts INTEGER NOT NULL,
            session_id TEXT,
            agent_id TEXT,
            was_empty INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_exposures_fact_id ON exposures(fact_id);
        CREATE INDEX IF NOT EXISTS idx_exposures_ts ON exposures(ts);",
    );

    let mut batch: Vec<ExposureEvent> = Vec::with_capacity(BATCH_SIZE);
    let mut last_flush = std::time::Instant::now();

    loop {
        // Block until at least one event is available.
        match receiver.recv() {
            Ok(event) => {
                batch.push(event);
                // Drain everything currently waiting (non-blocking).
                while let Ok(event) = receiver.try_recv() {
                    batch.push(event);
                }
            }
            Err(_) => {
                // Channel closed.
                break;
            }
        }

        let elapsed = last_flush.elapsed();
        if batch.len() >= BATCH_SIZE || elapsed >= BATCH_MAX_WAIT {
            if !batch.is_empty() {
                if let Err(e) = write_batch(&mut conn, &batch) {
                    eprintln!("telemetry: batch write failed: {e}");
                }
                batch.clear();
                last_flush = std::time::Instant::now();
            }
        }
    }

    // Final drain on shutdown.
    if !batch.is_empty() {
        let _ = write_batch(&mut conn, &batch);
    }
    // Drain anything left in the channel.
    let mut remaining: Vec<ExposureEvent> = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        remaining.push(event);
    }
    if !remaining.is_empty() {
        let _ = write_batch(&mut conn, &remaining);
    }
}

/// Write a batch of exposure events in a single transaction.
fn write_batch(conn: &mut Connection, events: &[ExposureEvent]) -> MemexResult<()> {
    let tx = conn.transaction()?;
    let mut stmt = tx.prepare(
        "INSERT INTO exposures (query_id, fact_id, rank, ts, session_id, agent_id, was_empty)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for ev in events {
        stmt.execute(params![
            ev.query_id,
            ev.fact_id,
            ev.rank as i32,
            ev.timestamp_ms,
            ev.session_id,
            ev.agent_id,
            ev.was_empty as i32
        ])?;
    }
    drop(stmt);
    tx.commit().map_err(|e| MemexError::from(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_timestamp_is_recent() {
        let ts = ExposureEvent::now();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        assert!((now - ts).abs() < 10_000, "timestamp should be within 10s of now");
    }
}
