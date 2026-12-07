//! Agent loop: model → tool_calls → execute → results → repeat.

use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::{broadcast, watch};

use crate::error::{AgentError, AgentResult};
use crate::mode::AgentMode;
use crate::policy::PathPolicy;
use crate::provider::{ChatRequest, Provider, ProviderStream};
use crate::tools::{ToolContext, ToolRegistry};
use crate::types::{Message, Role, ToolResultMessage};

#[derive(Clone, Debug)]
pub struct LoopConfig {
    pub workspace_root: PathBuf,
    pub mode: AgentMode,
    pub model: String,
    pub max_steps: usize,
    /// When true, `run_terminal` is allowed for this run.
    pub terminal_approved: bool,
    pub path_policy: PathPolicy,
    pub auto_checkpoint: bool,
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

impl AgentLoop {
    pub fn new(provider: Arc<dyn Provider>, tools: ToolRegistry, config: LoopConfig) -> Self {
        Self { provider, tools, config }
    }

    /// Run until the model stops calling tools, the step budget is hit, or cancel is signaled.
    pub async fn run(&self, mut messages: Vec<Message>, mut cancel: watch::Receiver<bool>, events: broadcast::Sender<AgentEvent>) -> AgentResult<LoopOutcome> {
        let mut steps = 0;
        loop {
            if *cancel.borrow() {
                let outcome = LoopOutcome { messages, steps, cancelled: true };
                let _ = events.send(AgentEvent::Done { outcome: outcome.clone() });
                return Ok(outcome);
            }
            if steps >= self.config.max_steps {
                return Err(AgentError::StepBudget(self.config.max_steps));
            }
            steps += 1;

            // Ask mode is chat-only: omit tools so providers (e.g. Ollama) that reject tool schemas still work.
            let tools = if self.config.mode == AgentMode::Ask {
                Vec::new()
            } else {
                self.tools.definitions()
            };
            let request = ChatRequest {
                messages: messages.clone(),
                tools,
                model: self.config.model.clone(),
            };
            let mut stream = self.provider.complete(request).await?;
            let mut finished: Option<Message> = None;
            while let Some(item) = stream.next().await {
                if *cancel.borrow_and_update() {
                    let outcome = LoopOutcome { messages, steps, cancelled: true };
                    let _ = events.send(AgentEvent::Done { outcome: outcome.clone() });
                    return Ok(outcome);
                }
                match item? {
                    ProviderStream::Delta(token) => {
                        let _ = events.send(AgentEvent::Token { text: token });
                    }
                    ProviderStream::Finished(message) => {
                        finished = Some(message);
                    }
                }
            }
            let assistant = finished.ok_or_else(|| AgentError::Provider("provider ended without a finished message".into()))?;
            let _ = events.send(AgentEvent::Assistant { message: assistant.clone() });
            let tool_calls = assistant.tool_calls.clone().unwrap_or_default();
            messages.push(assistant);

            if tool_calls.is_empty() {
                let outcome = LoopOutcome { messages, steps, cancelled: false };
                let _ = events.send(AgentEvent::Done { outcome: outcome.clone() });
                return Ok(outcome);
            }

            let cx = ToolContext {
                workspace_root: self.config.workspace_root.clone(),
                mode: self.config.mode,
                terminal_approved: self.config.terminal_approved,
                path_policy: self.config.path_policy.clone(),
                auto_checkpoint: self.config.auto_checkpoint,
            };

            for call in tool_calls {
                let _ = events.send(AgentEvent::ToolStarted { name: call.name.clone(), id: call.id.clone() });
                if !self.config.mode.allows(&call.name) {
                    let denied = format!("tool `{}` is not allowed in {} mode", call.name, self.config.mode.as_str());
                    let result = ToolResultMessage {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        content: denied.clone(),
                        is_error: true,
                    };
                    let _ = events.send(AgentEvent::ToolFinished {
                        name: call.name.clone(),
                        id: call.id.clone(),
                        content: denied,
                        is_error: true,
                    });
                    messages.push(result.into());
                    continue;
                }
                let Some(tool) = self.tools.get(&call.name) else {
                    let missing = format!("unknown tool `{}`", call.name);
                    let result = ToolResultMessage {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        content: missing.clone(),
                        is_error: true,
                    };
                    let _ = events.send(AgentEvent::ToolFinished {
                        name: call.name.clone(),
                        id: call.id,
                        content: missing,
                        is_error: true,
                    });
                    messages.push(result.into());
                    continue;
                };
                let outcome = match tool.call(call.arguments.clone(), &cx).await {
                    Ok(outcome) => outcome,
                    Err(error) => crate::tools::ToolOutcome::err(error.to_string()),
                };
                let _ = events.send(AgentEvent::ToolFinished {
                    name: call.name.clone(),
                    id: call.id.clone(),
                    content: outcome.content.clone(),
                    is_error: outcome.is_error,
                });
                messages.push(
                    ToolResultMessage {
                        tool_call_id: call.id,
                        name: call.name,
                        content: outcome.content,
                        is_error: outcome.is_error,
                    }
                    .into(),
                );
            }
        }
    }

    /// Convenience: one user prompt, no cancel, discard events.
    pub async fn run_once(&self, user_text: impl Into<String>) -> AgentResult<LoopOutcome> {
        let (_tx, rx) = watch::channel(false);
        let (events, _rx) = broadcast::channel(64);
        let messages = vec![Message::text(Role::User, user_text)];
        self.run(messages, rx, events).await
    }
}
