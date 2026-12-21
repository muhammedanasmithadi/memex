//! memex v5.0 — agent-facing memory library.
//!
//! Public API: `open`, `remember`, `search`, `show`, `resume`.
//! Sync core; optional tokio feature adds async wrappers.
//! No JSON envelope, no exit codes, no subprocess — just typed Rust.

pub mod error;
pub mod migration;
pub mod query;
pub mod safety;
pub mod store;
pub mod telemetry;

pub use error::{MemexError, MemexResult};
pub use query::{SearchHit, SearchReason, search, SearchOptions, TOKEN_BUDGET_SEARCH};
pub use store::{Fact, Memex, OpenOptions};

/// Open (or create) a memex database at `path`.
///
/// Runs schema validation and migration automatically.
/// Returns a `Memex` handle; all subsequent operations go through it.
pub fn open(path: &str) -> MemexResult<Memex> {
    Memex::open(path)
}
