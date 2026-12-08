//! ORRRCSVS Agent OS Command Center view-models (`agent-command-center`, Phase 9–10):
//! - 8-section snapshots (Dashboard, Agents, Messages, Queues, Workflows, Computer, Tasks, Executions)
//! - Workflow graph inspector for the visual editor
//! - Threat gates (secret scrub, workspace policy flags) and perf row-budget gates
//!
//! GPUI workbench binds to these DTOs via a later thin hook; this crate stays `#![forbid(unsafe_code)]`
//! under `agent/` and does not touch `native/`.

#![forbid(unsafe_code)]

mod error;
mod scrub;
mod sections;
mod service;

pub use error::{CommandCenterError, CommandCenterResult};
pub use scrub::{scrub_json, scrub_text};
pub use sections::{
    AgentRow, ApprovalCard, CommandCenterSection, CommandCenterSnapshot, ComputerControlSnapshot,
    DashboardSnapshot, ExecutionInspectorSnapshot, MessageRow, PerfGateReport, TaskBoardColumn,
    TaskCard, ThreatGateReport, ToolExecRow, WorkflowExecRow, WorkflowGraphView, WorkflowNodeView,
    WorkflowSummary,
};
pub use service::{CommandCenterContext, CommandCenterService};
