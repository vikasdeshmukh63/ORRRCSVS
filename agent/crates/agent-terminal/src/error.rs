//! Typed managed-terminal errors.

#[derive(Debug, thiserror::Error)]
pub enum TerminalError {
    #[error("terminal session `{0}` not found")]
    SessionNotFound(String),

    #[error("command blocked by policy: {0}")]
    Blocked(String),

    #[error("command requires approval: {0}")]
    NeedsApproval(String),

    #[error("session is not running")]
    NotRunning,

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

pub type TerminalResult<T> = Result<T, TerminalError>;
