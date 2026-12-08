//! Verified runtime tool adapters registered into `agent-core::ToolRegistry`.

mod browser;
mod computer;
mod intent;
mod terminal;

use std::sync::Arc;

use agent_core::ToolRegistry;
use agent_recovery::ToolIntentLog;
use agent_storage::{AgentId, ProjectId, TaskId};
use agent_terminal::TerminalPool;

use crate::config::ToolBackendConfig;
pub use intent::IntentLoggedTool;

/// Build the production tool registry for a workspace host.
pub fn build_tool_registry(
    workspace_root: impl Into<std::path::PathBuf>,
    backends: &ToolBackendConfig,
) -> (ToolRegistry, TerminalPool) {
    let workspace_root = workspace_root.into();
    let pool = TerminalPool::new(&workspace_root);
    let mut registry = ToolRegistry::new();
    terminal::register_terminal_tools(
        &mut registry,
        pool.clone(),
        backends.terminal_pool_preapproved,
    );
    browser::register_browser_tools(&mut registry, backends.browser_worker_path.clone());
    computer::register_computer_tools(&mut registry, backends.computerd_path.clone());
    (registry, pool)
}

/// Register intent-logged copies of the standard runtime tools into `registry`.
pub fn register_intent_logged_runtime_tools(
    registry: &mut ToolRegistry,
    workspace_root: impl Into<std::path::PathBuf>,
    backends: &ToolBackendConfig,
    intents: ToolIntentLog,
    project_id: ProjectId,
    task_id: Option<TaskId>,
    agent_id: Option<AgentId>,
) -> TerminalPool {
    let (base, pool) = build_tool_registry(workspace_root, backends);
    for name in [
        "terminal_start",
        "terminal_poll",
        "terminal_kill",
        "browser_navigate",
        "browser_snapshot",
        "computer_screenshot",
        "computer_click",
    ] {
        if let Some(tool) = base.get(name) {
            let idempotent = matches!(name, "terminal_poll" | "browser_snapshot" | "computer_screenshot");
            registry.register(Arc::new(IntentLoggedTool::new(
                tool,
                intents.clone(),
                project_id.clone(),
                task_id.clone(),
                agent_id.clone(),
                idempotent,
            )));
        }
    }
    pool
}
