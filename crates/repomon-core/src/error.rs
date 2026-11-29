//! The crate-wide error type and `Result` alias.

use thiserror::Error;

/// Everything that can go wrong inside `repomon-core`.
#[derive(Debug, Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("git error: {0}")]
    Git(String),

    #[error("config error: {0}")]
    Config(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("agent runtime error: {0}")]
    Agent(String),

    #[error("local llm error: {0}")]
    LocalLlm(String),

    /// A helper process outlived its deadline and was killed. This never means its target is
    /// absent: the answer is unknown, so callers keep their last known state.
    #[error("timed out: {0}")]
    Timeout(String),

    #[error("{0}")]
    Other(String),
}

/// The crate-wide `Result`.
pub type Result<T> = std::result::Result<T, Error>;
