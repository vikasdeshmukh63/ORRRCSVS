//! Centralized Agent Runtime primitives (Phase 3):
//! - `ExecutionId` and the 11-state `AgentRunState` machine
//! - `PauseController` / `PauseGate` for pausing and resuming active runs
//! - `UsageMetrics` & provider/model token cost estimation
//! - `TraceStore` persistent JSONL execution trace inspector (`.orca/traces/<execution-id>.jsonl`)
//! - Post-edit `VerificationReport` gate ensuring agents verify edits before claiming completion

use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use uuid::Uuid;

use crate::changes::ChangeTracker;
use crate::error::{AgentError, AgentResult};
use crate::host::{DiagnosticSeverity, IdeHostBridge};
use crate::session::now_unix_ms;

/// Unique identifier for a single agent task execution run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExecutionId(Uuid);

impl ExecutionId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ExecutionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ExecutionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for ExecutionId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(Uuid::parse_str(s)?))
    }
}

/// All 11 observable states of the centralized Agent Runtime.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunState {
    #[default]
    Idle,
    Thinking,
    Planning,
    Executing,
    WaitingForApproval,
    RunningTools,
    Reviewing,
    Completed,
    Failed,
    Cancelled,
    Paused,
}

impl AgentRunState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Thinking => "Thinking",
            Self::Planning => "Planning",
            Self::Executing => "Executing",
            Self::WaitingForApproval => "Waiting for Approval",
            Self::RunningTools => "Running Tools",
            Self::Reviewing => "Reviewing & Verifying",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Paused => "Paused",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn is_active(self) -> bool {
        !matches!(self, Self::Idle | Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Cooperative pause/resume controller for long-running agent tasks.
#[derive(Clone)]
pub struct PauseController {
    tx: watch::Sender<bool>,
}

impl PauseController {
    pub fn new() -> (Self, watch::Receiver<bool>) {
        let (tx, rx) = watch::channel(false);
        (Self { tx }, rx)
    }

    pub fn pause(&self) {
        let _ = self.tx.send(true);
    }

    pub fn resume(&self) {
        let _ = self.tx.send(false);
    }

    pub fn is_paused(&self) -> bool {
        *self.tx.borrow()
    }
}

/// Cumulative token, latency, retry, and cost metrics for an execution run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageMetrics {
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
    pub total_tokens: usize,
    pub tool_calls: usize,
    pub retries: usize,
    pub duration_ms: u64,
    pub estimated_cost_usd: f64,
}

impl UsageMetrics {
    pub fn record_step(&mut self, model: &str, prompt_tokens: usize, completion_tokens: usize) {
        self.prompt_tokens += prompt_tokens;
        self.completion_tokens += completion_tokens;
        self.total_tokens = self.prompt_tokens + self.completion_tokens;
        self.estimated_cost_usd += estimate_cost_usd(model, prompt_tokens, completion_tokens);
    }
}

/// Approximate USD cost per step from model family pricing (per 1M input / output tokens).
/// Local models (Ollama, vLLM, mock) always return `$0.0`.
pub fn estimate_cost_usd(model: &str, prompt_tokens: usize, completion_tokens: usize) -> f64 {
    let m = model.to_ascii_lowercase();
    if m.is_empty()
        || m == "mock"
        || m.contains("llama")
        || m.contains("qwen")
        || m.contains("codellama")
        || m.contains("mistral")
        || m.contains("deepseek-r1:")
    {
        return 0.0;
    }
    let (in_per_m, out_per_m) = if m.contains("opus") {
        (15.0, 75.0)
    } else if m.contains("sonnet") {
        (3.0, 15.0)
    } else if m.contains("haiku") {
        (0.80, 4.0)
    } else if m.contains("gpt-4o-mini") || m.contains("gpt-4.1-mini") || m.contains("gemini-2.0-flash") || m.contains("flash") {
        (0.15, 0.60)
    } else if m.contains("o4-mini") || m.contains("o3-mini") {
        (1.10, 4.40)
    } else if m.contains("gpt-4o") || m.contains("gpt-4.1") || m.contains("gemini-2.5-pro") {
        (2.50, 10.0)
    } else {
        (1.0, 3.0)
    };
    (prompt_tokens as f64 / 1_000_000.0) * in_per_m + (completion_tokens as f64 / 1_000_000.0) * out_per_m
}

/// Structured JSONL trace record for deterministic audit & observability inspection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TraceRecord {
    pub execution_id: String,
    pub timestamp_ms: u128,
    pub event: String,
    #[serde(default)]
    pub state: Option<AgentRunState>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub detail: String,
}

/// Appends and reads per-execution JSONL traces under `<workspace>/.orca/traces/<execution-id>.jsonl`.
#[derive(Clone, Debug)]
pub struct TraceStore {
    root: PathBuf,
}

impl TraceStore {
    pub fn in_workspace(workspace_root: impl Into<PathBuf>) -> Self {
        Self { root: workspace_root.into().join(".orca").join("traces") }
    }

    pub fn trace_path(&self, id: &ExecutionId) -> PathBuf {
        self.root.join(format!("{id}.jsonl"))
    }

    pub async fn append(&self, id: &ExecutionId, record: &TraceRecord) -> AgentResult<()> {
        fs::create_dir_all(&self.root).await?;
        let mut line = serde_json::to_string(record).map_err(|e| AgentError::Other(e.into()))?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.trace_path(id))
            .await?;
        file.write_all(line.as_bytes()).await?;
        Ok(())
    }

    pub fn append_sync(&self, id: &ExecutionId, record: &TraceRecord) {
        if std::fs::create_dir_all(&self.root).is_err() {
            return;
        }
        let Ok(mut line) = serde_json::to_string(record) else {
            return;
        };
        line.push('\n');
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.trace_path(id))
        {
            let _ = std::io::Write::write_all(&mut file, line.as_bytes());
        }
    }

    pub async fn read(&self, id: &ExecutionId) -> AgentResult<Vec<TraceRecord>> {
        let path = self.trace_path(id);
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let text = fs::read_to_string(path).await?;
        let mut out = Vec::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            if let Ok(rec) = serde_json::from_str::<TraceRecord>(line) {
                out.push(rec);
            }
        }
        Ok(out)
    }
}

/// Outcome of the post-edit Verification Gate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerificationReport {
    pub checked_files: usize,
    pub issues: Vec<String>,
}

impl VerificationReport {
    pub fn passed(&self) -> bool {
        self.issues.is_empty()
    }

    pub fn feedback_prompt(&self) -> Option<String> {
        if self.issues.is_empty() {
            return None;
        }
        let mut out = String::from(
            "Post-edit verification detected issues in your modified files. Please fix them before concluding:\n",
        );
        for issue in &self.issues {
            out.push_str("- ");
            out.push_str(issue);
            out.push('\n');
        }
        Some(out)
    }
}

/// Verifies all files touched in `changes` for:
/// 1. Live IDE `ERROR` diagnostics reported via `IdeHostBridge`
/// 2. Unresolved git conflict markers (`<<<<<<<`, `>>>>>>>`)
/// 3. Malformed JSON syntax in `.json` files
pub fn verify_workspace_changes(
    workspace_root: &Path,
    changes: &ChangeTracker,
    host_bridge: Option<&dyn IdeHostBridge>,
) -> VerificationReport {
    let list = changes.list();
    let mut issues = Vec::new();
    for item in &list {
        let full = workspace_root.join(&item.path);
        if !full.is_file() {
            continue;
        }
        if let Some(bridge) = host_bridge {
            for diag in bridge.diagnostics(Some(&item.path)) {
                if diag.severity == DiagnosticSeverity::Error {
                    issues.push(format!("[IDE Error] {}:{}: {}", diag.file, diag.line, diag.message));
                }
            }
        }
        if let Ok(text) = std::fs::read_to_string(&full) {
            for (idx, line) in text.lines().enumerate() {
                if line.starts_with("<<<<<<< ") || line.starts_with(">>>>>>> ") {
                    issues.push(format!("[Conflict Marker] {}:{} contains unresolved conflict marker", item.path, idx + 1));
                    break;
                }
            }
            if full.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Err(err) = serde_json::from_str::<serde_json::Value>(&text) {
                    issues.push(format!("[Invalid JSON] {}: {err}", item.path));
                }
            }
        }
    }
    VerificationReport { checked_files: list.len(), issues }
}

pub fn trace_state_record(id: &ExecutionId, state: AgentRunState, detail: impl Into<String>) -> TraceRecord {
    TraceRecord {
        execution_id: id.to_string(),
        timestamp_ms: now_unix_ms(),
        event: "state_changed".into(),
        state: Some(state),
        tool: None,
        duration_ms: None,
        is_error: state == AgentRunState::Failed,
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{HostDiagnostic, SnapshotHostBridge};

    #[test]
    fn all_eleven_states_have_labels_and_lifecycle_flags() {
        let states = [
            AgentRunState::Idle,
            AgentRunState::Thinking,
            AgentRunState::Planning,
            AgentRunState::Executing,
            AgentRunState::WaitingForApproval,
            AgentRunState::RunningTools,
            AgentRunState::Reviewing,
            AgentRunState::Completed,
            AgentRunState::Failed,
            AgentRunState::Cancelled,
            AgentRunState::Paused,
        ];
        assert_eq!(states.len(), 11);
        for s in states {
            assert!(!s.label().is_empty());
        }
        assert!(AgentRunState::Completed.is_terminal());
        assert!(AgentRunState::Reviewing.is_active());
        assert!(AgentRunState::Paused.is_active());
        assert!(!AgentRunState::Idle.is_active());
    }

    #[test]
    fn cost_estimation_zero_for_local_and_positive_for_cloud() {
        assert_eq!(estimate_cost_usd("qwen2.5-coder", 10_000, 2_000), 0.0);
        assert_eq!(estimate_cost_usd("mock", 10_000, 2_000), 0.0);
        assert!(estimate_cost_usd("claude-sonnet-4-20250514", 10_000, 2_000) > 0.0);
        assert!(estimate_cost_usd("gpt-4o", 10_000, 2_000) > 0.0);
    }

    #[tokio::test]
    async fn trace_store_writes_and_reads_jsonl() {
        let dir = std::env::temp_dir().join(format!("orca-trace-{}", Uuid::new_v4()));
        let store = TraceStore::in_workspace(&dir);
        let exec_id = ExecutionId::new();
        store.append(&exec_id, &trace_state_record(&exec_id, AgentRunState::Thinking, "step 1")).await.unwrap();
        store.append(&exec_id, &trace_state_record(&exec_id, AgentRunState::Completed, "done")).await.unwrap();
        let records = store.read(&exec_id).await.unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].state, Some(AgentRunState::Thinking));
        assert_eq!(records[1].state, Some(AgentRunState::Completed));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verification_gate_catches_invalid_json_and_host_errors() {
        let dir = std::env::temp_dir().join(format!("orca-verify-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad_json = dir.join("package.json");
        std::fs::write(&bad_json, "{ broken json ").unwrap();
        let tracker = ChangeTracker::new();
        tracker.record("package.json", None, Some("{ broken json ".into()));

        let bridge = SnapshotHostBridge::new();
        bridge.set_diagnostics(vec![HostDiagnostic {
            severity: DiagnosticSeverity::Error,
            file: "package.json".into(),
            line: 1,
            column: 2,
            message: "Expected property name".into(),
            source: Some("json".into()),
        }]);

        let report = verify_workspace_changes(&dir, &tracker, Some(&bridge));
        assert!(!report.passed());
        assert_eq!(report.issues.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
