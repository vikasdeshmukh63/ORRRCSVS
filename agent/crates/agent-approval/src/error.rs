//! Typed approval / policy errors.

use agent_storage::StorageError;

#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error("json error: {0}")]
    Json(serde_json::Error),

    #[error("approval `{approval_id}` was not found")]
    NotFound { approval_id: String },

    #[error("approval `{approval_id}` is not pending (status={status})")]
    NotPending { approval_id: String, status: String },

    #[error("policy denied: {0}")]
    Denied(String),

    #[error("{0}")]
    Invalid(String),
}

impl From<rusqlite::Error> for ApprovalError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Storage(StorageError::from(value))
    }
}

impl From<serde_json::Error> for ApprovalError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

pub type ApprovalResult<T> = Result<T, ApprovalError>;
