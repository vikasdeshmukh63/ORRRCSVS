//! Typed errors for the Agent Registry, lifecycle, and A2A runtime.

use agent_queue::QueueError;
use agent_storage::StorageError;
use agent_tasks::TaskError;

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Queue(#[from] QueueError),

    #[error(transparent)]
    Task(#[from] TaskError),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("agent `{0}` is not in a runnable state")]
    NotRunnable(String),

    #[error("resource quota exceeded: {0}")]
    QuotaExceeded(String),

    #[error("import validation failed: {0}")]
    ImportInvalid(String),

    #[error("{0}")]
    Invalid(String),
}

pub type RegistryResult<T> = Result<T, RegistryError>;
