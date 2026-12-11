//! Boot configuration for the Agent OS host.

use std::path::PathBuf;
use std::time::Duration;

use agent_orch::ExecutionStrategy;
use agent_storage::ProjectId;

/// How tool backends are selected at boot.
#[derive(Clone, Debug)]
pub struct ToolBackendConfig {
    /// Path to `orca-computerd`. When unset, computer tools fail closed.
    pub computerd_path: Option<PathBuf>,
    /// Path to Playwright / `orca-browserd` worker. When unset, browser tools fail closed.
    pub browser_worker_path: Option<PathBuf>,
    /// When true, Ask-class terminal commands are treated as pre-approved at the pool layer
    /// (durable ApprovalBridge still gates sensitive tools via AgentLoop).
    pub terminal_pool_preapproved: bool,
}

impl Default for ToolBackendConfig {
    fn default() -> Self {
        Self {
            computerd_path: None,
            browser_worker_path: None,
            terminal_pool_preapproved: false,
        }
    }
}

/// Process-level Agent OS configuration.
#[derive(Clone, Debug)]
pub struct AgentOsConfig {
    pub workspace_root: PathBuf,
    pub project_name: Option<String>,
    pub strategy: ExecutionStrategy,
    pub max_parallel: usize,
    pub worker_visibility: Duration,
    pub poll_idle: Duration,
    pub outbox_poll: Duration,
    pub approval_poll: Duration,
    pub tools: ToolBackendConfig,
    /// When set, AgentLoop uses this model id (MockProvider ignores network).
    pub model: String,
    /// Use deterministic MockProvider (tests / offline CLI).
    pub use_mock_provider: bool,
    /// Record JSONL traces under `.orca/traces`.
    pub record_traces: bool,
    pub max_steps: usize,
}

impl AgentOsConfig {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            project_name: Some("workspace".into()),
            strategy: ExecutionStrategy::Parallel,
            max_parallel: 4,
            worker_visibility: Duration::from_secs(30),
            poll_idle: Duration::from_millis(20),
            outbox_poll: Duration::from_millis(50),
            approval_poll: Duration::from_millis(50),
            tools: ToolBackendConfig::default(),
            model: "mock".into(),
            use_mock_provider: true,
            record_traces: true,
            max_steps: 96,
        }
    }

    pub fn with_strategy(mut self, strategy: ExecutionStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    pub fn with_mock_provider(mut self, enabled: bool) -> Self {
        self.use_mock_provider = enabled;
        self
    }
}

/// Snapshot of recovery outcomes exposed for tests and Command Center.
#[derive(Clone, Debug, Default)]
pub struct RecoveryReportView {
    pub all_ok: bool,
    pub drained_outbox: usize,
    pub ambiguous_tool_execution_ids: Vec<String>,
    pub approval_ids: Vec<String>,
    pub recovered_workflow_execution_ids: Vec<String>,
    pub elapsed_ms: i64,
    pub project_id: Option<ProjectId>,
}
