//! Command Center errors.

use agent_approval::ApprovalError;
use agent_queue::QueueError;
use agent_registry::RegistryError;
use agent_storage::StorageError;
use agent_tasks::TaskError;
use agent_workflow::WorkflowError;

#[derive(Debug, thiserror::Error)]
pub enum CommandCenterError {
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

    #[error(transparent)]
    Approval(#[from] ApprovalError),

    #[error("json error: {0}")]
    Json(serde_json::Error),

    #[error("{0}")]
    Invalid(String),
}

impl From<rusqlite::Error> for CommandCenterError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Storage(StorageError::from(value))
    }
}

impl From<serde_json::Error> for CommandCenterError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

pub type CommandCenterResult<T> = Result<T, CommandCenterError>;
