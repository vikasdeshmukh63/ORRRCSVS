//! Typed browser automation errors.

#[derive(Debug, thiserror::Error)]
pub enum BrowserError {
    #[error("browser session `{0}` not found")]
    SessionNotFound(String),

    #[error("tab `{0}` not found")]
    TabNotFound(String),

    #[error("element ref `{0}` is stale or unknown")]
    StaleRef(String),

    #[error("sensitive action `{action}` requires confirmation: {reason}")]
    NeedsConfirmation { action: String, reason: String },

    #[error("browser action blocked: {0}")]
    Blocked(String),

    #[error("navigation failed: {0}")]
    Navigation(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

pub type BrowserResult<T> = Result<T, BrowserError>;
