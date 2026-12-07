use thiserror::Error;

pub type AgentResult<T> = Result<T, AgentError>;

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("provider error: {0}")]
    Provider(String),
    #[error("tool `{name}` failed: {message}")]
    Tool { name: String, message: String },
    #[error("unknown tool `{0}`")]
    UnknownTool(String),
    #[error("tool `{0}` is not allowed in {1} mode")]
    PermissionDenied(String, String),
    #[error("cancelled")]
    Cancelled,
    #[error("step budget exceeded ({0} steps)")]
    StepBudget(usize),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}
