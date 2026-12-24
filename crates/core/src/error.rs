//! Error type shared by the core crate.

use thiserror::Error;

/// Errors raised by core domain, storage and vault operations.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("compliance violation: {0}")]
    Compliance(String),
    #[error("storage error: {0}")]
    Storage(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("another pill-router instance already holds the data directory lock at {0}")]
    AlreadyRunning(String),
    #[error("vault error: {0}")]
    Vault(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid input: {0}")]
    Invalid(String),
    /// An account has no credential to call its provider with, and trying
    /// again changes nothing: it must sign in, or is ACP-only. Any other
    /// failure to get one may pass.
    #[error("invalid input: {0}")]
    NoCredential(String),
    /// The thing being created already exists (e.g. an add-only save hit a
    /// saved ID).
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

pub type CoreResult<T> = Result<T, CoreError>;
