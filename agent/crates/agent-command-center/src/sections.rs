//! The 8 Command Center sections and their snapshot DTOs.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Canonical 8-panel Command Center surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandCenterSection {
    Dashboard,
    AgentManager,
    MessageCenter,
    QueueMonitor,
    WorkflowBuilder,
    ComputerControl,
    TaskBoard,
    ExecutionInspector,
}

impl CommandCenterSection {
    pub const ALL: [CommandCenterSection; 8] = [
        Self::Dashboard,
        Self::AgentManager,
        Self::MessageCenter,
        Self::QueueMonitor,
        Self::WorkflowBuilder,
        Self::ComputerControl,
        Self::TaskBoard,
        Self::ExecutionInspector,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dashboard => "dashboard",
            Self::AgentManager => "agent_manager",
            Self::MessageCenter => "message_center",
            Self::QueueMonitor => "queue_monitor",
            Self::WorkflowBuilder => "workflow_builder",
            Self::ComputerControl => "computer_control",
            Self::TaskBoard => "task_board",
            Self::ExecutionInspector => "execution_inspector",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DashboardSnapshot {
    pub active_agents: u64,
    pub running_tasks: u64,
    pub pending_approvals: u64,
    pub queue_depth: u64,
    pub running_workflows: u64,
    pub ambiguous_tools: u64,
    pub health: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentRow {
    pub id: String,
    pub name: String,
    pub role: String,
    pub lifecycle_state: String,
    pub last_heartbeat_ms: Option<i64>,
    pub current_task_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MessageRow {
    pub message_id: String,
    pub queue_name: String,
    pub message_type: String,
    pub status: String,
    pub priority: i64,
    pub payload_scrubbed: Value,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WorkflowSummary {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub active_version: i64,
    pub recent_execution_status: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WorkflowGraphView {
    pub workflow_id: String,
    pub version: i64,
    pub graph: Value,
    pub nodes: Vec<WorkflowNodeView>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WorkflowNodeView {
    pub id: String,
    pub kind: String,
    pub status: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ComputerControlSnapshot {
    pub emergency_stop_hint: String,
    pub safety_modes: Vec<String>,
    pub recent_desktop_events: u64,
    pub note: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TaskBoardColumn {
    pub status: String,
    pub tasks: Vec<TaskCard>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TaskCard {
    pub id: String,
    pub title: String,
    pub priority: i64,
    pub assigned_agent_id: Option<String>,
    pub progress_pct: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExecutionInspectorSnapshot {
    pub recent_tool_executions: Vec<ToolExecRow>,
    pub recent_workflow_executions: Vec<WorkflowExecRow>,
    pub pending_approvals: Vec<ApprovalCard>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolExecRow {
    pub id: String,
    pub tool_name: String,
    pub status: String,
    pub is_idempotent: bool,
    pub side_effect_committed: bool,
    pub started_at_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WorkflowExecRow {
    pub id: String,
    pub workflow_id: String,
    pub status: String,
    pub started_at_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ApprovalCard {
    pub id: String,
    pub requested_action: String,
    pub action_category: String,
    pub reason: String,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommandCenterSnapshot {
    pub project_id: String,
    pub generated_at_ms: i64,
    pub dashboard: DashboardSnapshot,
    pub agents: Vec<AgentRow>,
    pub messages: Vec<MessageRow>,
    pub queue_monitor: Value,
    pub workflows: Vec<WorkflowSummary>,
    pub workflow_graph: Option<WorkflowGraphView>,
    pub computer: ComputerControlSnapshot,
    pub task_board: Vec<TaskBoardColumn>,
    pub executions: ExecutionInspectorSnapshot,
    pub threat_gates: ThreatGateReport,
    pub perf_gates: PerfGateReport,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ThreatGateReport {
    pub workspace_escape_denied: bool,
    pub secrets_scrubbed: bool,
    pub non_idempotent_guard_active: bool,
    pub max_delegation_depth: u8,
    pub findings: Vec<String>,
    pub ok: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PerfGateReport {
    pub message_limit: usize,
    pub task_limit: usize,
    pub agent_limit: usize,
    pub snapshot_row_budget: usize,
    pub rows_returned: usize,
    pub within_budget: bool,
    pub findings: Vec<String>,
}
