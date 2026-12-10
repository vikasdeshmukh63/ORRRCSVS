//! Agent loop: model → tool_calls → execute → results → repeat.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::{broadcast, watch};

use crate::apply::{ApplyModel, ProviderApply};
use crate::approval::{ApprovalRequest, Approver, Decision, approval_summary, needs_approval};
use crate::changes::{ChangeKind, ChangeTracker};
use crate::checkpoint::{CheckpointId, CheckpointStore};
use crate::context::mode_guide;
use crate::context_usage::{ContextUsage, estimate_tokens, measure};
use crate::error::{AgentError, AgentResult};
use crate::hooks::{HookEvent, HookPermission, HookRunner, shell_command_from_args};
use crate::host::IdeHostBridge;
use crate::mode::AgentMode;
use crate::permissions::{PermissionPolicy, Verdict, evaluate};
use crate::policy::PathPolicy;
use crate::provider::{ChatRequest, Provider, ProviderStream};
use crate::runtime::{
    AgentRunState, ExecutionId, TraceRecord, TraceStore, UsageMetrics, estimate_cost_usd, trace_state_record,
    verify_workspace_changes,
};
use crate::session::now_unix_ms;
use crate::text_edit::{TextAction, clean_path, is_placeholder_path, parse_text_actions, protocol_prompt};
use crate::tool_calls::{announces_action, attempted_tool_call, recover_tool_calls};
use crate::tools::{TodoItem, ToolContext, ToolOutcome, ToolRegistry};
use crate::types::{ContentPart, Message, Role, ToolCall, ToolResultMessage};
use crate::untrusted::{fence, is_untrusted_source};

/// Characters of one tool's output sent back to a model that runs tools through text blocks.
const TOOL_RESULT_CHARS: usize = 12_000;

/// Times one run asks the model again for a tool call it wrote but that could not be read.
const MAX_CALL_RETRIES: usize = 2;

/// Characters of a file shown back to a model whose edit did not match it.
const FILE_ECHO_CHARS: usize = 8_000;

/// Tools that edit one file named by a path argument: their failures show the model the file's text.
const FILE_EDIT_TOOLS: &[&str] = &["edit_file", "search_replace", "reapply"];
/// Tools whose success means a file on disk changed.
const FILE_WRITE_TOOLS: &[&str] = &["edit_file", "search_replace", "reapply", "write_file", "apply_patch", "move_file", "delete_file"];

/// Tools whose path argument names a file (not a folder): a wrong or `@` path is mapped to the file meant.
const FILE_PATH_TOOLS: &[&str] = &["read_file", "edit_file", "search_replace", "reapply", "delete_file", "write_file", "apply_patch"];

/// Argument names that hold a file path, Cursor's and the older ones.
const PATH_KEYS: &[&str] = &["target_file", "file_path", "path", "file"];

#[derive(Clone)]
pub struct LoopConfig {
    pub workspace_root: PathBuf,
    pub mode: AgentMode,
    /// Live mode for the run (updated when the user accepts a mid-turn `suggest_mode`).
    pub live_mode: std::sync::Arc<std::sync::Mutex<AgentMode>>,
    pub model: String,
    pub max_steps: usize,
    /// When true, `run_terminal_cmd` and the web tools are allowed for this run without asking.
    pub terminal_approved: bool,
    pub path_policy: PathPolicy,
    pub auto_checkpoint: bool,
    /// Receives every file the agent writes. Keep a clone to list, diff, keep or undo the changes.
    pub changes: ChangeTracker,
    /// Asked before a tool that needs consent runs (unless `terminal_approved`). Without one such tools refuse.
    pub approver: Option<Arc<dyn Approver>>,
    /// The model's context window in tokens, for `AgentEvent::ContextUsage`.
    pub context_window: usize,
    /// Unique identifier for this execution run.
    pub execution_id: ExecutionId,
    /// Optional cooperative pause signal (`true` = paused).
    pub pause: Option<watch::Receiver<bool>>,
    /// Optional live IDE bridge for diagnostics & terminal snapshots.
    pub host_bridge: Option<Arc<dyn IdeHostBridge>>,
    /// Run post-edit verification checks (diagnostics, conflict markers, JSON syntax) before finishing.
    pub verify_edits: bool,
    /// Write JSONL execution traces to `<workspace>/.orca/traces/<execution_id>.jsonl`.
    pub record_traces: bool,
    /// Standing permission choices (the domains `web_fetch` may read without a prompt).
    pub permissions: PermissionPolicy,
    /// Cursor-compatible command hooks (`.cursor/hooks.json` / `.orca/hooks.json`).
    pub hooks: HookRunner,
}

impl std::fmt::Debug for LoopConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopConfig")
            .field("execution_id", &self.execution_id)
            .field("workspace_root", &self.workspace_root)
            .field("mode", &self.mode)
            .field("model", &self.model)
            .field("max_steps", &self.max_steps)
            .field("terminal_approved", &self.terminal_approved)
            .field("has_approver", &self.approver.is_some())
            .finish_non_exhaustive()
    }
}

impl LoopConfig {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        let mode = AgentMode::Agent;
        Self {
            workspace_root: workspace_root.into(),
            mode,
            live_mode: std::sync::Arc::new(std::sync::Mutex::new(mode)),
            model: "mock".into(),
            max_steps: crate::settings::default_max_steps(),
            terminal_approved: false,
            path_policy: PathPolicy::default(),
            auto_checkpoint: true,
            changes: ChangeTracker::new(),
            approver: None,
            context_window: 128_000,
            execution_id: ExecutionId::new(),
            pause: None,
            host_bridge: None,
            verify_edits: true,
            record_traces: false,
            permissions: PermissionPolicy::default(),
            hooks: HookRunner::default(),
        }
    }

    pub fn set_mode(&mut self, mode: AgentMode) {
        self.mode = mode;
        if let Ok(mut guard) = self.live_mode.lock() {
            *guard = mode;
        }
    }

    pub fn current_mode(&self) -> AgentMode {
        self.live_mode
            .lock()
            .map(|guard| *guard)
            .unwrap_or(self.mode)
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Token { text: String },
    Assistant { message: Message },
    ToolStarted {
        name: String,
        id: String,
        #[serde(default)]
        arguments: serde_json::Value,
    },
    ToolFinished {
        name: String,
        id: String,
        content: String,
        is_error: bool,
        #[serde(default)]
        duration_ms: u64,
    },
    /// A tool call created, modified or deleted a file. `diff` is that call's unified diff; the file's net
    /// change since the run began is in the run's `ChangeTracker`.
    FileChanged { path: String, kind: ChangeKind, added: usize, removed: usize, diff: String },
    /// The loop is waiting for the user to allow a tool call.
    ApprovalRequested { id: String, name: String, summary: String },
    /// Live session mode changed after the user accepted `suggest_mode`.
    ModeChanged { mode: AgentMode },
    /// What the next request fills of the context window, sent before each request.
    ContextUsage { usage: ContextUsage },
    /// The run's task list changed (`todo_write`).
    Todos { items: Vec<TodoItem> },
    /// Runtime state machine transition (`Thinking`, `Planning`, `WaitingForApproval`, `RunningTools`, `Reviewing`, `Paused`, etc.).
    StateChanged {
        execution_id: ExecutionId,
        state: AgentRunState,
        #[serde(default)]
        detail: Option<String>,
    },
    /// Updated usage, latency, and cost telemetry for this execution.
    Metrics { metrics: UsageMetrics },
    /// Something the user should know about the run (for example, the model can not call tools).
    Notice { text: String },
    Done { outcome: LoopOutcome },
    Error { message: String },
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LoopOutcome {
    pub messages: Vec<Message>,
    pub steps: usize,
    pub cancelled: bool,
}

pub struct AgentLoop {
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    config: LoopConfig,
}

/// What one run keeps between its steps.
struct RunState {
    /// Tools the user allowed for the rest of the run.
    approved_for_run: HashSet<String>,
    /// Files the user named with `@`: where a call goes when the model writes a wrong or placeholder path.
    mentions: Vec<String>,
    /// Times the model was asked to resend a call that could not be read.
    call_retries: usize,
    /// Tool calls the model made through the API this run.
    tool_calls_made: usize,
    /// What the user asked this turn (their last message, without attached files).
    request: String,
    /// Whether a file-writing tool succeeded this run: what separates "did it" from "said it did it".
    wrote: bool,
    /// Whether Orca has already applied the model's described edit itself this run.
    rewrite_tried: bool,
    /// Whether the post-edit verification gate has already run once this turn.
    verification_ran: bool,
    /// Cumulative usage metrics for telemetry and cost estimation.
    metrics: UsageMetrics,
    /// Start instant for duration tracking.
    started_at: std::time::Instant,
    /// Optional structured trace sink.
    traces: Option<TraceStore>,
    /// Consolidated Git-aware wave checkpoint ID created before the first file write in this turn.
    wave_checkpoint: Option<CheckpointId>,
    /// Short summary label used for the wave checkpoint.
    wave_label: String,
}

/// What the user asked this turn: their last message without the attached files, joined with the one before it when
/// this one is a short "yes, do it". The loop's own nudges are not the user's words.
fn turn_request(messages: &[Message]) -> String {
    const SYNTHETIC: &[&str] = &["You said what you would do", "Your reply tried to call", "Orca applied", "Orca tried"];
    let users: Vec<String> = messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(|message| message.plain_text())
        .map(|text| text.split("# Attached context").next().unwrap_or("").trim().to_owned())
        .filter(|text| !text.is_empty() && !SYNTHETIC.iter().any(|prefix| text.starts_with(prefix)))
        .collect();
    let last = users.last().cloned().unwrap_or_default();
    match users.len().checked_sub(2).and_then(|at| users.get(at)) {
        Some(before) if last.chars().count() < 60 => format!("{before}\n{last}"),
        _ => last,
    }
}

/// Whether `request` asks for a change to a file (and is not a question about one).
fn is_edit_request(request: &str) -> bool {
    const STEMS: &[&str] = &["chang", "updat", "edit", "modif", "fix", "renam", "replac", "add", "remov", "delet", "insert", "rewrit", "refactor", "appl", "implement", "creat", "writ", "yes", "make", "set"];
    let text = request.to_lowercase();
    let last_line = text.trim().lines().last().unwrap_or("");
    if last_line.ends_with('?') {
        return false;
    }
    text.split(|ch: char| !ch.is_alphanumeric()).any(|word| STEMS.iter().any(|stem| word.starts_with(stem)))
}

/// Whether `reply` says a file was changed ("this change has been applied").
fn claims_edit(reply: &str) -> bool {
    let text = reply.to_lowercase().replace('\u{2019}', "'");
    ["has been applied", "have been applied", "has been updated", "has been changed", "have been made", "i've updated", "i have updated", "i updated", "i've changed", "i have changed", "i've applied", "i have applied", "i've made the change", "successfully updated", "successfully changed"].iter().any(|phrase| text.contains(phrase))
}

/// Automatically summarizes older middle messages when `used > 85%` of `context_window` so multi-step loops never overflow.
fn compact_messages_for_budget(messages: &mut Vec<Message>, tools: &[serde_json::Value], context_window: usize) -> bool {
    if context_window == 0 || messages.len() <= 8 {
        return false;
    }
    let usage = measure(messages, tools, context_window);
    if (usage.used() as f64) <= (context_window as f64 * 0.85) {
        return false;
    }
    let has_system = messages.first().is_some_and(|m| m.role == Role::System);
    let start = usize::from(has_system);
    // Keep at least the last 6 messages intact (recent assistant tool_calls + tool results + user turn).
    let keep_tail = 6usize;
    if messages.len() <= start + keep_tail + 1 {
        return false;
    }
    let mut cut = messages.len() - keep_tail;
    // Never slice right before a `Role::Tool` message whose `Role::Assistant` tool_calls would be separated.
    while cut > start && messages.get(cut).is_some_and(|m| m.role == Role::Tool) {
        cut -= 1;
    }
    if cut <= start + 1 {
        return false;
    }
    let mut summary = String::from("[Auto-compacted earlier context to stay within model context window]\n");
    for msg in &messages[start..cut] {
        let tag = match msg.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::Tool => "Tool",
            Role::System => continue,
        };
        let snippet: String = msg
            .plain_text()
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(160)
            .collect();
        if !snippet.is_empty() {
            summary.push_str(&format!("- {tag}: {snippet}\n"));
        }
    }
    let mut compacted = Vec::with_capacity(start + 1 + (messages.len() - cut));
    if has_system {
        compacted.push(messages[0].clone());
    }
    compacted.push(Message::text(Role::User, summary));
    compacted.extend_from_slice(&messages[cut..]);
    *messages = compacted;
    true
}

/// Wait while `pause` holds `true`, returning `true` if `cancel` fired while paused.
async fn wait_if_paused(
    pause: &Option<watch::Receiver<bool>>,
    cancel: &watch::Receiver<bool>,
    exec_id: ExecutionId,
    resume_state: AgentRunState,
    events: &broadcast::Sender<AgentEvent>,
    traces: &Option<TraceStore>,
) -> bool {
    let Some(mut pause_rx) = pause.clone() else {
        return *cancel.borrow();
    };
    if !*pause_rx.borrow() {
        return *cancel.borrow();
    }
    let _ = events.send(AgentEvent::StateChanged {
        execution_id: exec_id,
        state: AgentRunState::Paused,
        detail: Some("Paused by user".into()),
    });
    if let Some(store) = traces {
        store.append_sync(&exec_id, &trace_state_record(&exec_id, AgentRunState::Paused, "Paused by user"));
    }
    loop {
        if *cancel.borrow() {
            return true;
        }
        if !*pause_rx.borrow() {
            let _ = events.send(AgentEvent::StateChanged {
                execution_id: exec_id,
                state: resume_state,
                detail: None,
            });
            return false;
        }
        tokio::select! {
            res = pause_rx.changed() => {
                if res.is_err() {
                    return *cancel.borrow();
                }
            }
            () = cancelled(cancel.clone()) => return true,
        }
    }
}

/// Resolves when cancel is signaled, or when the cancel sender is dropped (Stop took the handle).
async fn cancelled(mut cancel: watch::Receiver<bool>) {
    loop {
        if *cancel.borrow() {
            return;
        }
        // Sender gone without an explicit `true` still means the UI abandoned this turn.
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

/// True when cancel is already set (cheap poll before starting work).
fn is_cancelled(cancel: &watch::Receiver<bool>) -> bool {
    *cancel.borrow()
}

fn add_system_note(messages: &mut Vec<Message>, note: &str) {
    match messages.iter_mut().find(|message| message.role == Role::System) {
        Some(system) => {
            let mut text = system.plain_text();
            text.push_str("\n\n");
            text.push_str(note);
            *system = Message::text(Role::System, text);
        }
        None => messages.insert(0, Message::text(Role::System, note)),
    }
}

impl AgentLoop {
    pub fn new(provider: Arc<dyn Provider>, tools: ToolRegistry, config: LoopConfig) -> Self {
        Self { provider, tools, config }
    }

    fn tool_context(&self, events: &broadcast::Sender<AgentEvent>) -> ToolContext {
        let mut cx = ToolContext::new(self.config.workspace_root.clone(), self.config.current_mode());
        cx.terminal_approved = self.config.terminal_approved;
        cx.path_policy = self.config.path_policy.clone();
        cx.auto_checkpoint = self.config.auto_checkpoint;
        cx.changes = self.config.changes.clone();
        cx.events = Some(events.clone());
        cx.apply_model = Some(Arc::new(ProviderApply::new(self.provider.clone(), self.config.model.clone())));
        cx.host_bridge = self.config.host_bridge.clone();
        cx
    }

    fn emit_state(
        &self,
        state: AgentRunState,
        detail: Option<String>,
        events: &broadcast::Sender<AgentEvent>,
        traces: &Option<TraceStore>,
    ) {
        let _ = events.send(AgentEvent::StateChanged {
            execution_id: self.config.execution_id,
            state,
            detail: detail.clone(),
        });
        if let Some(store) = traces {
            store.append_sync(
                &self.config.execution_id,
                &trace_state_record(&self.config.execution_id, state, detail.unwrap_or_default()),
            );
        }
    }

    /// Run until the model stops calling tools, the step budget is hit, or cancel is signaled.
    pub async fn run(&self, mut messages: Vec<Message>, cancel: watch::Receiver<bool>, events: broadcast::Sender<AgentEvent>) -> AgentResult<LoopOutcome> {
        let mut mode = self.config.current_mode();
        let mut steps = 0;
        // A model that rejects tool schemas (e.g. Ollama `llama3`) is switched to the text protocol below.
        let mut tools_enabled = self.provider.supports_tools(&self.config.model);
        let mut text_mode = false;
        if !tools_enabled {
            text_mode = self.enter_text_mode(mode, &mut messages, &events);
        }
        let traces = self
            .config
            .record_traces
            .then(|| TraceStore::in_workspace(&self.config.workspace_root));
        let wave_label = messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| {
                let first: String = m.plain_text().lines().next().unwrap_or("Agent turn").trim().chars().take(56).collect();
                if first.is_empty() { "Before agent wave".to_owned() } else { format!("Wave: {first}") }
            })
            .unwrap_or_else(|| "Before agent wave".to_owned());
        let mut state = RunState {
            approved_for_run: HashSet::new(),
            mentions: self.mentioned_files(&messages),
            call_retries: 0,
            tool_calls_made: 0,
            request: turn_request(&messages),
            wrote: false,
            rewrite_tried: false,
            verification_ran: false,
            metrics: UsageMetrics::default(),
            started_at: std::time::Instant::now(),
            traces,
            wave_checkpoint: None,
            wave_label,
        };
        {
            let prompt = state.request.clone();
            let session = self
                .config
                .hooks
                .fire(
                    HookEvent::SessionStart,
                    None,
                    serde_json::json!({
                        "hook_event_name": HookEvent::SessionStart.as_str(),
                        "session_id": self.config.execution_id.to_string(),
                        "workspace_roots": [self.config.workspace_root.display().to_string()],
                    }),
                )
                .await;
            if let Some(ctx) = session.additional_context {
                messages.push(Message::text(Role::User, format!("<hook_context>\n{ctx}\n</hook_context>")));
            }
            let submit = self
                .config
                .hooks
                .fire(
                    HookEvent::BeforeSubmitPrompt,
                    Some("UserPromptSubmit"),
                    serde_json::json!({
                        "hook_event_name": HookEvent::BeforeSubmitPrompt.as_str(),
                        "prompt": prompt,
                        "session_id": self.config.execution_id.to_string(),
                    }),
                )
                .await;
            if submit.permission == HookPermission::Deny {
                let reason = submit.user_message.unwrap_or_else(|| "blocked by beforeSubmitPrompt hook".into());
                self.emit_state(AgentRunState::Failed, Some(reason.clone()), &events, &state.traces);
                return Err(AgentError::Other(anyhow::anyhow!(reason)));
            }
            if let Some(ctx) = submit.additional_context {
                messages.push(Message::text(Role::User, format!("<hook_context>\n{ctx}\n</hook_context>")));
            }
            if let Some(msg) = submit.agent_message {
                let _ = events.send(AgentEvent::Notice { text: msg });
            }
        }
        // One context for the whole run, so the task list and `reapply`'s memory last from step to step.
        let cx = self.tool_context(&events);

        loop {
            mode = self.config.current_mode();
            let think_state = if mode == AgentMode::Plan {
                AgentRunState::Planning
            } else {
                AgentRunState::Thinking
            };
            if wait_if_paused(&self.config.pause, &cancel, self.config.execution_id, think_state, &events, &state.traces).await {
                return Ok(self.finish(messages, steps, true, &mut state, &events));
            }
            if steps >= self.config.max_steps {
                // Soft-stop: keep transcript + file changes; do not fail the turn.
                let _ = events.send(AgentEvent::Notice {
                    text: format!(
                        "Reached the step budget ({}) for this turn. Progress is kept — send another message (for example \"continue\") to keep going.",
                        self.config.max_steps
                    ),
                });
                return Ok(self.finish(messages, steps, false, &mut state, &events));
            }
            steps += 1;
            self.emit_state(think_state, Some(format!("Step {steps}")), &events, &state.traces);

            let tools = if tools_enabled { self.tools.definitions_for(mode) } else { Vec::new() };
            if compact_messages_for_budget(&mut messages, &tools, self.config.context_window) {
                let _ = events.send(AgentEvent::Notice {
                    text: "Compacted older conversation turns automatically to stay within context window.".into(),
                });
            }
            let usage = measure(&messages, &tools, self.config.context_window);
            state.metrics.prompt_tokens += usage.used();
            let _ = events.send(AgentEvent::ContextUsage { usage });
            let request = ChatRequest { messages: messages.clone(), tools, model: self.config.model.clone() };
            if is_cancelled(&cancel) {
                return Ok(self.finish(messages, steps, true, &mut state, &events));
            }
            // Race cancel against the HTTP round-trip so Stop is not stuck until the first token.
            let mut stream = match tokio::select! {
                result = self.provider.complete(request) => result,
                () = cancelled(cancel.clone()) => {
                    return Ok(self.finish(messages, steps, true, &mut state, &events));
                }
            } {
                Ok(stream) => stream,
                Err(err) => {
                    self.emit_state(AgentRunState::Failed, Some(err.to_string()), &events, &state.traces);
                    return Err(err);
                }
            };
            let mut finished: Option<Message> = None;
            let mut tools_rejected = false;
            let mut streamed_executing = false;
            loop {
                let item = tokio::select! {
                    next = stream.next() => next,
                    () = cancelled(cancel.clone()) => {
                        return Ok(self.finish(messages, steps, true, &mut state, &events));
                    }
                };
                let Some(item) = item else {
                    break;
                };
                match item {
                    Ok(ProviderStream::Delta(token)) => {
                        if !streamed_executing && !token.is_empty() && mode != AgentMode::Plan {
                            streamed_executing = true;
                            self.emit_state(AgentRunState::Executing, None, &events, &state.traces);
                        }
                        let _ = events.send(AgentEvent::Token { text: token });
                    }
                    Ok(ProviderStream::Finished(message)) => finished = Some(message),
                    Ok(ProviderStream::ToolsUnsupported) => {
                        tools_rejected = true;
                        break;
                    }
                    Err(err) => {
                        self.emit_state(AgentRunState::Failed, Some(err.to_string()), &events, &state.traces);
                        return Err(err);
                    }
                }
            }
            if tools_rejected {
                // The model refused tool schemas before generating anything: ask again without them.
                tools_enabled = false;
                text_mode = self.enter_text_mode(mode, &mut messages, &events);
                steps -= 1;
                continue;
            }

            let mut assistant = finished.ok_or_else(|| AgentError::Provider("provider ended without a finished message".into()))?;
            state.metrics.completion_tokens += estimate_tokens(&assistant.plain_text());
            state.metrics.total_tokens = state.metrics.prompt_tokens + state.metrics.completion_tokens;
            state.metrics.duration_ms = state.started_at.elapsed().as_millis() as u64;
            state.metrics.estimated_cost_usd = estimate_cost_usd(
                &self.config.model,
                state.metrics.prompt_tokens,
                state.metrics.completion_tokens,
            );
            let _ = events.send(AgentEvent::Metrics {
                metrics: state.metrics.clone(),
            });

            if !text_mode && assistant.tool_calls.as_ref().is_none_or(Vec::is_empty) {
                // A model that was offered tools but wrote the call as JSON text: make it the call it meant.
                if let Some((calls, rest)) = recover_tool_calls(&assistant.plain_text(), |name| self.tools.get(name).is_some()) {
                    let calls = calls.into_iter().enumerate().map(|(index, call)| ToolCall { id: format!("call_{steps}_{index}"), name: call.name, arguments: call.arguments }).collect();
                    assistant.tool_calls = Some(calls);
                    assistant.content = vec![ContentPart::Text { text: rest }];
                }
            }
            let _ = events.send(AgentEvent::Assistant { message: assistant.clone() });
            let tool_calls = assistant.tool_calls.clone().unwrap_or_default();
            let reply_text = assistant.plain_text();
            messages.push(assistant);

            if tool_calls.is_empty() {
                // A model offered tools that has not called one pastes its edit instead: apply the blocks named for a
                // file as a text-protocol model's. Once it has used tools, blocks in its text are explanations.
                let feedback = if text_mode || state.tool_calls_made == 0 {
                    self.apply_text_actions(&reply_text, steps, &cx, &cancel, &mut state, &events).await
                } else {
                    None
                };
                if let Some(feedback) = feedback {
                    // Tools ran or some blocks failed: give the model the results and let it go on.
                    if *cancel.borrow() {
                        return Ok(self.finish(messages, steps, true, &mut state, &events));
                    }
                    messages.push(Message::text(Role::User, feedback));
                    continue;
                }
                if !text_mode && state.call_retries < MAX_CALL_RETRIES {
                    if let Some(name) = attempted_tool_call(&reply_text, |name| self.tools.get(name).is_some()) {
                        state.call_retries += 1;
                        state.metrics.retries += 1;
                        let _ = events.send(AgentEvent::Notice { text: format!("The model's call to {name} could not be read; asking it to send the call again.") });
                        messages.push(Message::text(Role::User, format!("Your reply tried to call {name}, but the call could not be read, so nothing ran. Make the call again with the tool-calling API, or as one JSON object {{\"name\": ..., \"arguments\": {{...}}}} that uses double-quoted strings with newlines written as \\n.")));
                        continue;
                    }
                }
                if !text_mode && mode.is_write_capable() && !state.wrote && state.call_retries < MAX_CALL_RETRIES && announces_action(&reply_text) {
                    // Said what it would do and stopped: local models often do. Cursor's models act in the same turn.
                    state.call_retries += 1;
                    state.metrics.retries += 1;
                    let _ = events.send(AgentEvent::Notice { text: "The model described the change without making it; asking it to make it now.".into() });
                    let target = state.mentions.first().map_or("the file", String::as_str);
                    messages.push(Message::text(
                        Role::User,
                        format!("You said what you would do but no file has changed yet. Do it now by calling a tool, not by describing it. For example: search_replace with {{\"path\": \"{target}\", \"old_string\": \"<exact text now in the file>\", \"new_string\": \"<replacement>\"}}. Use read_file first if you need the exact text."),
                    ));
                    continue;
                }
                // The model showed or claimed an edit but wrote nothing (a before/after block in chat, "this has been
                // applied"): apply it to the one file the user named, through the normal tracked write.
                if mode.is_write_capable()
                    && !state.wrote
                    && !state.rewrite_tried
                    && state.mentions.len() == 1
                    && is_edit_request(&state.request)
                    && (reply_text.contains("```") || claims_edit(&reply_text) || announces_action(&reply_text))
                {
                    if let Some(feedback) = self.rewrite_mentioned_file(&reply_text, steps, &cx, &cancel, &mut state, &events).await {
                        if *cancel.borrow() {
                            return Ok(self.finish(messages, steps, true, &mut state, &events));
                        }
                        messages.push(Message::text(Role::User, feedback));
                        continue;
                    }
                }
                if mode.is_write_capable() && !state.wrote && claims_edit(&reply_text) {
                    let _ = events.send(AgentEvent::Notice { text: "The model said it changed a file, but no file was written.".into() });
                }
                // Post-edit verification gate: check modified files for diagnostics, conflict markers, and syntax errors once.
                if self.config.verify_edits
                    && !state.verification_ran
                    && mode.is_write_capable()
                    && !self.config.changes.is_empty()
                {
                    state.verification_ran = true;
                    self.emit_state(
                        AgentRunState::Reviewing,
                        Some("Verifying modified files…".into()),
                        &events,
                        &state.traces,
                    );
                    let report = verify_workspace_changes(
                        &self.config.workspace_root,
                        &self.config.changes,
                        cx.host_bridge.as_deref(),
                    );
                    if !report.passed() && steps < self.config.max_steps {
                        if let Some(prompt) = report.feedback_prompt() {
                            state.metrics.retries += 1;
                            let _ = events.send(AgentEvent::Notice {
                                text: format!(
                                    "Post-edit verification caught {} issue(s); asking agent to fix them.",
                                    report.issues.len()
                                ),
                            });
                            messages.push(Message::text(Role::User, prompt));
                            continue;
                        }
                    }
                }
                return Ok(self.finish(messages, steps, false, &mut state, &events));
            }

            state.tool_calls_made += tool_calls.len();
            state.metrics.tool_calls += tool_calls.len();
            self.emit_state(
                AgentRunState::RunningTools,
                Some(format!("Running {} tool(s)", tool_calls.len())),
                &events,
                &state.traces,
            );
            for call in tool_calls {
                if wait_if_paused(
                    &self.config.pause,
                    &cancel,
                    self.config.execution_id,
                    AgentRunState::RunningTools,
                    &events,
                    &state.traces,
                )
                .await
                {
                    return Ok(self.finish(messages, steps, true, &mut state, &events));
                }
                let (content, is_error) = self.dispatch(&call, &cx, &cancel, &mut state, &events).await;
                messages.push(ToolResultMessage { tool_call_id: call.id, name: call.name, content, is_error }.into());
            }
        }
    }

    /// Switch the run to the text protocol (code-block edits and `tool` blocks). Always true.
    fn enter_text_mode(&self, mode: AgentMode, messages: &mut Vec<Message>, events: &broadcast::Sender<AgentEvent>) -> bool {
        // The usual guide says "call edit_file"; a model that can't would copy that, so the protocol replaces it.
        if let Some(system) = messages.iter_mut().find(|message| message.role == Role::System) {
            let text = system.plain_text();
            if text.contains(mode_guide(mode)) {
                *system = Message::text(Role::System, text.replace(mode_guide(mode), ""));
            }
        }
        add_system_note(messages, &protocol_prompt(mode, &self.tools.definitions_for(mode)));
        let text = if mode.is_write_capable() {
            format!(
                "`{}` can't call tools itself, so Orca applies the code blocks and runs the tool blocks it writes. A model with tool support (for example qwen2.5-coder or llama3.1) is more reliable.",
                self.config.model
            )
        } else {
            format!("`{}` can't call tools itself, so Orca runs the read-only tool blocks it writes.", self.config.model)
        };
        let _ = events.send(AgentEvent::Notice { text });
        true
    }

    /// Existing files the last user message names with `@path`.
    fn mentioned_files(&self, messages: &[Message]) -> Vec<String> {
        let Some(last) = messages.iter().rev().find(|message| message.role == Role::User) else { return Vec::new() };
        let pattern = regex::Regex::new(r"(?:^|\s)@([\w][\w./\\-]*\.\w+)").expect("static regex");
        let mut found: Vec<String> = Vec::new();
        for capture in pattern.captures_iter(&last.plain_text()) {
            let path = capture[1].replace('\\', "/");
            if self.config.workspace_root.join(&path).is_file() && !found.contains(&path) {
                found.push(path);
            }
        }
        found
    }

    /// The file a call means. Models write `path/to/file`, `@file`, `@root/@file` or a bare name; this maps those to a
    /// real file: the path as written when it is a file, else a file the user mentioned with that name, else the path
    /// itself when its folder exists (a new file), else the one file in the workspace with that name. A path-less
    /// whole-file write (`creating`) is never sent to the mentioned file, which it would overwrite.
    fn resolve_path(&self, raw: &str, mentions: &[String], creating: bool) -> String {
        let root = &self.config.workspace_root;
        let path = clean_path(raw).unwrap_or_else(|| raw.trim().trim_start_matches('@').replace('\\', "/"));
        let placeholder = is_placeholder_path(&path);
        let is_file = |candidate: &str| !candidate.is_empty() && root.join(candidate).is_file();
        if !placeholder && is_file(&path) {
            return path;
        }
        let name = path.rsplit('/').next().unwrap_or("");
        if !name.is_empty() {
            if let Some(found) = mentions.iter().find(|mention| mention.rsplit('/').next() == Some(name)) {
                return found.clone();
            }
        }
        if (path.is_empty() || placeholder && name.is_empty()) && !creating && mentions.len() == 1 {
            return mentions[0].clone();
        }
        let folder_exists = match path.rsplit_once('/') {
            Some((folder, _)) => root.join(folder).is_dir(),
            None => true,
        };
        if !placeholder && folder_exists {
            return path;
        }
        // A new file in a folder that does not exist yet is the file the model named. Searching for a same-named file
        // elsewhere would send the write there and overwrite it.
        if creating && !placeholder && path.contains('/') {
            return path;
        }
        if !name.is_empty() {
            let skip = ["node_modules", ".git", "target", "upstream", ".orca", "graphify-out"];
            let mut matches = walkdir::WalkDir::new(root)
                .into_iter()
                .filter_entry(|entry| !entry.file_type().is_dir() || !skip.iter().any(|dir| entry.file_name() == *dir))
                .flatten()
                .take(50_000)
                .filter(|entry| entry.file_type().is_file() && entry.file_name().to_string_lossy() == name);
            if let (Some(first), None) = (matches.next(), matches.next()) {
                return first.path().strip_prefix(root).unwrap_or(first.path()).display().to_string().replace('\\', "/");
            }
        }
        path
    }

    /// `call`'s arguments with stringified JSON coerced and file paths resolved (`resolve_path`).
    fn resolve_arguments(&self, call: &ToolCall, mentions: &[String]) -> serde_json::Value {
        // Text-protocol models (qwen4, etc.) often emit `"merge": "false"` or `"todos": "[...]"`;
        // coerce before serde so tools don't paint red type errors.
        let mut arguments = crate::tools::coerce_tool_arguments(call.arguments.clone());
        if !FILE_PATH_TOOLS.contains(&call.name.as_str()) {
            return arguments;
        }
        if let Some(object) = arguments.as_object_mut() {
            for key in PATH_KEYS {
                if let Some(serde_json::Value::String(raw)) = object.get(*key) {
                    let creating = matches!(call.name.as_str(), "write_file" | "apply_patch");
                    let resolved = self.resolve_path(raw, mentions, creating);
                    object.insert((*key).to_owned(), serde_json::Value::String(resolved));
                    break;
                }
            }
        }
        arguments
    }

    /// The file's current text, for a model whose edit did not match it.
    fn file_echo(&self, call: &ToolCall, cx: &ToolContext, mentions: &[String]) -> Option<String> {
        let arguments = self.resolve_arguments(call, mentions);
        let path = PATH_KEYS.iter().find_map(|key| arguments.get(*key).and_then(serde_json::Value::as_str))?.to_owned();
        let full = cx.ensure_inside_workspace(std::path::Path::new(&path)).ok()?;
        let text = std::fs::read_to_string(full).ok()?;
        let shown: String = text.chars().take(FILE_ECHO_CHARS).collect();
        let cut = if text.chars().count() > FILE_ECHO_CHARS { "\n… (file continues; read the rest with read_file start_line_one_indexed/end_line_one_indexed_inclusive)" } else { "" };
        Some(format!("\n\nThe file `{path}` currently contains:\n```\n{shown}{cut}\n```"))
    }

    /// Run the actions a reply wrote, in order: code-block and SEARCH/REPLACE edits and `tool` blocks (or tool calls
    /// written as bare JSON), all through the normal tools. Returns the message to send the model next when it should
    /// go on: a tool ran (it needs the output) or an edit failed (it must resend). Edits that all worked end the turn.
    async fn apply_text_actions(
        &self,
        reply: &str,
        step: usize,
        cx: &ToolContext,
        cancel: &watch::Receiver<bool>,
        state: &mut RunState,
        events: &broadcast::Sender<AgentEvent>,
    ) -> Option<String> {
        let is_tool = |name: &str| self.tools.get(name).is_some();
        let mut actions = parse_text_actions(reply, is_tool);
        if !actions.iter().any(|action| matches!(action, TextAction::Tool(_))) {
            if let Some((calls, _)) = recover_tool_calls(reply, is_tool) {
                actions.extend(calls.into_iter().map(TextAction::Tool));
            }
        }
        let can_edit = self.config.current_mode().allows("edit_file");
        actions.retain(|action| can_edit || matches!(action, TextAction::Tool(_)));
        if actions.is_empty() {
            return None;
        }
        let mut report = Vec::new();
        let mut edit_failed = false;
        let mut ran_tool = false;
        for (index, action) in actions.into_iter().enumerate() {
            if *cancel.borrow() {
                break;
            }
            let id = format!("text_{step}_{index}");
            let (call, is_edit) = match action {
                TextAction::Edit(edit) => {
                    let mut edit = edit;
                    edit.path = self.resolve_path(&edit.path, &state.mentions, edit.search.trim().is_empty());
                    if edit.path.is_empty() {
                        edit_failed = true;
                        report.push(format!("### edit block {}\nfailed: no file path. Name the file after the language in the fence, like ```html:index.html", index + 1));
                        continue;
                    }
                    let (content, is_error) = self.dispatch_text_edit(&edit, id, cx, cancel, state, events).await;
                    edit_failed |= is_error;
                    let mut line = format!("### edit {}\n{}{}", edit.path, if is_error { "failed: " } else { "" }, content.lines().next().unwrap_or(""));
                    if is_error {
                        if let Some(echo) = self.file_echo(&edit.to_tool_call(String::new()), cx, &state.mentions) {
                            line.push_str(&echo);
                        }
                    }
                    report.push(line);
                    continue;
                }
                TextAction::Code(edit) => (edit.to_tool_call(id), true),
                TextAction::Tool(call) => (ToolCall { id, name: call.name, arguments: call.arguments }, false),
            };
            let shown = call.arguments.to_string();
            let (content, is_error) = self.dispatch(&call, cx, cancel, state, events).await;
            if is_edit {
                edit_failed |= is_error;
                let path = self.resolve_arguments(&call, &state.mentions).get("target_file").and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
                let first = content.lines().next().unwrap_or("");
                report.push(format!("### edit {path}\n{}{}", if is_error { "failed: " } else { "" }, if is_error { content.as_str() } else { first }));
            } else {
                ran_tool = true;
                let content: String = content.chars().take(TOOL_RESULT_CHARS).collect();
                report.push(format!("### {} {}\n{}{}", call.name, shown, if is_error { "failed: " } else { "" }, content));
            }
        }
        if !edit_failed && !ran_tool {
            return None;
        }
        let mut text = format!("Results of your actions:\n\n{}", report.join("\n\n"));
        if edit_failed {
            text.push_str("\n\nResend only the failed edits, corrected: copy the unchanged lines around each change exactly from the file shown above.");
        } else {
            text.push_str("\n\nContinue with the task. When it is done, reply with a short summary and no more blocks.");
        }
        Some(text)
    }

    /// One SEARCH/REPLACE block as a tool call. An edit whose text ends mid-line (a minified file) is retried without the
    /// line break the block adds.
    async fn dispatch_text_edit(
        &self,
        edit: &crate::text_edit::TextEdit,
        id: String,
        cx: &ToolContext,
        cancel: &watch::Receiver<bool>,
        state: &mut RunState,
        events: &broadcast::Sender<AgentEvent>,
    ) -> (String, bool) {
        let call = edit.to_tool_call(id.clone());
        let started = std::time::Instant::now();
        let _ = events.send(AgentEvent::ToolStarted {
            name: call.name.clone(),
            id: id.clone(),
            arguments: call.arguments.clone(),
        });
        let (mut content, mut is_error) = self.run_call(&call, cx, cancel, state, events).await;
        if is_error {
            if let Some(trimmed) = edit.without_trailing_newline() {
                let (second, second_error) = self.run_call(&trimmed.to_tool_call(id.clone()), cx, cancel, state, events).await;
                if !second_error {
                    (content, is_error) = (second, false);
                }
            }
        }
        let duration_ms = started.elapsed().as_millis() as u64;
        let _ = events.send(AgentEvent::ToolFinished { name: call.name.clone(), id, content: content.clone(), is_error, duration_ms });
        (content, is_error)
    }

    /// Run one tool call: mode check, approval, execution, events. Always yields a result for the model; a failed edit
    /// also carries the file's text, so the model can copy from it instead of guessing again.
    /// Writes the change a model only described. Asks the apply model for the whole updated file, then saves it with
    /// `write_file` so the edit is tracked, checkpointed and can be undone like any other. Returns what to tell the
    /// model, or `None` when nothing could be applied (the reason is in a notice).
    async fn rewrite_mentioned_file(
        &self,
        reply: &str,
        step: usize,
        cx: &ToolContext,
        cancel: &watch::Receiver<bool>,
        state: &mut RunState,
        events: &broadcast::Sender<AgentEvent>,
    ) -> Option<String> {
        state.rewrite_tried = true;
        let path = state.mentions.first()?.clone();
        let full = cx.ensure_inside_workspace(std::path::Path::new(&path)).ok()?;
        let original = std::fs::read_to_string(&full).ok()?;
        let notice = |text: String| {
            let _ = events.send(AgentEvent::Notice { text });
        };
        notice(format!("The model described a change to {path} without making it; applying it to the file."));
        let apply = ProviderApply::new(self.provider.clone(), self.config.model.clone());
        let rewritten = match apply.apply(&path, &original, &state.request, reply).await {
            Ok(text) => text,
            Err(reason) => {
                notice(format!("Could not apply the described change to {path}: {reason}"));
                return None;
            }
        };
        if rewritten == original {
            notice(format!("The described change would not alter {path}; nothing was written."));
            return None;
        }
        let call = ToolCall { id: format!("rewrite_{step}"), name: "write_file".into(), arguments: serde_json::json!({ "path": path, "contents": rewritten }) };
        let (content, is_error) = self.dispatch(&call, cx, cancel, state, events).await;
        let first = content.lines().next().unwrap_or("").to_owned();
        Some(if is_error {
            format!("Orca tried to apply your described change to `{path}` and could not: {first}. Say so plainly; do not claim the file changed.")
        } else {
            format!("Orca applied the change you described to `{path}` ({first}). Reply with a short summary of what changed and no code blocks.")
        })
    }

    async fn dispatch(
        &self,
        call: &ToolCall,
        cx: &ToolContext,
        cancel: &watch::Receiver<bool>,
        state: &mut RunState,
        events: &broadcast::Sender<AgentEvent>,
    ) -> (String, bool) {
        let started = std::time::Instant::now();
        let _ = events.send(AgentEvent::ToolStarted {
            name: call.name.clone(),
            id: call.id.clone(),
            arguments: call.arguments.clone(),
        });
        let (content, is_error) = self.run_call(call, cx, cancel, state, events).await;
        let duration_ms = started.elapsed().as_millis() as u64;
        if let Some(store) = &state.traces {
            store.append_sync(
                &self.config.execution_id,
                &TraceRecord {
                    execution_id: self.config.execution_id.to_string(),
                    timestamp_ms: now_unix_ms(),
                    event: "tool_finished".into(),
                    state: None,
                    tool: Some(call.name.clone()),
                    duration_ms: Some(duration_ms),
                    is_error,
                    detail: content.chars().take(240).collect(),
                },
            );
        }
        let _ = events.send(AgentEvent::ToolFinished {
            name: call.name.clone(),
            id: call.id.clone(),
            content: content.clone(),
            is_error,
            duration_ms,
        });
        let mut content = content;
        if is_error && FILE_EDIT_TOOLS.contains(&call.name.as_str()) {
            if let Some(echo) = self.file_echo(call, cx, &state.mentions) {
                content.push_str(&echo);
            }
        }
        (content, is_error)
    }

    async fn handle_suggest_mode(
        &self,
        call: &ToolCall,
        cancel: &watch::Receiver<bool>,
        _state: &mut RunState,
        events: &broadcast::Sender<AgentEvent>,
    ) -> (String, bool) {
        let wanted_raw = call
            .arguments
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let reason = call
            .arguments
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("Switch modes to finish this task.")
            .trim();
        let wanted = match wanted_raw.as_str() {
            "ask" => AgentMode::Ask,
            "plan" => AgentMode::Plan,
            "debug" => AgentMode::Debug,
            "agent" => AgentMode::Agent,
            _ => {
                return (
                    format!("unknown mode `{wanted_raw}`; use ask, plan, debug, or agent"),
                    true,
                );
            }
        };
        let current = self.config.current_mode();
        if wanted == current {
            return (format!("Already in {} mode.", current.as_str()), false);
        }
        let summary = format!(
            "Switch from {} to {}? {}",
            current.as_str(),
            wanted.as_str(),
            reason
        );
        let Some(approver) = self.config.approver.as_ref() else {
            return (
                format!(
                    "Suggested switching to {} mode ({reason}), but nobody can confirm it in this run. Stay in {}.",
                    wanted.as_str(),
                    current.as_str()
                ),
                true,
            );
        };
        self.emit_state(
            AgentRunState::WaitingForApproval,
            Some(summary.clone()),
            events,
            &None,
        );
        let _ = events.send(AgentEvent::ApprovalRequested {
            id: call.id.clone(),
            name: "suggest_mode".into(),
            summary: summary.clone(),
        });
        let request = ApprovalRequest {
            id: call.id.clone(),
            tool: "suggest_mode".into(),
            summary,
        };
        let decision = tokio::select! {
            decision = approver.approve(request) => decision,
            () = cancelled(cancel.clone()) => Decision::Deny,
        };
        match decision {
            Decision::Allow | Decision::AllowForRun => {
                if let Ok(mut guard) = self.config.live_mode.lock() {
                    *guard = wanted;
                }
                let _ = events.send(AgentEvent::ModeChanged { mode: wanted });
                let _ = events.send(AgentEvent::Notice {
                    text: format!("Switched to {} mode.", wanted.as_str()),
                });
                self.emit_state(AgentRunState::Thinking, Some(format!("Mode → {}", wanted.as_str())), events, &None);
                (
                    format!(
                        "User confirmed the switch to {} mode. Continue in that mode.",
                        wanted.as_str()
                    ),
                    false,
                )
            }
            Decision::Deny => {
                self.emit_state(AgentRunState::Thinking, None, events, &None);
                (
                    format!(
                        "User stayed in {} mode. Do not retry suggest_mode for the same switch unless the task clearly changed.",
                        current.as_str()
                    ),
                    false,
                )
            }
        }
    }

    async fn run_call(
        &self,
        call: &ToolCall,
        cx: &ToolContext,
        cancel: &watch::Receiver<bool>,
        state: &mut RunState,
        events: &broadcast::Sender<AgentEvent>,
    ) -> (String, bool) {
        let mode_now = self.config.current_mode();
        if call.name == "suggest_mode" {
            return self.handle_suggest_mode(call, cancel, state, events).await;
        }
        if !mode_now.allows(&call.name) {
            return (format!("tool `{}` is not allowed in {} mode", call.name, mode_now.as_str()), true);
        }
        let Some(tool) = self.tools.get(&call.name) else {
            let known: Vec<String> = self.tools.definitions_for(mode_now).iter().filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned)).collect();
            return (format!("unknown tool `{}`; the tools are: {}", call.name, known.join(", ")), true);
        };
        let mut arguments = self.resolve_arguments(call, &state.mentions);
        let mut hook_extra = serde_json::json!({});
        let pre = self
            .config
            .hooks
            .fire(
                HookEvent::PreToolUse,
                Some(&call.name),
                HookRunner::tool_payload(&call.name, &arguments, serde_json::json!({
                    "hook_event_name": HookEvent::PreToolUse.as_str(),
                    "session_id": self.config.execution_id.to_string(),
                })),
            )
            .await;
        if pre.permission == HookPermission::Deny {
            let reason = pre.user_message.unwrap_or_else(|| format!("blocked by preToolUse hook for `{}`", call.name));
            let _ = self
                .config
                .hooks
                .fire(
                    HookEvent::PostToolUseFailure,
                    Some(&call.name),
                    HookRunner::tool_payload(
                        &call.name,
                        &arguments,
                        serde_json::json!({
                            "hook_event_name": HookEvent::PostToolUseFailure.as_str(),
                            "error_message": reason,
                        }),
                    ),
                )
                .await;
            return (reason, true);
        }
        if let Some(msg) = pre.agent_message {
            let _ = events.send(AgentEvent::Notice { text: msg });
        }
        if let Some(updated) = pre.updated_input {
            arguments = updated;
        }
        if let Some(ctx) = pre.additional_context {
            hook_extra = serde_json::json!({ "pre_context": ctx });
        }
        if call.name == "run_terminal_cmd" || call.name == "run_terminal" {
            if let Some(cmd) = shell_command_from_args(&arguments) {
                let shell = self
                    .config
                    .hooks
                    .fire(
                        HookEvent::BeforeShellExecution,
                        Some(cmd),
                        serde_json::json!({
                            "hook_event_name": HookEvent::BeforeShellExecution.as_str(),
                            "command": cmd,
                            "session_id": self.config.execution_id.to_string(),
                        }),
                    )
                    .await;
                if shell.permission == HookPermission::Deny {
                    return (shell.user_message.unwrap_or_else(|| "blocked by beforeShellExecution hook".into()), true);
                }
            }
        }
        if call.name.starts_with("mcp__") {
            let mcp = self
                .config
                .hooks
                .fire(
                    HookEvent::BeforeMcpExecution,
                    Some(&call.name),
                    HookRunner::tool_payload(&call.name, &arguments, serde_json::json!({
                        "hook_event_name": HookEvent::BeforeMcpExecution.as_str(),
                    })),
                )
                .await;
            if mcp.permission == HookPermission::Deny {
                return (mcp.user_message.unwrap_or_else(|| "blocked by beforeMCPExecution hook".into()), true);
            }
        }

        let verdict = evaluate(&call.name, &arguments, &self.config.permissions, &self.config.workspace_root);
        if let Verdict::Deny(reason) = &verdict {
            // Soft for read-only tools: red Deny stalls text-protocol models that keep retrying.
            let soft = matches!(
                call.name.as_str(),
                "read_file"
                    | "list_dir"
                    | "search"
                    | "find_files"
                    | "codebase_search"
                    | "read_skill"
                    | "list_skills"
                    | "graphify_query"
                    | "read_diagnostics"
                    | "web_fetch"
                    | "web_search"
            );
            return (reason.clone(), !soft);
        }

        let mut call_cx = cx.clone();
        if verdict == Verdict::Trusted {
            call_cx.terminal_approved = true;
        }
        if self.config.auto_checkpoint {
            for key in ["target_file", "file_path", "path", "file", "source_path", "destination_path"] {
                if let Some(rel) = arguments.get(key).and_then(serde_json::Value::as_str) {
                    if matches!(
                        call.name.as_str(),
                        "edit_file" | "search_replace" | "reapply" | "write_file" | "apply_patch" | "delete_file" | "move_file"
                    ) {
                        let store = CheckpointStore::in_workspace(&self.config.workspace_root);
                        state.wave_checkpoint = store.record_wave_before_sync(
                            state.wave_checkpoint,
                            &state.wave_label,
                            rel,
                        );
                    }
                }
            }
        }
        if let Verdict::Ask(reason) = &verdict {
            // Asked every time: an earlier "allow for this run" does not cover these calls.
            let Some(approver) = self.config.approver.as_ref() else {
                return (format!("`{}` needs the user's approval ({reason}), and nobody can give it in this run", call.name), true);
            };
            self.emit_state(AgentRunState::WaitingForApproval, Some(format!("{}: {reason}", call.name)), events, &state.traces);
            let _ = events.send(AgentEvent::ApprovalRequested { id: call.id.clone(), name: call.name.clone(), summary: reason.clone() });
            let request = ApprovalRequest { id: call.id.clone(), tool: call.name.clone(), summary: reason.clone() };
            let decision = tokio::select! {
                decision = approver.approve(request) => decision,
                () = cancelled(cancel.clone()) => Decision::Deny,
            };
            self.emit_state(AgentRunState::RunningTools, None, events, &state.traces);
            match decision {
                Decision::Allow | Decision::AllowForRun => call_cx.terminal_approved = true,
                Decision::Deny => return (format!("the user did not allow `{}`", call.name), true),
            }
        } else if needs_approval(&call.name) && !call_cx.terminal_approved {
            if state.approved_for_run.contains(&call.name) {
                call_cx.terminal_approved = true;
            } else if let Some(approver) = &self.config.approver {
                let summary = approval_summary(&call.name, &arguments);
                self.emit_state(
                    AgentRunState::WaitingForApproval,
                    Some(format!("{}: {summary}", call.name)),
                    events,
                    &state.traces,
                );
                let _ = events.send(AgentEvent::ApprovalRequested { id: call.id.clone(), name: call.name.clone(), summary: summary.clone() });
                let request = ApprovalRequest { id: call.id.clone(), tool: call.name.clone(), summary };
                let decision = tokio::select! {
                    decision = approver.approve(request) => decision,
                    () = cancelled(cancel.clone()) => Decision::Deny,
                };
                self.emit_state(AgentRunState::RunningTools, None, events, &state.traces);
                match decision {
                    Decision::Allow => call_cx.terminal_approved = true,
                    Decision::AllowForRun => {
                        state.approved_for_run.insert(call.name.clone());
                        call_cx.terminal_approved = true;
                    }
                    Decision::Deny => return (format!("the user did not allow `{}`", call.name), true),
                }
            }
        }

        let tool_timeout = tool.timeout();
        // Cancel must abort in-flight tools (shell, MCP, long reads), not wait for timeout.
        let outcome = tokio::select! {
            result = tokio::time::timeout(tool_timeout, tool.call(arguments.clone(), &call_cx)) => match result {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(error)) => ToolOutcome::err(error.to_string()),
                Err(_) => ToolOutcome::err(format!("tool `{}` timed out after {}s", call.name, tool_timeout.as_secs())),
            },
            () = cancelled(cancel.clone()) => {
                return (format!("tool `{}` cancelled", call.name), true);
            }
        };
        if !outcome.is_error && FILE_WRITE_TOOLS.contains(&call.name.as_str()) {
            state.wrote = true;
            let _ = self
                .config
                .hooks
                .fire(
                    HookEvent::AfterFileEdit,
                    Some("Write"),
                    HookRunner::tool_payload(
                        &call.name,
                        &arguments,
                        serde_json::json!({
                            "hook_event_name": HookEvent::AfterFileEdit.as_str(),
                        }),
                    ),
                )
                .await;
        }
        let post_event = if outcome.is_error {
            HookEvent::PostToolUseFailure
        } else {
            HookEvent::PostToolUse
        };
        let post = self
            .config
            .hooks
            .fire(
                post_event,
                Some(&call.name),
                HookRunner::tool_payload(
                    &call.name,
                    &arguments,
                    serde_json::json!({
                        "hook_event_name": post_event.as_str(),
                        "tool_output": outcome.content.chars().take(8_000).collect::<String>(),
                        "is_error": outcome.is_error,
                        "pre_context": hook_extra.get("pre_context").cloned().unwrap_or(serde_json::Value::Null),
                    }),
                ),
            )
            .await;
        if let Some(msg) = post.agent_message.or(post.user_message) {
            let _ = events.send(AgentEvent::Notice { text: msg });
        }
        let mut content = if is_untrusted_source(&call.name) {
            fence(&call.name, &outcome.content)
        } else {
            outcome.content
        };
        if let Some(ctx) = post.additional_context {
            content.push_str("\n\n");
            content.push_str(&ctx);
        }
        (content, outcome.is_error)
    }

    fn finish(
        &self,
        messages: Vec<Message>,
        steps: usize,
        cancelled: bool,
        state: &mut RunState,
        events: &broadcast::Sender<AgentEvent>,
    ) -> LoopOutcome {
        if let Some(wave_id) = &state.wave_checkpoint {
            CheckpointStore::in_workspace(&self.config.workspace_root).seal_wave_sync(wave_id);
        }
        state.metrics.duration_ms = state.started_at.elapsed().as_millis() as u64;
        state.metrics.total_tokens = state.metrics.prompt_tokens + state.metrics.completion_tokens;
        state.metrics.estimated_cost_usd = estimate_cost_usd(
            &self.config.model,
            state.metrics.prompt_tokens,
            state.metrics.completion_tokens,
        );
        let _ = events.send(AgentEvent::Metrics {
            metrics: state.metrics.clone(),
        });
        let terminal_state = if cancelled {
            AgentRunState::Cancelled
        } else {
            AgentRunState::Completed
        };
        self.emit_state(terminal_state, None, events, &state.traces);
        let outcome = LoopOutcome { messages: messages.clone(), steps, cancelled };
        let _ = events.send(AgentEvent::Done { outcome: outcome.clone() });
        let hooks = self.config.hooks.clone();
        let exec_id = self.config.execution_id.to_string();
        let reply = messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant)
            .map(|m| m.plain_text())
            .unwrap_or_default();
        let status = if cancelled { "cancelled" } else { "completed" };
        tokio::spawn(async move {
            let payload = |event: HookEvent, extra: serde_json::Value| {
                let mut map = serde_json::Map::new();
                map.insert("hook_event_name".into(), serde_json::json!(event.as_str()));
                map.insert("session_id".into(), serde_json::json!(exec_id.clone()));
                map.insert("status".into(), serde_json::json!(status));
                if let Some(obj) = extra.as_object() {
                    for (k, v) in obj {
                        map.insert(k.clone(), v.clone());
                    }
                }
                serde_json::Value::Object(map)
            };
            let _ = hooks
                .fire(HookEvent::AfterAgentResponse, None, payload(HookEvent::AfterAgentResponse, serde_json::json!({ "text": reply })))
                .await;
            let _ = hooks
                .fire(HookEvent::Stop, None, payload(HookEvent::Stop, serde_json::json!({ "loop_count": 0 })))
                .await;
            let _ = hooks.fire(HookEvent::SessionEnd, None, payload(HookEvent::SessionEnd, serde_json::json!({}))).await;
        });
        outcome
    }

    /// Convenience: one user prompt, no cancel, discard events.
    pub async fn run_once(&self, user_text: impl Into<String>) -> AgentResult<LoopOutcome> {
        let (_tx, rx) = watch::channel(false);
        let (events, _rx) = broadcast::channel(64);
        let messages = vec![Message::text(Role::User, user_text)];
        self.run(messages, rx, events).await
    }
}
