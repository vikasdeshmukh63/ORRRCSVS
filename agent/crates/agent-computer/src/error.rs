//! Typed Computer Use errors.

#[derive(Debug, thiserror::Error)]
pub enum ComputerError {
    #[error("computer use is not authorized: {0}")]
    NotAuthorized(String),

    #[error("safety mode `{mode}` rejects action `{action}`: {reason}")]
    SafetyRejected {
        mode: String,
        action: String,
        reason: String,
    },

    #[error("emergency stop is active; desktop automation is frozen")]
    EmergencyStopped,

    #[error("session `{0}` was not found or already closed")]
    SessionNotFound(String),

    #[error("action verification failed: {0}")]
    VerificationFailed(String),

    #[error("irreversible action `{0}` requires explicit confirmation")]
    NeedsConfirmation(String),

    #[error("application `{0}` is not on the allowlist")]
    AppNotAllowlisted(String),

    #[error("sidecar IPC error: {0}")]
    Ipc(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

pub type ComputerResult<T> = Result<T, ComputerError>;
