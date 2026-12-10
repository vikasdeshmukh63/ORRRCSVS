//! ORRRCSVS Agent OS startup crash recovery (`agent-recovery`, Phase 8):
//! - Ordered 7-step protocol: storage → outbox → message leases → sessions/agents →
//!   task leases → tool classification → workflow resume
//! - Two-phase `tool_executions` intent log with `side_effect_committed`
//! - Non-idempotent incomplete tools become `ambiguous_crash` and park tasks for HITL

#![forbid(unsafe_code)]

mod error;
mod manager;
mod protocol;
mod tools;

pub use error::{RecoveryError, RecoveryResult};
pub use manager::{RecoveryContext, StartupRecoveryManager};
pub use protocol::{
    AmbiguousResolution, RecoveryStep, StartupRecoveryReport, StepReport,
};
pub use tools::{
    BeginToolExecution, ToolExecStatus, ToolExecutionRecord, ToolIntentLog, is_forced_non_idempotent,
};
