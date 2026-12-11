//! Typed recovery errors.

use agent_queue::QueueError;
use agent_registry::RegistryError;
use agent_storage::StorageError;
use agent_tasks::TaskError;
use agent_workflow::WorkflowError;

#[derive(Debug, thiserror::Error)]
pub enum RecoveryError {
    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error(transparent)]
    Queue(#[from] QueueError),

    #[error(transparent)]
    Task(#[from] TaskError),

    #[error(transparent)]
    Registry(#[from] RegistryError),

    #[error(transparent)]
    Workflow(#[from] WorkflowError),

    #[error("json error: {0}")]
    Json(serde_json::Error),

    #[error("tool execution `{tool_execution_id}` was not found")]
    ToolExecutionNotFound { tool_execution_id: String },

    #[error("tool `{tool_name}` is not registered")]
    ToolNotRegistered { tool_name: String },

    #[error("recovery step `{step}` failed: {reason}")]
    StepFailed { step: String, reason: String },

    #[error("{0}")]
    Invalid(String),
}

impl From<rusqlite::Error> for RecoveryError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Storage(StorageError::from(value))
    }
}

impl From<serde_json::Error> for RecoveryError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

pub type RecoveryResult<T> = Result<T, RecoveryError>;
