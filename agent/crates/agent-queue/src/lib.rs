//! ORRRCSVS Agent OS persistent messaging backbone (`agent-queue`, Sections 3 & 4):
//! - Broker-agnostic `MessageBroker` contract + durable `SqliteBroker`
//! - All 9 logical queues (`incoming_messages`, `agent_inbox:<id>`, `agent_outbox`, `task_execution`,
//!   `tool_execution`, `approval_requests`, `scheduled_messages`, `dead_letter_queue`, `priority_express`)
//! - All 17 typed message kinds with schema validation
//! - Complete 11-state delivery lifecycle (`CREATED` -> `QUEUED` -> `DELIVERED` -> `PROCESSING` ->
//!   `ACKNOWLEDGED` -> `COMPLETED`, plus `RETRY_PENDING`, `FAILED`, `DEAD_LETTER`, `EXPIRED`, `CANCELLED`)
//! - Anti-loop `MessageRouter` (delegation depth caps, self/circular delegation rejection, hop budgets)
//! - Idempotency deduplication, exponential backoff, visibility reaper, consumer concurrency caps, and `QueueMonitor`

#![forbid(unsafe_code)]

mod broker;
mod error;
mod router;
mod schema;

pub use broker::{
    BrokerConfig, LeasedMessage, MaintenanceReport, MessageBroker, MessageFilter, PublishOutcome,
    QueueMonitorSnapshot, QueueStats, RetryPolicy, SqliteBroker,
};
pub use error::{QueueError, QueueResult};
pub use router::{MessageRouter, RoutingPolicy};
pub use schema::{
    AgentMessagePayload, ApprovalRequestPayload, Envelope, MessagePriority, MessageStatus,
    MessageType, QueueName, TaskRequestPayload, ToolRequestPayload, UserMessagePayload,
    validate_envelope,
};
