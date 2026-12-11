//! Typed errors for the durable workflow engine.

use agent_storage::StorageError;

#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error("json error: {0}")]
    Json(serde_json::Error),

    #[error("workflow `{workflow_id}` was not found")]
    NotFound { workflow_id: String },

    #[error("execution `{execution_id}` was not found")]
    ExecutionNotFound { execution_id: String },

    #[error("workflow graph invalid: {0}")]
    InvalidGraph(String),

    #[error("node `{node_id}` failed: {reason}")]
    NodeFailed { node_id: String, reason: String },

    #[error("execution `{execution_id}` is waiting for approval on node `{node_id}`")]
    WaitingForApproval {
        execution_id: String,
        node_id: String,
    },

    #[error("{0}")]
    Invalid(String),
}

impl From<rusqlite::Error> for WorkflowError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Storage(StorageError::from(value))
    }
}

impl From<serde_json::Error> for WorkflowError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

pub type WorkflowResult<T> = Result<T, WorkflowError>;
