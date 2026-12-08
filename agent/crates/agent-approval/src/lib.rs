//! ORRRCSVS Agent OS durable HITL approval engine (`agent-approval`, Phase 9):
//! - Deterministic `PolicyEngine` (workspace bounds, git push, desktop, payment, egress)
//! - Durable `approvals` rows with ApproveOnce / ApproveForTask / Deny / CancelTask
//! - Outbox events `approval.requested` / `approval.resolved`

#![forbid(unsafe_code)]

mod error;
mod model;
mod policy;
mod service;

pub use error::{ApprovalError, ApprovalResult};
pub use model::{
    ActionCategory, ApprovalDecision, ApprovalRecord, ApprovalStatus, CreateApprovalRequest,
};
pub use policy::{
    ActionRequest, PolicyConfig, PolicyEngine, PolicyVerdict, escapes_workspace,
};
pub use service::{ApprovalService, AuthorizeOutcome};
