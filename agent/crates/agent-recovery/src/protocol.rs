//! 7-step startup crash recovery protocol definitions and reports.

use serde::{Deserialize, Serialize};

/// Ordered startup recovery steps (Section: Crash Recovery Protocol).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryStep {
    /// 1. Verify SQLite WAL storage is open, migrated, and readable.
    VerifyStorage,
    /// 2. Drain unpublished transactional outbox rows in monotonic seq order.
    DrainOutbox,
    /// 3. Reclaim expired message visibility leases + promote scheduled/retry.
    ReclaimMessageLeases,
    /// 4. Expire zombie execution sessions and mark stale agent heartbeats.
    ExpireZombieSessions,
    /// 5. Reclaim expired task leases and promote blocked→ready DAG edges.
    ReclaimTaskLeases,
    /// 6. Classify interrupted tool_executions (idempotent fail vs ambiguous_crash).
    ClassifyToolExecutions,
    /// 7. Resume interrupted workflow executions without replaying completed nodes.
    ResumeWorkflows,
}

impl RecoveryStep {
    pub const ALL: [RecoveryStep; 7] = [
        Self::VerifyStorage,
        Self::DrainOutbox,
        Self::ReclaimMessageLeases,
        Self::ExpireZombieSessions,
        Self::ReclaimTaskLeases,
        Self::ClassifyToolExecutions,
        Self::ResumeWorkflows,
    ];

    pub fn number(self) -> u8 {
        match self {
            Self::VerifyStorage => 1,
            Self::DrainOutbox => 2,
            Self::ReclaimMessageLeases => 3,
            Self::ExpireZombieSessions => 4,
            Self::ReclaimTaskLeases => 5,
            Self::ClassifyToolExecutions => 6,
            Self::ResumeWorkflows => 7,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::VerifyStorage => "verify_storage",
            Self::DrainOutbox => "drain_outbox",
            Self::ReclaimMessageLeases => "reclaim_message_leases",
            Self::ExpireZombieSessions => "expire_zombie_sessions",
            Self::ReclaimTaskLeases => "reclaim_task_leases",
            Self::ClassifyToolExecutions => "classify_tool_executions",
            Self::ResumeWorkflows => "resume_workflows",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StepReport {
    pub step: String,
    pub step_number: u8,
    pub ok: bool,
    pub detail: String,
    pub counts: serde_json::Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StartupRecoveryReport {
    pub steps: Vec<StepReport>,
    pub ambiguous_tool_execution_ids: Vec<String>,
    pub approval_ids: Vec<String>,
    pub recovered_workflow_execution_ids: Vec<String>,
    pub elapsed_ms: i64,
}

impl StartupRecoveryReport {
    pub fn all_ok(&self) -> bool {
        self.steps.iter().all(|s| s.ok)
    }
}

/// Operator decision for an `ambiguous_crash` tool execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmbiguousResolution {
    /// Clear the ambiguity and return the parent task to `ready` for a fresh invoke.
    Retry,
    /// Mark the tool execution cancelled/skipped; return the parent task to `ready`.
    Skip,
}
