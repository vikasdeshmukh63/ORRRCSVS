//! Agent inbox workers and typed Agent-to-Agent communication protocol (Sections 4 & 5).

use std::sync::Arc;
use std::time::Duration;

use agent_queue::{
    Envelope, MessageBroker, MessagePriority, MessageType, QueueName, SqliteBroker,
};
use agent_storage::{
    ActorId, AgentId, AgentLifecycleState, ApprovalId, ConversationId, CorrelationId, ProjectId,
    TaskId, now_unix_ms,
};
use agent_tasks::{CreateTaskRequest, TaskManager, TaskPriority};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use crate::error::{RegistryError, RegistryResult};
use crate::registry::AgentRegistry;

/// Outcome produced by an inbox message handler.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HandleOutcome {
    /// Message processed successfully; worker will ack+complete.
    Completed { result: Value },
    /// Soft failure; worker will nack for retry.
    Retry { reason: String },
    /// Permanent failure; worker will nack until DLQ.
    Failed { error: String },
    /// Handler deliberately ignored the message (still ack+complete).
    Ignored,
}

/// Pluggable handler invoked for each delivered inbox message.
#[async_trait]
pub trait InboxHandler: Send + Sync {
    async fn handle(
        &self,
        agent_id: &AgentId,
        envelope: &Envelope,
        communicator: &AgentCommunicator,
    ) -> RegistryResult<HandleOutcome>;
}

/// Scripted handler used by integration tests and deterministic orchestrations.
pub struct ScriptedInboxHandler<F>
where
    F: Fn(&AgentId, &Envelope) -> HandleOutcome + Send + Sync,
{
    inner: F,
}

impl<F> ScriptedInboxHandler<F>
where
    F: Fn(&AgentId, &Envelope) -> HandleOutcome + Send + Sync,
{
    pub fn new(inner: F) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl<F> InboxHandler for ScriptedInboxHandler<F>
where
    F: Fn(&AgentId, &Envelope) -> HandleOutcome + Send + Sync,
{
    async fn handle(
        &self,
        agent_id: &AgentId,
        envelope: &Envelope,
        _communicator: &AgentCommunicator,
    ) -> RegistryResult<HandleOutcome> {
        Ok((self.inner)(agent_id, envelope))
    }
}

/// Typed Agent-to-Agent communication helpers over the persistent message broker.
#[derive(Clone)]
pub struct AgentCommunicator {
    broker: SqliteBroker,
    tasks: TaskManager,
    registry: AgentRegistry,
    max_delegation_depth: u8,
}

impl AgentCommunicator {
    pub fn new(broker: SqliteBroker, tasks: TaskManager, registry: AgentRegistry) -> Self {
        Self {
            broker,
            tasks,
            registry,
            max_delegation_depth: 4,
        }
    }

    pub fn with_max_delegation_depth(mut self, depth: u8) -> Self {
        self.max_delegation_depth = depth.max(1);
        self
    }

    pub fn broker(&self) -> &SqliteBroker {
        &self.broker
    }

    pub fn tasks(&self) -> &TaskManager {
        &self.tasks
    }

    pub fn registry(&self) -> &AgentRegistry {
        &self.registry
    }

    /// Sends an AGENT_MESSAGE into another agent's private inbox.
    pub async fn send_message(
        &self,
        from: &AgentId,
        to: &AgentId,
        content: impl Into<String>,
        correlation_id: Option<CorrelationId>,
        causation: Option<&Envelope>,
    ) -> RegistryResult<Envelope> {
        let payload = json!({ "content": content.into() });
        let env = if let Some(parent) = causation {
            parent.derive_followup(
                QueueName::AgentInbox(to.as_str().to_owned()),
                ActorId::Agent(from.as_str().to_owned()),
                ActorId::Agent(to.as_str().to_owned()),
                MessageType::AgentMessage,
                payload,
            )
        } else {
            let mut env = Envelope::new(
                QueueName::AgentInbox(to.as_str().to_owned()),
                ActorId::Agent(from.as_str().to_owned()),
                ActorId::Agent(to.as_str().to_owned()),
                MessageType::AgentMessage,
                payload,
            );
            if let Some(cid) = correlation_id {
                env.correlation_id = cid;
            }
            env
        };
        self.broker.route_and_publish(env.clone()).await?;
        Ok(env)
    }

    /// Creates a child task and publishes TASK_ASSIGNED to the target agent.
    pub async fn delegate_task(
        &self,
        from: &AgentId,
        to: &AgentId,
        project_id: &ProjectId,
        parent_task: &TaskId,
        title: impl Into<String>,
        instruction: impl Into<String>,
        parent_envelope: Option<&Envelope>,
    ) -> RegistryResult<(agent_tasks::TaskRecord, Envelope)> {
        let parent = self
            .tasks
            .get_task(parent_task)
            .await?
            .ok_or_else(|| {
                RegistryError::Invalid(format!("parent task `{parent_task}` not found"))
            })?;
        let next_depth = parent.delegation_depth.saturating_add(1);
        if next_depth > self.max_delegation_depth {
            return Err(RegistryError::Invalid(format!(
                "delegation depth {next_depth} exceeds max {}",
                self.max_delegation_depth
            )));
        }

        let title = title.into();
        let instruction = instruction.into();
        let child = self
            .tasks
            .create_task(
                CreateTaskRequest::new(project_id.clone(), title.clone())
                    .with_description(instruction.clone())
                    .with_parent(parent_task.clone())
                    .with_agent(to.clone())
                    .with_depends_on(Vec::new())
                    .with_delegation_depth(next_depth)
                    .with_plan(json!({
                        "delegated_by": from.as_str(),
                        "instruction": instruction,
                    })),
            )
            .await?;

        let payload = json!({
            "title": title,
            "instruction": instruction,
            "requested_role": null,
        });
        let mut env = if let Some(parent_env) = parent_envelope {
            parent_env.derive_followup(
                QueueName::AgentInbox(to.as_str().to_owned()),
                ActorId::Agent(from.as_str().to_owned()),
                ActorId::Agent(to.as_str().to_owned()),
                MessageType::TaskAssigned,
                payload,
            )
        } else {
            Envelope::new(
                QueueName::AgentInbox(to.as_str().to_owned()),
                ActorId::Agent(from.as_str().to_owned()),
                ActorId::Agent(to.as_str().to_owned()),
                MessageType::TaskAssigned,
                payload,
            )
        };
        env.task_id = Some(child.id.clone());
        env.project_id = Some(project_id.clone());
        env.delegation_depth = next_depth;
        if !env.ancestor_agents.iter().any(|a| a == from.as_str()) {
            env.ancestor_agents.push(from.as_str().to_owned());
        }

        self.broker.route_and_publish(env.clone()).await?;
        self.registry
            .transition(to, AgentLifecycleState::Assigned)
            .await
            .ok();
        self.registry
            .set_current_task(to, Some(child.id.as_str()))
            .await?;
        Ok((child, env))
    }

    /// Persists an approval request and enqueues APPROVAL_REQUEST for the operator.
    pub async fn request_approval(
        &self,
        from: &AgentId,
        project_id: &ProjectId,
        task_id: Option<&TaskId>,
        requested_action: impl Into<String>,
        target_resource: impl Into<String>,
        reason: impl Into<String>,
        potential_impact: impl Into<String>,
        parent_envelope: Option<&Envelope>,
    ) -> RegistryResult<(ApprovalId, Envelope)> {
        let approval_id = ApprovalId::new();
        let requested_action = requested_action.into();
        let target_resource = target_resource.into();
        let reason = reason.into();
        let potential_impact = potential_impact.into();
        let now = now_unix_ms();
        let task_id_owned = task_id.map(|t| t.as_str().to_owned());
        let project = project_id.as_str().to_owned();
        let agent = from.as_str().to_owned();
        let aid = approval_id.as_str().to_owned();
        let action = requested_action.clone();
        let target = target_resource.clone();
        let why = reason.clone();
        let impact = potential_impact.clone();

        self.registry
            .storage()
            .write_tx_err(move |tx| -> RegistryResult<()> {
                tx.execute(
                    "INSERT INTO approvals (
                        id, project_id, task_id, requesting_agent_id, requested_action,
                        action_category, target_resource, reason, potential_impact,
                        status, created_at_ms
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', ?10)",
                    rusqlite::params![
                        aid,
                        project,
                        task_id_owned,
                        agent,
                        action,
                        "agent_request",
                        target,
                        why,
                        impact,
                        now,
                    ],
                )?;
                Ok(())
            })
            .await?;

        if let Some(task_id) = task_id {
            let _ = self
                .tasks
                .transition(task_id, agent_storage::TaskLifecycleStatus::WaitingForApproval)
                .await;
        }

        let payload = json!({
            "approval_id": approval_id.as_str(),
            "requested_action": requested_action,
            "target_resource": target_resource,
            "reason": reason,
            "potential_impact": potential_impact,
        });
        let mut env = if let Some(parent) = parent_envelope {
            parent.derive_followup(
                QueueName::Approval,
                ActorId::Agent(from.as_str().to_owned()),
                ActorId::User("operator".into()),
                MessageType::ApprovalRequest,
                payload,
            )
        } else {
            Envelope::new(
                QueueName::Approval,
                ActorId::Agent(from.as_str().to_owned()),
                ActorId::User("operator".into()),
                MessageType::ApprovalRequest,
                payload,
            )
        };
        env.project_id = Some(project_id.clone());
        env.task_id = task_id.cloned();
        env.priority = MessagePriority::High;
        self.broker.publish(env.clone()).await?;
        Ok((approval_id, env))
    }

    /// Publishes TASK_ASSIGNED from the orchestrator into an agent inbox.
    pub async fn assign_task_to_agent(
        &self,
        agent_id: &AgentId,
        task: &agent_tasks::TaskRecord,
        instruction: impl Into<String>,
        conversation_id: Option<ConversationId>,
        correlation_id: Option<CorrelationId>,
    ) -> RegistryResult<Envelope> {
        let instruction = instruction.into();
        let mut env = Envelope::new(
            QueueName::AgentInbox(agent_id.as_str().to_owned()),
            ActorId::Orchestrator,
            ActorId::Agent(agent_id.as_str().to_owned()),
            MessageType::TaskAssigned,
            json!({
                "title": task.title,
                "instruction": instruction,
            }),
        );
        env.project_id = Some(task.project_id.clone());
        env.task_id = Some(task.id.clone());
        env.conversation_id = conversation_id;
        if let Some(cid) = correlation_id {
            env.correlation_id = cid;
        }
        env.priority = match task.priority {
            TaskPriority::Low => MessagePriority::Low,
            TaskPriority::Normal => MessagePriority::Normal,
            TaskPriority::High => MessagePriority::High,
            TaskPriority::Urgent => MessagePriority::Urgent,
        };

        self.tasks.assign_agent(&task.id, agent_id).await?;
        self.broker.route_and_publish(env.clone()).await?;
        self.registry
            .start_agent(agent_id)
            .await
            .ok();
        let _ = self
            .registry
            .transition(agent_id, AgentLifecycleState::Assigned)
            .await;
        self.registry
            .set_current_task(agent_id, Some(task.id.as_str()))
            .await?;
        Ok(env)
    }
}

/// Polls one agent's inbox, dispatches to an `InboxHandler`, and maintains heartbeats.
pub struct AgentInboxWorker {
    agent_id: AgentId,
    communicator: AgentCommunicator,
    handler: Arc<dyn InboxHandler>,
    visibility: Duration,
    idle_sleep: Duration,
}

impl AgentInboxWorker {
    pub fn new(
        agent_id: AgentId,
        communicator: AgentCommunicator,
        handler: Arc<dyn InboxHandler>,
    ) -> Self {
        Self {
            agent_id,
            communicator,
            handler,
            visibility: Duration::from_secs(30),
            idle_sleep: Duration::from_millis(25),
        }
    }

    pub fn with_visibility(mut self, visibility: Duration) -> Self {
        self.visibility = visibility;
        self
    }

    /// Runs until `cancel` becomes true. Returns the number of messages completed.
    pub async fn run_until_cancelled(
        &self,
        mut cancel: watch::Receiver<bool>,
    ) -> RegistryResult<usize> {
        let consumer_id = format!("agent-worker-{}-{}", self.agent_id, Uuid::new_v4().simple());
        let inbox = QueueName::AgentInbox(self.agent_id.as_str().to_owned());
        let mut completed = 0usize;

        self.communicator.registry.start_agent(&self.agent_id).await?;
        self.communicator.registry.heartbeat(&self.agent_id).await?;

        loop {
            if *cancel.borrow() {
                break;
            }

            let leased = self
                .communicator
                .broker
                .poll(&inbox, &consumer_id, self.visibility)
                .await?;

            let Some(msg) = leased else {
                self.communicator.registry.heartbeat(&self.agent_id).await?;
                tokio::select! {
                    _ = cancel.changed() => {
                        if *cancel.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(self.idle_sleep) => {}
                }
                continue;
            };

            let mid = msg.envelope.message_id.clone();
            let token = msg.lease_token.clone();
            self.communicator
                .broker
                .begin_processing(&mid, &token)
                .await?;
            let _ = self
                .communicator
                .registry
                .transition(&self.agent_id, AgentLifecycleState::Running)
                .await;
            self.communicator.registry.heartbeat(&self.agent_id).await?;

            let outcome = match self
                .handler
                .handle(&self.agent_id, &msg.envelope, &self.communicator)
                .await
            {
                Ok(o) => o,
                Err(err) => HandleOutcome::Failed {
                    error: err.to_string(),
                },
            };

            match outcome {
                HandleOutcome::Completed { .. } | HandleOutcome::Ignored => {
                    self.communicator
                        .broker
                        .ack_and_complete(&mid, &token)
                        .await?;
                    completed += 1;
                }
                HandleOutcome::Retry { reason } => {
                    self.communicator
                        .broker
                        .nack(&mid, &token, &reason, true)
                        .await?;
                }
                HandleOutcome::Failed { error } => {
                    self.communicator
                        .broker
                        .nack(&mid, &token, &error, false)
                        .await?;
                }
            }

            // RUNNING cannot jump directly to IDLE; COMPLETED -> IDLE is the valid path.
            let _ = self
                .communicator
                .registry
                .transition(&self.agent_id, AgentLifecycleState::Completed)
                .await;
            let _ = self
                .communicator
                .registry
                .transition(&self.agent_id, AgentLifecycleState::Idle)
                .await;
            self.communicator
                .registry
                .set_current_task(&self.agent_id, None)
                .await?;
            self.communicator.registry.heartbeat(&self.agent_id).await?;
        }

        Ok(completed)
    }
}
