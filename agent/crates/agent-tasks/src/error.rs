//! Typed errors for the Agent OS task management engine.

use agent_storage::StorageError;

#[derive(Debug, thiserror::Error)]
pub enum TaskError {
    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("task `{task_id}` has a dependency cycle involving `{via}`")]
    DependencyCycle { task_id: String, via: String },

    #[error("dependency `{depends_on}` for task `{task_id}` was not found")]
    MissingDependency { task_id: String, depends_on: String },

    #[error("lease mismatch for task `{task_id}`: expected `{expected}`, got `{got}`")]
    LeaseMismatch {
        task_id: String,
        expected: String,
        got: String,
    },

    #[error("fencing token mismatch for task `{task_id}`: expected {expected}, got {got}")]
    FencingMismatch {
        task_id: String,
        expected: i64,
        got: i64,
    },

    #[error("task `{task_id}` is not ready: {reason}")]
    NotReady { task_id: String, reason: String },

    #[error("delegation depth {depth} exceeds max {max}")]
    MaxDelegationDepth { depth: u8, max: u8 },

    #[error("{0}")]
    Invalid(String),
}

pub type TaskResult<T> = Result<T, TaskError>;
