//! ORRRCSVS Agent OS persistent storage foundation (`agent-storage`):
//! - Versioned SQLite WAL pool (`.orca/agent-os.db` + `~/.orca/User/agent-os-user.db`)
//! - Normalized 21-table relational schema & hot-path indexes
//! - Core domain identifiers, actor addressing, lifecycle state machines, and resource quotas
//! - Transactional outbox persistence primitives

#![forbid(unsafe_code)]

mod contracts;
mod error;
mod migrations;
mod pool;

pub use contracts::{
    ActorId, AgentConfigId, AgentId, AgentLifecycleState, ApprovalId, ConversationId,
    CorrelationId, ExecutionSessionId, MessageId, NewOutboxEvent, OutboxRecord, ProjectId,
    ResourceQuota, ScheduleId, TaskId, TaskLifecycleStatus, UserId, WorkflowExecutionId,
    WorkflowId, now_unix_ms,
};
pub use error::{StorageError, StorageResult};
pub use migrations::{
    AppliedMigration, MIGRATIONS, Migration, REQUIRED_TABLES, fnv1a_hex, list_applied_migrations,
    run_migrations,
};
pub use pool::{
    AgentStorage, StorageBackend, StoragePaths, insert_outbox_event_tx, query_outbox_rows,
};
