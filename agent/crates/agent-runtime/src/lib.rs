//! ORRRCSVS Agent OS production runtime host (`agent-runtime`).
//!
//! Wires Phases 1–10 into a single bootable facade:
//! - Startup crash recovery (`agent-recovery`)
//! - Durable inbox workers + orchestrator (`agent-registry` / `agent-orch`)
//! - Real `AgentLoop` execution (`agent-core`)
//! - Verified terminal / browser / computer tools with intent-log idempotency
//! - Durable HITL approvals (`agent-approval`)
//! - Cross-cutting EventBus → TraceStore bridging

#![forbid(unsafe_code)]

mod approvals;
mod config;
mod error;
mod handler;
mod host;
mod tools;
mod trace;

pub use approvals::{
    ApprovalBridge, SharedApprovals, category_for_tool, default_policy, resolve_approval,
};
pub use config::{AgentOsConfig, RecoveryReportView, ToolBackendConfig};
pub use error::{RuntimeError, RuntimeResult};
pub use handler::{AgentLoopInboxHandler, HandlerDeps, mock_provider, verified_result_text};
pub use host::{AgentOsHost, SubmitReport};
pub use tools::{
    IntentLoggedTool, build_tool_registry, register_intent_logged_runtime_tools,
};
pub use trace::{TraceBridge, trace_contains};
