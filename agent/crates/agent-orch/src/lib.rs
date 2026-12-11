//! ORRRCSVS multi-agent orchestration.
//!
//! A `Supervisor` asks the Planner for a plan (a small DAG of subtasks, each with a role and the paths it may
//! change), then runs it. Each subtask is one `AgentLoop` with its role's mode and model:
//!
//! - `AgentRole`: Planner, Research, Frontend, Backend, Testing, Debugging and Reviewer.
//! - `FileLeaseManager`: exclusive path leases, so two members never write the same file at once.
//! - `LeaseGuard`: refuses a file write outside the member's leases at the moment of the call.
//! - `ModelRouter`: picks the provider and model per role.
//!
//! Team runs never prompt for approval, so a member can not run a terminal command or a web request.

#![forbid(unsafe_code)]

mod guard;
mod lease;
mod orchestrator;
mod plan;
mod role;
mod router;
mod scripted;
mod supervisor;

pub use guard::{FILE_WRITE_TOOLS, LeaseGuard, named_paths};
pub use lease::{FileLeaseManager, LeaseBlocked, LeaseConflict, LeaseSet, normalize_path};
pub use orchestrator::{
    ExecutionStrategy, OrchestrationReport, OrchestratorConfig, OrchestratorError, OrchestratorResult,
    OrchestratorService, demo_auth_plan,
};
pub use plan::{MAX_TASKS, PlanError, SubTask, parse_plan, validate_plan};
pub use role::AgentRole;
pub use router::{ModelRouter, RouteTarget};
pub use scripted::{ScriptedProvider, text_reply, tool_reply};
pub use supervisor::{
    DEFAULT_MAX_PARALLEL, Supervisor, SupervisorConfig, SupervisorEvent, SupervisorReport, TaskReport, TaskStatus, ToolFactory,
};
