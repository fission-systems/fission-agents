use std::path::PathBuf;

use thiserror::Error;

/// Errors returned by configuration loading, state persistence, provider plumbing and the engine.
#[derive(Debug, Error)]
pub enum AgentError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid JSON in {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("configuration error: {0}")]
    Config(String),
    #[error("workspace error: {0}")]
    Workspace(String),
    #[error("state error: {0}")]
    State(String),
    #[error("unknown task kind: {0}")]
    UnknownKind(String),
    #[error("prompt not found: {0}")]
    PromptNotFound(String),
    #[error("verification error: {0}")]
    Verification(String),
    #[error("GitHub error: {0}")]
    GitHub(String),
    #[error("contract error: {0}")]
    Contract(String),
}

pub type Result<T> = std::result::Result<T, AgentError>;

pub(crate) fn io_err(path: impl Into<PathBuf>, source: std::io::Error) -> AgentError {
    AgentError::Io {
        path: path.into(),
        source,
    }
}

pub(crate) fn json_err(path: impl Into<PathBuf>, source: serde_json::Error) -> AgentError {
    AgentError::Json {
        path: path.into(),
        source,
    }
}
