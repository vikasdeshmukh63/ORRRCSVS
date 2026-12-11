//! `InboxHandler` that runs a real `AgentLoop` and only reports success after verified results.

use std::sync::Arc;
use std::time::Duration;

use agent_approval::ApprovalService;
use agent_core::{
    AgentLoop, AgentMode, ChangeTracker, LoopConfig, Message, MockProvider, Provider, Role,
    ToolRegistry,
};
use agent_queue::Envelope;
use agent_recovery::ToolIntentLog;
use agent_registry::{AgentCommunicator, HandleOutcome, InboxHandler};
use agent_storage::{AgentId, ProjectId, TaskId, TaskLifecycleStatus};
use agent_tasks::TaskManager;
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::approvals::ApprovalBridge;
use crate::config::ToolBackendConfig;
use crate::tools::register_intent_logged_runtime_tools;

/// Shared dependencies for every inbox message handled by the host.
#[derive(Clone)]
pub struct HandlerDeps {
    pub workspace_root: std::path::PathBuf,
    pub project_id: ProjectId,
    pub tasks: TaskManager,
    pub intents: ToolIntentLog,
    pub approvals: ApprovalService,
    pub backends: ToolBackendConfig,
    pub provider: Arc<dyn Provider>,
    pub model: String,
    pub max_steps: usize,
    pub record_traces: bool,
    pub approval_poll: Duration,
    pub cancel: watch::Receiver<bool>,
}

/// Production inbox handler: durable task lease → AgentLoop → complete/fail with verification.
pub struct AgentLoopInboxHandler {
    deps: HandlerDeps,
}

impl AgentLoopInboxHandler {
    pub fn new(deps: HandlerDeps) -> Self {
        Self { deps }
    }

    fn instruction_from_envelope(envelope: &Envelope) -> String {
        envelope
            .payload
            .get("instruction")
            .and_then(|v| v.as_str())
            .or_else(|| envelope.payload.get("content").and_then(|v| v.as_str()))
            .unwrap_or("(empty instruction)")
            .to_owned()
    }

    fn build_tools(
        &self,
        task_id: Option<&TaskId>,
        agent_id: &AgentId,
    ) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        let _pool = register_intent_logged_runtime_tools(
            &mut registry,
            &self.deps.workspace_root,
            &self.deps.backends,
            self.deps.intents.clone(),
            self.deps.project_id.clone(),
            task_id.cloned(),
            Some(agent_id.clone()),
        );
        // Optional YepAPI provider — isolated; failures never abort the Agent OS host.
        // Agent kind inferred from agent id prefix / suffix: coding deny-by-default.
        let root = self.deps.workspace_root.clone();
        let yep_key = std::env::var("YEP_API_KEY").ok().filter(|v| !v.is_empty());
        let kind = agent_kind_hint(agent_id);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _ = tokio::task::block_in_place(|| {
                handle.block_on(agent_provider_yepapi::register_yepapi_into_for_agent(
                    &mut registry,
                    &root,
                    yep_key,
                    Some(kind.as_str()),
                ))
            });
        }
        let _ = task_id;
        registry
    }
}

fn agent_kind_hint(agent_id: &AgentId) -> String {
    let id = agent_id.as_str().to_ascii_lowercase();
    if id.contains("seo") {
        "seo".into()
    } else if id.contains("research") {
        "research".into()
    } else if id.contains("cod") {
        "coding".into()
    } else {
        // Default Agent OS agents are treated as coding (YepAPI deny-by-default).
        "coding".into()
    }
}

#[async_trait]
impl InboxHandler for AgentLoopInboxHandler {
    async fn handle(
        &self,
        agent_id: &AgentId,
        envelope: &Envelope,
        _communicator: &AgentCommunicator,
    ) -> agent_registry::RegistryResult<HandleOutcome> {
        let task_id = match &envelope.task_id {
            Some(id) => id.clone(),
            None => {
                return Ok(HandleOutcome::Ignored);
            }
        };

        let (_task, lease) = match self.deps.tasks.acquire_lease(&task_id, agent_id.as_str()).await
        {
            Ok(pair) => pair,
            Err(err) => {
                return Ok(HandleOutcome::Retry {
                    reason: format!("lease: {err}"),
                });
            }
        };

        let instruction = Self::instruction_from_envelope(envelope);
        let tools = self.build_tools(Some(&task_id), agent_id);
        let bridge = Arc::new(ApprovalBridge::new(
            self.deps.approvals.clone(),
            self.deps.project_id.clone(),
            Some(task_id.clone()),
            self.deps.approval_poll,
            self.deps.cancel.clone(),
        ));

        let mut config = LoopConfig::new(&self.deps.workspace_root);
        config.set_mode(AgentMode::Agent);
        config.model = self.deps.model.clone();
        config.max_steps = self.deps.max_steps;
        config.terminal_approved = false;
        config.changes = ChangeTracker::new();
        config.approver = Some(bridge);
        config.record_traces = self.deps.record_traces;
        config.verify_edits = false;

        let agent = AgentLoop::new(self.deps.provider.clone(), tools, config);
        let (events, _rx) = broadcast::channel(64);
        let cancel = self.deps.cancel.clone();

        let messages = vec![
            Message::text(Role::System, "You are a specialist agent in the ORRRCSVS Agent OS."),
            Message::text(Role::User, instruction),
        ];

        let loop_result = agent.run(messages, cancel, events).await;

        match loop_result {
            Ok(outcome) => {
                if outcome.cancelled {
                    let _ = self
                        .deps
                        .tasks
                        .fail_task(
                            &task_id,
                            &lease.token,
                            json!({ "error": "cancelled", "steps": outcome.steps }),
                        )
                        .await;
                    return Ok(HandleOutcome::Failed {
                        error: "agent loop cancelled".into(),
                    });
                }
                let summary = outcome
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == Role::Assistant)
                    .map(|m| m.plain_text())
                    .unwrap_or_default();
                let result = json!({
                    "summary": summary,
                    "steps": outcome.steps,
                    "agent": agent_id.as_str(),
                    "correlation_id": envelope.correlation_id.to_string(),
                });
                match self
                    .deps
                    .tasks
                    .complete_task(&task_id, &lease.token, result.clone())
                    .await
                {
                    Ok(rec) => {
                        if rec.status != TaskLifecycleStatus::Completed {
                            return Ok(HandleOutcome::Failed {
                                error: format!(
                                    "complete_task returned non-completed status {}",
                                    rec.status.as_str()
                                ),
                            });
                        }
                        Ok(HandleOutcome::Completed { result })
                    }
                    Err(err) => Ok(HandleOutcome::Failed {
                        error: format!("complete_task failed: {err}"),
                    }),
                }
            }
            Err(err) => {
                let _ = self
                    .deps
                    .tasks
                    .fail_task(
                        &task_id,
                        &lease.token,
                        json!({ "error": err.to_string() }),
                    )
                    .await;
                Ok(HandleOutcome::Failed {
                    error: err.to_string(),
                })
            }
        }
    }
}

/// Scripted provider factory for tests / mock CLI.
pub fn mock_provider(model: impl Into<String>) -> Arc<dyn Provider> {
    Arc::new(MockProvider {
        model: model.into(),
    })
}

/// Extract a verified final user-visible string only from storage-backed task results.
pub fn verified_result_text(result: &Value) -> Option<String> {
    result
        .get("summary")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned())
        .filter(|s| !s.is_empty())
}
