//! Typed scheduler errors.

use agent_storage::StorageError;
use agent_workflow::WorkflowError;

#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error(transparent)]
    Workflow(#[from] WorkflowError),

    #[error("json error: {0}")]
    Json(serde_json::Error),

    #[error("schedule `{schedule_id}` was not found")]
    NotFound { schedule_id: String },

    #[error("invalid cron expression: {0}")]
    InvalidCron(String),

    #[error("{0}")]
    Invalid(String),
}

impl From<rusqlite::Error> for SchedulerError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Storage(StorageError::from(value))
    }
}

impl From<serde_json::Error> for SchedulerError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

pub type SchedulerResult<T> = Result<T, SchedulerError>;
