//! Shared error type used by both the library and the CLI.
//!
//! Library callers match on variants (`MemexError::NotFound` → retry or skip).
//! The CLI converts to exit codes and JSON envelopes in `src/main.rs` —
//! nothing here couples the library to CLI concerns.

use std::fmt;

#[derive(Debug)]
pub enum MemexError {
    /// A requested fact, migration, or resource does not exist.
    NotFound(String),
    /// Invalid argument — bad query, bad flag, malformed input.
    InvalidArgument(String),
    /// Underlying I/O error (file, socket, etc.).
    Io(std::io::Error),
    /// Serialization / deserialization failure.
    Serde(serde_json::Error),
    /// Database corruption detected (quick_check, FTS integrity-check, etc.).
    Corrupt(String),
    /// Internal logic error — should not happen in correct usage.
    Internal(String),
}

pub type MemexResult<T> = Result<T, MemexError>;

impl fmt::Display for MemexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MemexError::NotFound(msg) => write!(f, "not found: {msg}"),
            MemexError::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            MemexError::Io(err) => write!(f, "io error: {err}"),
            MemexError::Serde(err) => write!(f, "serialization error: {err}"),
            MemexError::Corrupt(msg) => write!(f, "store corrupted: {msg}"),
            MemexError::Internal(msg) => write!(f, "internal: {msg}"),
        }
    }
}

impl std::error::Error for MemexError {}

impl From<std::io::Error> for MemexError {
    fn from(err: std::io::Error) -> Self {
        MemexError::Io(err)
    }
}

impl From<serde_json::Error> for MemexError {
    fn from(err: serde_json::Error) -> Self {
        MemexError::Serde(err)
    }
}

impl From<rusqlite::Error> for MemexError {
    fn from(err: rusqlite::Error) -> Self {
        match &err {
            rusqlite::Error::SqliteFailure(ffi_err, _)
                if ffi_err.code as i32 == rusqlite::ffi::SQLITE_BUSY =>
            {
                MemexError::Internal(format!("database busy: {err}"))
            }
            rusqlite::Error::SqliteFailure(ffi_err, _)
                if ffi_err.code as i32 == rusqlite::ffi::SQLITE_CONSTRAINT =>
            {
                MemexError::InvalidArgument(format!(
                    "database constraint violation: {err}"
                ))
            }
            _ => MemexError::Internal(err.to_string()),
        }
    }
}

// CLI-only exit-code mapping lives in src/main.rs — deliberately not here.
