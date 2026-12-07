//! Typed error domain for the Agent OS persistent messaging subsystem (`agent-queue`).

use agent_storage::StorageError;

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error("json payload error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("message validation failed for `{message_type}`: {reason}")]
    Validation {
        message_type: String,
        reason: String,
    },

    #[error("queue backpressure triggered on `{queue}`: depth {current} >= max {limit}")]
    Backpressure {
        queue: String,
        current: usize,
        limit: usize,
    },

    #[error("consumer `{consumer}` reached max concurrent in-flight limit ({limit})")]
    ConsumerConcurrencyLimit {
        consumer: String,
        limit: usize,
    },

    #[error("delegation depth {depth} exceeds maximum allowed depth {max_depth}")]
    MaxDelegationDepthExceeded {
        depth: u8,
        max_depth: u8,
    },

    #[error("circular agent delegation detected: `{target_agent}` is already in ancestor chain {chain:?}")]
    CircularDelegation {
        target_agent: String,
        chain: Vec<String>,
    },

    #[error("self-delegation is forbidden (`{agent}` cannot delegate a task to itself)")]
    SelfDelegation {
        agent: String,
    },

    #[error("conversation hop count {hops} exceeds maximum allowed hops {max_hops}")]
    MaxConversationHopsExceeded {
        hops: u32,
        max_hops: u32,
    },

    #[error("invalid or expired lease token for message `{message_id}`")]
    LeaseMismatch {
        message_id: String,
    },

    #[error("message `{message_id}` not found")]
    NotFound {
        message_id: String,
    },

    #[error("message `{message_id}` is in status `{status}`, expected {expected}")]
    InvalidMessageState {
        message_id: String,
        status: String,
        expected: &'static str,
    },
}

pub type QueueResult<T> = Result<T, QueueError>;
