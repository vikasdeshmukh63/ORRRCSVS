//! ORRRCSVS Agent OS central task management engine (`agent-tasks`, Section 6):
//! - 10-status hierarchical task state machine (`inbox` .. `cancelled`)
//! - Parent-child trees and finish-to-start dependency DAGs with cycle detection
//! - Lease ownership with fencing tokens for crash-safe worker reclaim
//! - Transactional outbox events (`task.created`, `task.assigned`, `task.completed`, `task.failed`)
//! - Stateless context reconstruction for interrupted tasks

#![forbid(unsafe_code)]

mod error;
mod manager;
mod model;

pub use error::{TaskError, TaskResult};
pub use manager::TaskManager;
pub use model::{
    CreateTaskRequest, LeaseReclaimReport, TaskDependency, TaskLease, TaskPriority, TaskRecord,
};
