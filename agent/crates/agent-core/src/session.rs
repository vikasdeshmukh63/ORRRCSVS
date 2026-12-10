use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::changes::ChangeSummary;
use crate::context_usage::estimate_tokens;
use crate::error::{AgentError, AgentResult};
use crate::mode::AgentMode;
use crate::types::{Message, Role};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(Uuid);

impl SessionId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for SessionId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(Uuid::parse_str(s)?))
    }
}

/// Observable lifecycle status of a persisted task session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    #[default]
    Idle,
    Running,
    WaitingApproval,
    Completed,
    Failed,
    Cancelled,
}

impl SessionStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Running => "Running",
            Self::WaitingApproval => "Waiting for Approval",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::WaitingApproval)
    }
}

/// Kind of event recorded in a session's observable execution timeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineKind {
    #[default]
    TurnStarted,
    Thinking,
    ToolCall,
    FileEdit,
    Approval,
    Notice,
    Completed,
    Failed,
    Cancelled,
}

/// One observable step in an agent task's execution timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEntry {
    pub id: String,
    #[serde(default)]
    pub kind: TimelineKind,
    pub label: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub timestamp_ms: u128,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    #[serde(default)]
    pub title: String,
    pub mode: AgentMode,
    pub messages: Vec<Message>,
    pub model: String,
    #[serde(default)]
    pub status: SessionStatus,
    #[serde(default)]
    pub created_unix_ms: u128,
    #[serde(default)]
    pub updated_unix_ms: u128,
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub total_tokens: usize,
    #[serde(default)]
    pub timeline: Vec<TimelineEntry>,
    #[serde(default)]
    pub changed_files: Vec<ChangeSummary>,
}

impl Session {
    pub fn new(mode: AgentMode, model: impl Into<String>) -> Self {
        let now = now_unix_ms();
        Self {
            id: SessionId::new(),
            title: String::new(),
            mode,
            messages: Vec::new(),
            model: model.into(),
            status: SessionStatus::Idle,
            created_unix_ms: now,
            updated_unix_ms: now,
            background: false,
            total_tokens: 0,
            timeline: Vec::new(),
            changed_files: Vec::new(),
        }
    }

    pub fn push(&mut self, message: Message) {
        if self.title.is_empty() && message.role == Role::User {
            self.title = derive_title(&message.plain_text());
        }
        self.updated_unix_ms = now_unix_ms();
        self.messages.push(message);
        self.recompute_tokens();
    }

    pub fn display_title(&self) -> String {
        if !self.title.trim().is_empty() {
            return self.title.clone();
        }
        self.messages
            .iter()
            .find(|m| m.role == Role::User)
            .map(|m| derive_title(&m.plain_text()))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "Untitled Agent Task".into())
    }

    pub fn recompute_tokens(&mut self) {
        self.total_tokens = self
            .messages
            .iter()
            .filter(|m| m.role != Role::System)
            .map(|m| estimate_tokens(&m.plain_text()))
            .sum();
    }

    /// Summarize older non-system messages into a compact digest while keeping the latest `keep_recent` messages.
    /// Returns the number of messages compressed.
    pub fn compact(&mut self, keep_recent: usize) -> usize {
        let non_system: Vec<Message> = self.messages.iter().filter(|m| m.role != Role::System).cloned().collect();
        if non_system.len() <= keep_recent {
            return 0;
        }
        let cut = non_system.len().saturating_sub(keep_recent);
        let mut digest = String::from("[Summarized earlier conversation]\n");
        for msg in &non_system[..cut] {
            let role = match msg.role {
                Role::User => "User",
                Role::Assistant => "Agent",
                Role::Tool => "Tool",
                Role::System => continue,
            };
            let first_line = msg.plain_text().lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_owned();
            let snippet: String = first_line.chars().take(160).collect();
            if !snippet.is_empty() {
                digest.push_str(&format!("- {role}: {snippet}\n"));
            }
        }
        let mut rebuilt = Vec::new();
        if let Some(sys) = self.messages.iter().find(|m| m.role == Role::System).cloned() {
            rebuilt.push(sys);
        }
        rebuilt.push(Message::text(Role::User, digest));
        rebuilt.extend_from_slice(&non_system[cut..]);
        self.messages = rebuilt;
        self.updated_unix_ms = now_unix_ms();
        self.recompute_tokens();
        cut
    }

    pub fn summary(&self) -> SessionSummary {
        SessionSummary {
            id: self.id,
            title: self.display_title(),
            mode: self.mode,
            model: self.model.clone(),
            status: self.status,
            created_unix_ms: self.created_unix_ms,
            updated_unix_ms: self.updated_unix_ms,
            background: self.background,
            message_count: self.messages.iter().filter(|m| m.role != Role::System).count(),
            tool_call_count: self.timeline.iter().filter(|t| t.kind == TimelineKind::ToolCall).count(),
            changed_file_count: self.changed_files.len(),
            total_tokens: self.total_tokens,
        }
    }
}

/// Lightweight metadata row for Agent History & Command Center lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub title: String,
    pub mode: AgentMode,
    pub model: String,
    pub status: SessionStatus,
    pub created_unix_ms: u128,
    pub updated_unix_ms: u128,
    pub background: bool,
    pub message_count: usize,
    pub tool_call_count: usize,
    pub changed_file_count: usize,
    pub total_tokens: usize,
}

/// Reusable specialist template shown in the Agent Library view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPreset {
    pub id: String,
    pub name: String,
    pub role: String,
    pub mode: AgentMode,
    pub description: String,
    pub starter_prompt: String,
}

pub fn builtin_presets() -> Vec<AgentPreset> {
    vec![
        AgentPreset {
            id: "planner".into(),
            name: "Planner Architect".into(),
            role: "Architecture & Task Breakdown".into(),
            mode: AgentMode::Plan,
            description: "Explores affected modules, maps dependencies and risks, and produces an actionable step-by-step plan.".into(),
            starter_prompt: "Analyze the codebase and produce a step-by-step implementation plan for: ".into(),
        },
        AgentPreset {
            id: "researcher".into(),
            name: "Codebase Researcher".into(),
            role: "Deep Code Exploration".into(),
            mode: AgentMode::Ask,
            description: "Traces symbols, call paths, data flow, and module boundaries without modifying files.".into(),
            starter_prompt: "Trace the architecture, key symbols, and data flow for: ".into(),
        },
        AgentPreset {
            id: "debugger".into(),
            name: "Root-Cause Debugger".into(),
            role: "Diagnostics & Bug Fixing".into(),
            mode: AgentMode::Debug,
            description: "Inspects errors and logs, isolates the exact root cause, applies a minimal fix, and verifies it.".into(),
            starter_prompt: "Investigate the root cause, fix the issue, and verify the result for: ".into(),
        },
        AgentPreset {
            id: "tester".into(),
            name: "Test & Verification Engineer".into(),
            role: "Unit & Regression Suites".into(),
            mode: AgentMode::Agent,
            description: "Writes targeted unit/integration tests covering edge cases and runs the test suite.".into(),
            starter_prompt: "Write comprehensive tests and verify they pass for: ".into(),
        },
        AgentPreset {
            id: "reviewer".into(),
            name: "Code & Security Reviewer".into(),
            role: "Diff Audit & Hardening".into(),
            mode: AgentMode::Ask,
            description: "Audits recent git changes for correctness bugs, security vulnerabilities, and performance regressions.".into(),
            starter_prompt: "Review the current git diff and changed files for bugs, security risks, and performance issues.".into(),
        },
        AgentPreset {
            id: "frontend".into(),
            name: "Frontend & UI Engineer".into(),
            role: "Components, Layout & Styling".into(),
            mode: AgentMode::Agent,
            description: "Builds responsive UI views, state wiring, keyboard interactions, and clean theme-consistent styling.".into(),
            starter_prompt: "Implement or refine the UI component and interactions for: ".into(),
        },
        AgentPreset {
            id: "backend".into(),
            name: "Backend & Systems Engineer".into(),
            role: "APIs, Services & Concurrency".into(),
            mode: AgentMode::Agent,
            description: "Implements typed APIs, storage layers, async pipelines, and resilient error handling.".into(),
            starter_prompt: "Implement the backend service, types, and error handling for: ".into(),
        },
        AgentPreset {
            id: "port-maintainer".into(),
            name: "Port Maintainer".into(),
            role: "VSRustium / ORRRCSVS Port".into(),
            mode: AgentMode::Port,
            description: "Ledger- and ARCHITECTURE-aware port work: prefer agent/ overlay, cite upstream 1.148.0, close gaps with Studio checks.".into(),
            starter_prompt: "In Port mode, use the ledger, ARCHITECTURE.md, and graphify to implement: ".into(),
        },
    ]
}

/// Loads built-in presets plus any workspace custom presets in `<workspace>/.orca/agents/*.json`.
pub async fn load_presets(workspace_root: Option<&Path>) -> Vec<AgentPreset> {
    let mut presets = builtin_presets();
    let Some(root) = workspace_root else { return presets };
    let custom_dir = root.join(".orca").join("agents");
    let Ok(mut entries) = fs::read_dir(&custom_dir).await else { return presets };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(bytes) = fs::read(&path).await {
            if let Ok(preset) = serde_json::from_slice::<AgentPreset>(&bytes) {
                if !presets.iter().any(|existing| existing.id == preset.id) {
                    presets.push(preset);
                }
            }
        }
    }
    presets
}

pub fn now_unix_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

fn derive_title(raw: &str) -> String {
    let before_attach = raw.split("\n\n# Attached context\n").next().unwrap_or(raw);
    let single_line = before_attach
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let cleaned: String = single_line.chars().take(68).collect();
    if single_line.chars().count() > 68 {
        format!("{cleaned}…")
    } else {
        cleaned
    }
}

/// In-memory thread store with optional JSON persistence under `root` (A9).
#[derive(Clone)]
pub struct ThreadStore {
    inner: Arc<Mutex<HashMap<SessionId, Session>>>,
    root: Option<PathBuf>,
}

impl Default for ThreadStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadStore {
    pub fn new() -> Self {
        Self { inner: Arc::new(Mutex::new(HashMap::new())), root: None }
    }

    /// Persist under `<root>/<session-id>.json`.
    pub fn with_disk(root: impl Into<PathBuf>) -> Self {
        Self { inner: Arc::new(Mutex::new(HashMap::new())), root: Some(root.into()) }
    }

    /// Standard workspace session store under `<workspace>/.orca/sessions`.
    pub fn in_workspace(workspace_root: impl Into<PathBuf>) -> Self {
        Self::with_disk(workspace_root.into().join(".orca").join("sessions"))
    }

    pub fn disk_root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub async fn insert(&self, mut session: Session) -> AgentResult<SessionId> {
        let id = session.id;
        session.recompute_tokens();
        if session.updated_unix_ms == 0 {
            session.updated_unix_ms = now_unix_ms();
        }
        if let Some(root) = &self.root {
            Self::write_file(root, &session).await?;
        }
        self.inner.lock().await.insert(id, session);
        Ok(id)
    }

    pub async fn get(&self, id: &SessionId) -> Option<Session> {
        if let Some(session) = self.inner.lock().await.get(id).cloned() {
            return Some(session);
        }
        let Some(root) = &self.root else {
            return None;
        };
        match Self::read_file(root, id).await {
            Ok(session) => {
                self.inner.lock().await.insert(*id, session.clone());
                Some(session)
            }
            Err(_) => None,
        }
    }

    pub async fn update<F>(&self, id: &SessionId, update: F) -> AgentResult<Option<Session>>
    where
        F: FnOnce(&mut Session),
    {
        if !self.inner.lock().await.contains_key(id) {
            let _ = self.get(id).await;
        }
        let mut guard = self.inner.lock().await;
        let Some(session) = guard.get_mut(id) else {
            return Ok(None);
        };
        update(session);
        session.updated_unix_ms = now_unix_ms();
        session.recompute_tokens();
        let cloned = session.clone();
        drop(guard);
        if let Some(root) = &self.root {
            Self::write_file(root, &cloned).await?;
        }
        Ok(Some(cloned))
    }

    pub async fn delete(&self, id: &SessionId) -> AgentResult<bool> {
        let mut removed = self.inner.lock().await.remove(id).is_some();
        if let Some(root) = &self.root {
            let path = root.join(format!("{id}.json"));
            match fs::remove_file(path).await {
                Ok(()) => removed = true,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(removed)
    }

    pub async fn list_ids(&self) -> AgentResult<Vec<SessionId>> {
        let mut ids: Vec<_> = self.inner.lock().await.keys().copied().collect();
        if let Some(root) = &self.root {
            if root.is_dir() {
                let mut entries = fs::read_dir(root).await?;
                while let Some(entry) = entries.next_entry().await? {
                    let path = entry.path();
                    if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                        continue;
                    }
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        if let Ok(id) = SessionId::from_str(stem) {
                            if !ids.contains(&id) {
                                ids.push(id);
                            }
                        }
                    }
                }
            }
        }
        ids.sort_by_key(|id| id.0);
        Ok(ids)
    }

    /// Returns summaries of all persisted and in-memory sessions sorted newest-first.
    pub async fn list_summaries(&self) -> AgentResult<Vec<SessionSummary>> {
        let ids = self.list_ids().await?;
        let mut summaries = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(session) = self.get(&id).await {
                summaries.push(session.summary());
            }
        }
        summaries.sort_by(|a, b| b.updated_unix_ms.cmp(&a.updated_unix_ms));
        Ok(summaries)
    }

    async fn write_file(root: &Path, session: &Session) -> AgentResult<()> {
        fs::create_dir_all(root).await?;
        let path = root.join(format!("{}.json", session.id));
        let body = serde_json::to_vec_pretty(session).map_err(|error| AgentError::Other(error.into()))?;
        fs::write(path, body).await?;
        Ok(())
    }

    async fn read_file(root: &Path, id: &SessionId) -> AgentResult<Session> {
        let path = root.join(format!("{id}.json"));
        let bytes = fs::read(path).await?;
        let session = serde_json::from_slice(&bytes).map_err(|error| AgentError::Other(error.into()))?;
        Ok(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn summaries_and_compact_round_trip() {
        let dir = std::env::temp_dir().join(format!("orca-sess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ThreadStore::in_workspace(&dir);

        let mut s = Session::new(AgentMode::Agent, "mock");
        s.push(Message::text(Role::User, "Refactor authentication service"));
        s.push(Message::text(Role::Assistant, "Read auth.rs"));
        s.push(Message::text(Role::User, "Add unit tests"));
        s.push(Message::text(Role::Assistant, "Added 4 tests"));
        s.status = SessionStatus::Completed;
        let id = store.insert(s).await.unwrap();

        let summaries = store.list_summaries().await.unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].title, "Refactor authentication service");
        assert_eq!(summaries[0].message_count, 4);

        let updated = store.update(&id, |sess| {
            let compressed = sess.compact(2);
            assert_eq!(compressed, 2);
        }).await.unwrap().unwrap();
        assert_eq!(updated.messages.len(), 3);
        assert!(updated.messages[0].plain_text().contains("[Summarized earlier conversation]"));

        assert!(store.delete(&id).await.unwrap());
        assert!(store.list_summaries().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_library_covers_specialist_roles() {
        let presets = builtin_presets();
        assert!(presets.len() >= 7);
        assert!(presets.iter().any(|p| p.mode == AgentMode::Debug));
        assert!(presets.iter().any(|p| p.mode == AgentMode::Plan));
    }
}
