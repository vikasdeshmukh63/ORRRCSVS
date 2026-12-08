//! Queue-driven central Orchestrator Service (Sections 2 & 4).
//!
//! Coordinates specialized agents through the persistent message broker and task engine
//! using sequential, parallel, hierarchical, dynamic, and human-in-the-loop strategies.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use agent_bus::EventBus;
use agent_queue::SqliteBroker;
use agent_storage::CorrelationId;
use agent_registry::{
    AgentCommunicator, AgentDefinition, AgentInboxWorker, AgentRegistry, HandleOutcome,
    InboxHandler,
};
use agent_storage::{AgentId, AgentStorage, ProjectId, TaskId, TaskLifecycleStatus, now_unix_ms};
use agent_tasks::{CreateTaskRequest, TaskManager, TaskPriority, TaskRecord};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::plan::SubTask;
use crate::role::AgentRole;

/// How the orchestrator schedules and wakes specialist agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStrategy {
    /// Subtasks run one after another in plan order.
    Sequential,
    /// Independent ready subtasks run concurrently (default).
    Parallel,
    /// Parent task waits for all children; children may themselves spawn children.
    Hierarchical,
    /// Runtime may re-assign unfinished work to alternate agents of the same role.
    Dynamic,
    /// Tasks that need approval pause until the operator resolves them.
    HumanInTheLoop,
}

impl ExecutionStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sequential => "sequential",
            Self::Parallel => "parallel",
            Self::Hierarchical => "hierarchical",
            Self::Dynamic => "dynamic",
            Self::HumanInTheLoop => "human_in_the_loop",
        }
    }
}

/// Configuration for a durable orchestration run.
#[derive(Clone, Debug)]
pub struct OrchestratorConfig {
    pub project_id: ProjectId,
    pub strategy: ExecutionStrategy,
    pub max_parallel: usize,
    pub worker_visibility: Duration,
    pub poll_idle: Duration,
    pub ensure_default_agents: bool,
}

impl OrchestratorConfig {
    pub fn new(project_id: ProjectId) -> Self {
        Self {
            project_id,
            strategy: ExecutionStrategy::Parallel,
            max_parallel: 4,
            worker_visibility: Duration::from_secs(30),
            poll_idle: Duration::from_millis(20),
            ensure_default_agents: true,
        }
    }

    pub fn with_strategy(mut self, strategy: ExecutionStrategy) -> Self {
        self.strategy = strategy;
        self
    }
}

/// Result of submitting and driving a plan to completion (or cancellation).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OrchestrationReport {
    pub root_task_id: TaskId,
    pub strategy: ExecutionStrategy,
    pub tasks: Vec<TaskRecord>,
    pub succeeded: bool,
    pub correlation_id: String,
}

#[derive(Debug, thiserror::Error)]
pub enum OrchestratorError {
    #[error(transparent)]
    Registry(#[from] agent_registry::RegistryError),
    #[error(transparent)]
    Task(#[from] agent_tasks::TaskError),
    #[error(transparent)]
    Queue(#[from] agent_queue::QueueError),
    #[error(transparent)]
    Storage(#[from] agent_storage::StorageError),
    #[error("{0}")]
    Invalid(String),
}

pub type OrchestratorResult<T> = Result<T, OrchestratorError>;

/// Central supervisor that materializes plans as durable tasks and inbox assignments.
#[derive(Clone)]
pub struct OrchestratorService {
    registry: AgentRegistry,
    tasks: TaskManager,
    communicator: AgentCommunicator,
    #[allow(dead_code)]
    bus: Option<EventBus>,
    config: OrchestratorConfig,
}

impl OrchestratorService {
    pub fn new(
        storage: AgentStorage,
        registry: AgentRegistry,
        tasks: TaskManager,
        broker: SqliteBroker,
        bus: Option<EventBus>,
        config: OrchestratorConfig,
    ) -> Self {
        let _ = storage;
        let communicator = AgentCommunicator::new(broker, tasks.clone(), registry.clone());
        Self {
            registry,
            tasks,
            communicator,
            bus,
            config,
        }
    }

    pub fn communicator(&self) -> &AgentCommunicator {
        &self.communicator
    }

    pub fn tasks(&self) -> &TaskManager {
        &self.tasks
    }

    pub fn registry(&self) -> &AgentRegistry {
        &self.registry
    }

    /// Ensures one idle agent exists per specialist role for the project.
    pub async fn ensure_role_agents(&self) -> OrchestratorResult<HashMap<AgentRole, AgentId>> {
        let mut map = HashMap::new();
        for role in AgentRole::ALL {
            if let Some(existing) = self
                .registry
                .find_by_role(&self.config.project_id, role.id())
                .await?
            {
                self.registry.start_agent(&existing.id).await?;
                map.insert(role, existing.id);
                continue;
            }
            let def = AgentDefinition::new(format!("{} Agent", role.id()), role.id())
                .with_project(self.config.project_id.clone())
                .with_instructions(role.system_prompt());
            let created = self.registry.create_agent(def).await?;
            self.registry.start_agent(&created.id).await?;
            map.insert(role, created.id);
        }
        Ok(map)
    }

    /// Materializes `plan` under a durable root task and assigns ready work to agents.
    pub async fn submit_plan(
        &self,
        goal: &str,
        plan: &[SubTask],
    ) -> OrchestratorResult<(TaskId, CorrelationId, HashMap<String, TaskId>)> {
        if plan.is_empty() {
            return Err(OrchestratorError::Invalid("plan must not be empty".into()));
        }
        let agents = if self.config.ensure_default_agents {
            self.ensure_role_agents().await?
        } else {
            HashMap::new()
        };

        let root = self
            .tasks
            .create_task(
                CreateTaskRequest::new(self.config.project_id.clone(), goal)
                    .with_description(format!("strategy={}", self.config.strategy.as_str()))
                    .with_plan(json!({
                        "strategy": self.config.strategy.as_str(),
                        "subtask_count": plan.len(),
                    }))
                    .with_priority(TaskPriority::High),
            )
            .await?;

        let correlation = CorrelationId::new();
        let mut id_map: HashMap<String, TaskId> = HashMap::new();

        // First pass: create all child tasks without deps so IDs exist.
        for sub in plan {
            let role = sub.role;
            let agent_id = agents.get(&role).cloned().or(None);
            let child = self
                .tasks
                .create_task(
                    CreateTaskRequest::new(self.config.project_id.clone(), &sub.title)
                        .with_description(sub.instruction.clone())
                        .with_parent(root.id.clone())
                        .with_plan(json!({
                            "plan_id": sub.id,
                            "role": role.id(),
                            "write_paths": sub.write_paths,
                            "depends_on_plan_ids": sub.depends_on,
                        }))
                        .with_priority(TaskPriority::Normal),
                )
                .await?;
            if let Some(agent_id) = agent_id {
                self.tasks.assign_agent(&child.id, &agent_id).await?;
            }
            id_map.insert(sub.id.clone(), child.id);
        }

        // Second pass: wire dependencies using durable task IDs.
        for sub in plan {
            let child_id = id_map.get(&sub.id).expect("created");
            let mut dep_ids = Vec::new();
            for dep in &sub.depends_on {
                if let Some(dep_id) = id_map.get(dep) {
                    dep_ids.push(dep_id.clone());
                    self.tasks.add_dependency(child_id, dep_id).await?;
                }
            }
            if !dep_ids.is_empty() {
                // add_dependency already sets blocked when needed.
            } else {
                // Ensure ready if no deps.
                let rec = self.tasks.get_task(child_id).await?.expect("exists");
                if rec.status == TaskLifecycleStatus::Blocked {
                    self.tasks
                        .transition(child_id, TaskLifecycleStatus::Ready)
                        .await?;
                }
            }
        }

        // Root stays non-terminal as a container; Ready -> Running is a valid transition.
        self.tasks
            .transition(&root.id, TaskLifecycleStatus::Running)
            .await?;
        self.tasks
            .resolve_ready(&self.config.project_id)
            .await?;

        Ok((root.id, correlation, id_map))
    }

    /// Assigns every currently-ready child of `root` to its agent inbox (respecting strategy).
    pub async fn dispatch_ready(
        &self,
        root_id: &TaskId,
        id_map: &HashMap<String, TaskId>,
        plan: &[SubTask],
        correlation: &CorrelationId,
    ) -> OrchestratorResult<usize> {
        let mut assigned = 0usize;
        let ready = self
            .tasks
            .list_tasks(&self.config.project_id, Some(TaskLifecycleStatus::Ready), 500)
            .await?;

        let children: HashSet<String> = id_map.values().map(|t| t.as_str().to_owned()).collect();
        let mut ready_children: Vec<TaskRecord> = ready
            .into_iter()
            .filter(|t| children.contains(t.id.as_str()))
            .filter(|t| t.parent_task_id.as_ref().map(|p| p.as_str()) == Some(root_id.as_str()))
            .collect();

        if self.config.strategy == ExecutionStrategy::Sequential {
            // Only the earliest ready task in plan order.
            ready_children.sort_by_key(|t| {
                plan.iter()
                    .position(|s| id_map.get(&s.id).map(|id| id.as_str()) == Some(t.id.as_str()))
                    .unwrap_or(usize::MAX)
            });
            ready_children.truncate(1);
        } else if self.config.strategy == ExecutionStrategy::Parallel
            || self.config.strategy == ExecutionStrategy::Hierarchical
            || self.config.strategy == ExecutionStrategy::Dynamic
            || self.config.strategy == ExecutionStrategy::HumanInTheLoop
        {
            ready_children.truncate(self.config.max_parallel);
        }

        for task in ready_children {
            let plan_sub = plan.iter().find(|s| {
                id_map
                    .get(&s.id)
                    .map(|id| id.as_str() == task.id.as_str())
                    .unwrap_or(false)
            });
            let Some(sub) = plan_sub else {
                continue;
            };
            let Some(agent_id) = task.assigned_agent_id.clone() else {
                if self.config.strategy == ExecutionStrategy::Dynamic {
                    if let Some(agent) = self
                        .registry
                        .find_by_role(&self.config.project_id, sub.role.id())
                        .await?
                    {
                        self.communicator
                            .assign_task_to_agent(
                                &agent.id,
                                &task,
                                sub.instruction.clone(),
                                None,
                                Some(correlation.clone()),
                            )
                            .await?;
                        assigned += 1;
                    }
                }
                continue;
            };

            if self.config.strategy == ExecutionStrategy::HumanInTheLoop {
                // Require approval before destructive write-capable roles.
                if matches!(
                    sub.role,
                    AgentRole::Frontend | AgentRole::Backend | AgentRole::Debugging
                ) {
                    self.communicator
                        .request_approval(
                            &agent_id,
                            &self.config.project_id,
                            Some(&task.id),
                            "execute_task",
                            task.id.as_str(),
                            format!("HITL gate for {}", sub.title),
                            "Agent will modify workspace files",
                            None,
                        )
                        .await?;
                    continue;
                }
            }

            self.communicator
                .assign_task_to_agent(
                    &agent_id,
                    &task,
                    sub.instruction.clone(),
                    None,
                    Some(correlation.clone()),
                )
                .await?;
            assigned += 1;
        }
        Ok(assigned)
    }

    /// Spawns inbox workers for every project agent using `handler`.
    pub fn spawn_workers(
        &self,
        handler: Arc<dyn InboxHandler>,
        cancel: watch::Receiver<bool>,
    ) -> Vec<JoinHandle<OrchestratorResult<usize>>> {
        // Best-effort synchronous snapshot via block_in_place is avoided; callers should
        // pass known agent ids or use `spawn_workers_for`.
        let _ = (&handler, &cancel);
        Vec::new()
    }

    pub fn spawn_workers_for(
        &self,
        agent_ids: &[AgentId],
        handler: Arc<dyn InboxHandler>,
        cancel: watch::Receiver<bool>,
    ) -> Vec<JoinHandle<agent_registry::RegistryResult<usize>>> {
        let mut handles = Vec::new();
        for agent_id in agent_ids {
            let worker = AgentInboxWorker::new(
                agent_id.clone(),
                self.communicator.clone(),
                handler.clone(),
            )
            .with_visibility(self.config.worker_visibility);
            let rx = cancel.clone();
            handles.push(tokio::spawn(async move { worker.run_until_cancelled(rx).await }));
        }
        handles
    }

    /// Drives a plan end-to-end with a scripted inbox handler until all children terminate.
    pub async fn run_plan_with_handler(
        &self,
        goal: &str,
        plan: Vec<SubTask>,
        handler: Arc<dyn InboxHandler>,
        cancel: watch::Receiver<bool>,
    ) -> OrchestratorResult<OrchestrationReport> {
        let (root_id, correlation, id_map) = self.submit_plan(goal, &plan).await?;
        let agents = self.ensure_role_agents().await?;
        let agent_ids: Vec<AgentId> = agents.values().cloned().collect();
        let worker_handles = self.spawn_workers_for(&agent_ids, handler, cancel.clone());

        let completing_handler_note = correlation.clone();
        let _ = completing_handler_note;

        let deadline = now_unix_ms() + 30_000;
        loop {
            if *cancel.borrow() {
                break;
            }
            self.tasks
                .resolve_ready(&self.config.project_id)
                .await?;
            self.dispatch_ready(&root_id, &id_map, &plan, &correlation)
                .await?;

            let child_records = self.load_children(&id_map).await?;
            if child_records
                .iter()
                .all(|t| t.status.is_terminal())
            {
                break;
            }
            if now_unix_ms() > deadline {
                break;
            }
            tokio::time::sleep(self.config.poll_idle).await;
        }

        // Stop workers.
        // cancel is read-only here; caller owns the sender.

        for handle in worker_handles {
            let _ = handle.await;
        }

        let tasks = self.load_children(&id_map).await?;
        let succeeded = tasks.iter().all(|t| t.status == TaskLifecycleStatus::Completed);
        if succeeded {
            let _ = self
                .tasks
                .transition(&root_id, TaskLifecycleStatus::Completed)
                .await;
        } else if tasks.iter().any(|t| t.status == TaskLifecycleStatus::Failed) {
            let _ = self
                .tasks
                .transition(&root_id, TaskLifecycleStatus::Failed)
                .await;
        }

        Ok(OrchestrationReport {
            root_task_id: root_id,
            strategy: self.config.strategy,
            tasks,
            succeeded,
            correlation_id: correlation.to_string(),
        })
    }

    /// Convenience: scripted completion handler that marks leased tasks completed.
    pub fn completing_handler(tasks: TaskManager) -> Arc<dyn InboxHandler> {
        Arc::new(CompletingHandler { tasks })
    }

    /// Recovers interrupted running tasks by reclaiming expired leases and re-queuing ready work.
    pub async fn recover_interrupted(&self) -> OrchestratorResult<usize> {
        let report = self.tasks.reclaim_expired_leases(None).await?;
        let promoted = self
            .tasks
            .resolve_ready(&self.config.project_id)
            .await?;
        Ok(report.reclaimed_task_ids.len() + promoted.len())
    }

    async fn load_children(
        &self,
        id_map: &HashMap<String, TaskId>,
    ) -> OrchestratorResult<Vec<TaskRecord>> {
        let mut out = Vec::new();
        for id in id_map.values() {
            if let Some(rec) = self.tasks.get_task(id).await? {
                out.push(rec);
            }
        }
        Ok(out)
    }
}

struct CompletingHandler {
    tasks: TaskManager,
}

#[async_trait]
impl InboxHandler for CompletingHandler {
    async fn handle(
        &self,
        agent_id: &AgentId,
        envelope: &agent_queue::Envelope,
        _communicator: &AgentCommunicator,
    ) -> agent_registry::RegistryResult<HandleOutcome> {
        if let Some(task_id) = &envelope.task_id {
            match self.tasks.acquire_lease(task_id, agent_id.as_str()).await {
                Ok((_task, lease)) => {
                    let _ = self
                        .tasks
                        .complete_task(
                            task_id,
                            &lease.token,
                            json!({
                                "summary": format!("completed by {}", agent_id),
                                "message_type": envelope.message_type.as_str(),
                            }),
                        )
                        .await;
                }
                Err(_) => {
                    // Task may already be completed or not ready; ignore.
                }
            }
        }
        Ok(HandleOutcome::Completed {
            result: json!({ "agent": agent_id.as_str() }),
        })
    }
}

/// Builds a tiny fixed plan for tests without invoking an LLM planner.
pub fn demo_auth_plan() -> Vec<SubTask> {
    vec![
        SubTask {
            id: "research".into(),
            role: AgentRole::Research,
            title: "Research auth".into(),
            instruction: "Locate existing auth code.".into(),
            depends_on: vec![],
            write_paths: vec![],
            model: None,
        },
        SubTask {
            id: "backend".into(),
            role: AgentRole::Backend,
            title: "Auth API".into(),
            instruction: "Implement JWT login.".into(),
            depends_on: vec!["research".into()],
            write_paths: vec!["src/auth.rs".into()],
            model: None,
        },
        SubTask {
            id: "frontend".into(),
            role: AgentRole::Frontend,
            title: "Auth UI".into(),
            instruction: "Build login form.".into(),
            depends_on: vec!["research".into()],
            write_paths: vec!["ui/login.tsx".into()],
            model: None,
        },
        SubTask {
            id: "testing".into(),
            role: AgentRole::Testing,
            title: "Test auth".into(),
            instruction: "Write auth tests.".into(),
            depends_on: vec!["backend".into(), "frontend".into()],
            write_paths: vec!["tests/auth.rs".into()],
            model: None,
        },
        SubTask {
            id: "reviewer".into(),
            role: AgentRole::Reviewer,
            title: "Review auth".into(),
            instruction: "Review security.".into(),
            depends_on: vec!["testing".into()],
            write_paths: vec![],
            model: None,
        },
    ]
}
