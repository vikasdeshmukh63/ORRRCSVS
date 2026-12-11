//! Host-level errors for Agent OS runtime integration.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Storage(#[from] agent_storage::StorageError),
    #[error(transparent)]
    Recovery(#[from] agent_recovery::RecoveryError),
    #[error(transparent)]
    Queue(#[from] agent_queue::QueueError),
    #[error(transparent)]
    Task(#[from] agent_tasks::TaskError),
    #[error(transparent)]
    Registry(#[from] agent_registry::RegistryError),
    #[error(transparent)]
    Orch(#[from] agent_orch::OrchestratorError),
    #[error(transparent)]
    Approval(#[from] agent_approval::ApprovalError),
    #[error(transparent)]
    Agent(#[from] agent_core::AgentError),
    #[error(transparent)]
    Workflow(#[from] agent_workflow::WorkflowError),
    #[error("{0}")]
    Invalid(String),
    #[error("agent OS host is not running")]
    NotRunning,
    #[error("agent OS host is already running")]
    AlreadyRunning,
}

pub type RuntimeResult<T> = Result<T, RuntimeError>;
