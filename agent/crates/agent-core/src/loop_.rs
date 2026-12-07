//! Agent loop: model → tool_calls → execute → results → repeat.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::{broadcast, watch};

use crate::approval::{ApprovalRequest, Approver, Decision, approval_summary, needs_approval};
use crate::changes::{ChangeKind, ChangeTracker};
use crate::error::{AgentError, AgentResult};
use crate::mode::AgentMode;
use crate::policy::PathPolicy;
use crate::provider::{ChatRequest, Provider, ProviderStream};
use crate::text_edit::{PROTOCOL_PROMPT, parse_text_edits};
use crate::tools::{ToolContext, ToolOutcome, ToolRegistry};
use crate::types::{Message, Role, ToolCall, ToolResultMessage};

#[derive(Clone)]
pub struct LoopConfig {
    pub workspace_root: PathBuf,
    pub mode: AgentMode,
    pub model: String,
    pub max_steps: usize,
    /// When true, `run_terminal` is allowed for this run without asking.
    pub terminal_approved: bool,
    pub path_policy: PathPolicy,
    pub auto_checkpoint: bool,
    /// Receives every file the agent writes. Keep a clone to list, diff, keep or undo the changes.
    pub changes: ChangeTracker,
    /// Asked before `run_terminal` runs (unless `terminal_approved`). Without one the tool refuses.
    pub approver: Option<Arc<dyn Approver>>,
}

impl std::fmt::Debug for LoopConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopConfig")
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
        Self {
            workspace_root: workspace_root.into(),
            mode: AgentMode::Agent,
            model: "mock".into(),
            max_steps: 16,
            terminal_approved: false,
            path_policy: PathPolicy::default(),
            auto_checkpoint: true,
            changes: ChangeTracker::new(),
            approver: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Token { text: String },
    Assistant { message: Message },
    ToolStarted { name: String, id: String },
    ToolFinished { name: String, id: String, content: String, is_error: bool },
    /// A tool call created, modified or deleted a file. `diff` is that call's unified diff; the file's net
    /// change since the run began is in the run's `ChangeTracker`.
    FileChanged { path: String, kind: ChangeKind, added: usize, removed: usize, diff: String },
    /// The loop is waiting for the user to allow a tool call.
    ApprovalRequested { id: String, name: String, summary: String },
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

/// Resolves when cancel is signaled; never resolves if the sender is gone without signaling.
async fn cancelled(mut cancel: watch::Receiver<bool>) {
    loop {
        if *cancel.borrow() {
            return;
        }
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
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
        ToolContext {
            workspace_root: self.config.workspace_root.clone(),
            mode: self.config.mode,
            terminal_approved: self.config.terminal_approved,
            path_policy: self.config.path_policy.clone(),
            auto_checkpoint: self.config.auto_checkpoint,
            changes: self.config.changes.clone(),
            events: Some(events.clone()),
        }
    }

    /// Run until the model stops calling tools, the step budget is hit, or cancel is signaled.
    pub async fn run(&self, mut messages: Vec<Message>, cancel: watch::Receiver<bool>, events: broadcast::Sender<AgentEvent>) -> AgentResult<LoopOutcome> {
        let mode = self.config.mode;
        let mut steps = 0;
        // Ask mode is chat-only: omit tools so providers (e.g. Ollama) that reject tool schemas still work.
        let mut tools_enabled = mode != AgentMode::Ask && self.provider.supports_tools(&self.config.model);
        let mut text_edit = false;
        if mode != AgentMode::Ask && !tools_enabled {
            text_edit = self.enter_text_mode(mode, &mut messages, &events);
        }
        let mut approved_for_run: HashSet<String> = HashSet::new();

        loop {
            if *cancel.borrow() {
                return Ok(self.finish(messages, steps, true, &events));
            }
            if steps >= self.config.max_steps {
                return Err(AgentError::StepBudget(self.config.max_steps));
            }
            steps += 1;

            let tools = if tools_enabled { self.tools.definitions_for(mode) } else { Vec::new() };
            let request = ChatRequest { messages: messages.clone(), tools, model: self.config.model.clone() };
            let mut stream = self.provider.complete(request).await?;
            let mut finished: Option<Message> = None;
            let mut tools_rejected = false;
            while let Some(item) = stream.next().await {
                if *cancel.borrow() {
                    return Ok(self.finish(messages, steps, true, &events));
                }
                match item? {
                    ProviderStream::Delta(token) => {
                        let _ = events.send(AgentEvent::Token { text: token });
                    }
                    ProviderStream::Finished(message) => finished = Some(message),
                    ProviderStream::ToolsUnsupported => {
                        tools_rejected = true;
                        break;
                    }
                }
            }
            if tools_rejected {
                // The model refused tool schemas before generating anything: ask again without them.
                tools_enabled = false;
                text_edit = self.enter_text_mode(mode, &mut messages, &events);
                steps -= 1;
                continue;
            }

            let assistant = finished.ok_or_else(|| AgentError::Provider("provider ended without a finished message".into()))?;
            let _ = events.send(AgentEvent::Assistant { message: assistant.clone() });
            let tool_calls = assistant.tool_calls.clone().unwrap_or_default();
            let reply_text = assistant.plain_text();
            messages.push(assistant);

            if tool_calls.is_empty() {
                if text_edit {
                    let cx = self.tool_context(&events);
                    if let Some(feedback) = self.apply_text_edits(&reply_text, steps, &cx, &cancel, &mut approved_for_run, &events).await {
                        // Some blocks failed: show the model why and let it resend them.
                        messages.push(Message::text(Role::User, feedback));
                        continue;
                    }
                }
                return Ok(self.finish(messages, steps, false, &events));
            }

            let cx = self.tool_context(&events);
            for call in tool_calls {
                let (content, is_error) = self.dispatch(&call, &cx, &cancel, &mut approved_for_run, &events).await;
                messages.push(ToolResultMessage { tool_call_id: call.id, name: call.name, content, is_error }.into());
            }
        }
    }

    /// Switch the run to SEARCH/REPLACE edits. Returns whether text edits are active (Agent mode only).
    fn enter_text_mode(&self, mode: AgentMode, messages: &mut Vec<Message>, events: &broadcast::Sender<AgentEvent>) -> bool {
        let editing = mode == AgentMode::Agent;
        if editing {
            add_system_note(messages, PROTOCOL_PROMPT);
        }
        let text = if editing {
            format!("`{}` can't call tools, so Orca applies the SEARCH/REPLACE blocks in its replies. For tool-driven edits and commands, pick a tool-capable model.", self.config.model)
        } else {
            format!("`{}` can't call tools, so this run only chats.", self.config.model)
        };
        let _ = events.send(AgentEvent::Notice { text });
        editing
    }

    /// Apply the SEARCH/REPLACE blocks of a reply through the normal tools. Returns feedback for the model when any failed.
    async fn apply_text_edits(
        &self,
        reply: &str,
        step: usize,
        cx: &ToolContext,
        cancel: &watch::Receiver<bool>,
        approved_for_run: &mut HashSet<String>,
        events: &broadcast::Sender<AgentEvent>,
    ) -> Option<String> {
        let edits = parse_text_edits(reply);
        if edits.is_empty() {
            return None;
        }
        let mut report = Vec::new();
        let mut failed = false;
        for (index, edit) in edits.iter().enumerate() {
            if edit.path.is_empty() {
                failed = true;
                report.push(format!("- block {}: no file path on the line above the block", index + 1));
                continue;
            }
            let call = edit.to_tool_call(format!("text_edit_{step}_{index}"));
            let (content, is_error) = self.dispatch(&call, cx, cancel, approved_for_run, events).await;
            failed |= is_error;
            report.push(format!("- {}: {}", edit.path, content.lines().next().unwrap_or("")));
        }
        failed.then(|| format!("Edit results:\n{}\nResend only the failed blocks, corrected. Copy SEARCH text exactly from the file.", report.join("\n")))
    }

    /// Run one tool call: mode check, approval, execution, events. Always yields a result for the model.
    async fn dispatch(
        &self,
        call: &ToolCall,
        cx: &ToolContext,
        cancel: &watch::Receiver<bool>,
        approved_for_run: &mut HashSet<String>,
        events: &broadcast::Sender<AgentEvent>,
    ) -> (String, bool) {
        let _ = events.send(AgentEvent::ToolStarted { name: call.name.clone(), id: call.id.clone() });
        let (content, is_error) = self.run_call(call, cx, cancel, approved_for_run, events).await;
        let _ = events.send(AgentEvent::ToolFinished { name: call.name.clone(), id: call.id.clone(), content: content.clone(), is_error });
        (content, is_error)
    }

    async fn run_call(
        &self,
        call: &ToolCall,
        cx: &ToolContext,
        cancel: &watch::Receiver<bool>,
        approved_for_run: &mut HashSet<String>,
        events: &broadcast::Sender<AgentEvent>,
    ) -> (String, bool) {
        if !self.config.mode.allows(&call.name) {
            return (format!("tool `{}` is not allowed in {} mode", call.name, self.config.mode.as_str()), true);
        }
        let Some(tool) = self.tools.get(&call.name) else {
            return (format!("unknown tool `{}`", call.name), true);
        };

        let mut call_cx = cx.clone();
        if needs_approval(&call.name) && !call_cx.terminal_approved {
            if approved_for_run.contains(&call.name) {
                call_cx.terminal_approved = true;
            } else if let Some(approver) = &self.config.approver {
                let summary = approval_summary(&call.name, &call.arguments);
                let _ = events.send(AgentEvent::ApprovalRequested { id: call.id.clone(), name: call.name.clone(), summary: summary.clone() });
                let request = ApprovalRequest { id: call.id.clone(), tool: call.name.clone(), summary };
                let decision = tokio::select! {
                    decision = approver.approve(request) => decision,
                    () = cancelled(cancel.clone()) => Decision::Deny,
                };
                match decision {
                    Decision::Allow => call_cx.terminal_approved = true,
                    Decision::AllowForRun => {
                        approved_for_run.insert(call.name.clone());
                        call_cx.terminal_approved = true;
                    }
                    Decision::Deny => return (format!("the user did not allow `{}`", call.name), true),
                }
            }
        }

        let outcome = match tool.call(call.arguments.clone(), &call_cx).await {
            Ok(outcome) => outcome,
            Err(error) => ToolOutcome::err(error.to_string()),
        };
        (outcome.content, outcome.is_error)
    }

    fn finish(&self, messages: Vec<Message>, steps: usize, cancelled: bool, events: &broadcast::Sender<AgentEvent>) -> LoopOutcome {
        let outcome = LoopOutcome { messages, steps, cancelled };
        let _ = events.send(AgentEvent::Done { outcome: outcome.clone() });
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
