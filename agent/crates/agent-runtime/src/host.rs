//! `AgentOsHost` — production lifecycle for Agent OS runtime integration.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_approval::{ApprovalDecision, ApprovalService};
use agent_bus::EventBus;
use agent_command_center::{CommandCenterContext, CommandCenterService, CommandCenterSnapshot};
use agent_core::{ExecutionId, Provider};
use agent_orch::{
    ExecutionStrategy, OrchestrationReport, OrchestratorConfig, OrchestratorService, SubTask,
};
use agent_queue::{MessageBroker, SqliteBroker};
use agent_recovery::{RecoveryContext, StartupRecoveryManager, StartupRecoveryReport, ToolIntentLog};
use agent_registry::{AgentRegistry, InboxHandler};
use agent_storage::{
    AgentStorage, ApprovalId, CorrelationId, ProjectId, TaskId, TaskLifecycleStatus, now_unix_ms,
};
use agent_tasks::{TaskManager, TaskRecord};
use agent_workflow::WorkflowEngine;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::approvals::{default_policy, resolve_approval};
use crate::config::{AgentOsConfig, RecoveryReportView};
use crate::error::{RuntimeError, RuntimeResult};
use crate::handler::{AgentLoopInboxHandler, HandlerDeps, mock_provider, verified_result_text};
use crate::trace::TraceBridge;

/// Live handles owned by a booted host.
struct Running {
    storage: AgentStorage,
    project_id: ProjectId,
    bus: EventBus,
    broker: SqliteBroker,
    tasks: TaskManager,
    approvals: ApprovalService,
    intents: ToolIntentLog,
    orchestrator: OrchestratorService,
    last_recovery: StartupRecoveryReport,
    strategy: ExecutionStrategy,
    cancel_tx: watch::Sender<bool>,
    relay_handle: JoinHandle<()>,
    maintenance_handle: JoinHandle<()>,
    trace_handle: JoinHandle<()>,
    worker_handles: Vec<JoinHandle<agent_registry::RegistryResult<usize>>>,
    traces: TraceBridge,
    command_center: CommandCenterService,
}

/// Production Agent OS host composing Phases 1–10 into one bootable process facade.
pub struct AgentOsHost {
    config: AgentOsConfig,
    running: Option<Running>,
}

/// Result of submitting and driving a user task to a verified terminal state.
#[derive(Clone, Debug)]
pub struct SubmitReport {
    pub root_task_id: TaskId,
    pub correlation_id: CorrelationId,
    pub orchestration: OrchestrationReport,
    pub verified_summary: Option<String>,
    pub succeeded: bool,
}

impl AgentOsHost {
    pub fn new(config: AgentOsConfig) -> Self {
        Self {
            config,
            running: None,
        }
    }

    pub fn config(&self) -> &AgentOsConfig {
        &self.config
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    pub fn workspace_root(&self) -> &PathBuf {
        &self.config.workspace_root
    }

    /// Open storage, run startup recovery, start relays/workers.
    pub async fn boot(&mut self) -> RuntimeResult<RecoveryReportView> {
        if self.running.is_some() {
            return Err(RuntimeError::AlreadyRunning);
        }

        std::fs::create_dir_all(&self.config.workspace_root).map_err(|e| {
            RuntimeError::Invalid(format!("create workspace: {e}"))
        })?;

        let storage = AgentStorage::open_workspace(&self.config.workspace_root)?;
        let (_user_id, project_id) = storage.ensure_workspace_project(
            &self.config.workspace_root,
            self.config.project_name.as_deref(),
        )?;

        let bus = EventBus::new(storage.clone());
        let broker = SqliteBroker::with_defaults(storage.clone(), Some(bus.clone()));
        let tasks = TaskManager::new(storage.clone(), Some(bus.clone()));
        let registry = AgentRegistry::new(storage.clone(), Some(bus.clone()));
        let workflows = WorkflowEngine::new(storage.clone(), Some(bus.clone()));
        let approvals = ApprovalService::new(storage.clone(), Some(bus.clone()))
            .with_policy(default_policy(&self.config.workspace_root));
        let intents = ToolIntentLog::new(storage.clone());

        let recovery = StartupRecoveryManager::new(
            RecoveryContext::storage_only(storage.clone())
                .with_bus(bus.clone())
                .with_broker(broker.clone())
                .with_tasks(tasks.clone())
                .with_registry(registry.clone())
                .with_workflows(workflows.clone()),
        );
        let last_recovery = recovery.run_startup_recovery().await?;

        let mut orch_config = OrchestratorConfig::new(project_id.clone())
            .with_strategy(self.config.strategy);
        orch_config.max_parallel = self.config.max_parallel;
        orch_config.worker_visibility = self.config.worker_visibility;
        orch_config.poll_idle = self.config.poll_idle;

        let orchestrator = OrchestratorService::new(
            storage.clone(),
            registry.clone(),
            tasks.clone(),
            broker.clone(),
            Some(bus.clone()),
            orch_config,
        );

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let relay_handle = bus.spawn_relay(self.config.outbox_poll, cancel_rx.clone());

        let maintenance_broker = broker.clone();
        let maintenance_tasks = tasks.clone();
        let maintenance_project = project_id.clone();
        let mut maintenance_cancel = cancel_rx.clone();
        let maintenance_handle = tokio::spawn(async move {
            loop {
                if *maintenance_cancel.borrow() {
                    break;
                }
                let _ = maintenance_broker.maintenance_tick(now_unix_ms()).await;
                let _ = maintenance_tasks.reclaim_expired_leases(None).await;
                let _ = maintenance_tasks.resolve_ready(&maintenance_project).await;
                tokio::select! {
                    _ = maintenance_cancel.changed() => {
                        if *maintenance_cancel.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        });

        let traces = TraceBridge::new(&self.config.workspace_root, ExecutionId::new());
        traces.append_event("host.boot", format!("project={}", project_id.as_str()));
        let trace_handle = traces.spawn(bus.clone(), cancel_rx.clone());

        let provider: Arc<dyn Provider> = mock_provider(self.config.model.clone());

        let handler: Arc<dyn InboxHandler> = Arc::new(AgentLoopInboxHandler::new(HandlerDeps {
            workspace_root: self.config.workspace_root.clone(),
            project_id: project_id.clone(),
            tasks: tasks.clone(),
            intents: intents.clone(),
            approvals: approvals.clone(),
            backends: self.config.tools.clone(),
            provider,
            model: self.config.model.clone(),
            max_steps: self.config.max_steps,
            record_traces: self.config.record_traces,
            approval_poll: self.config.approval_poll,
            cancel: cancel_rx.clone(),
        }));

        let agents = orchestrator.ensure_role_agents().await?;
        let agent_ids: Vec<_> = agents.values().cloned().collect();
        let worker_handles =
            orchestrator.spawn_workers_for(&agent_ids, handler, cancel_rx.clone());

        let cc_ctx = CommandCenterContext::new(storage.clone())
            .with_broker(broker.clone())
            .with_tasks(tasks.clone())
            .with_registry(registry.clone())
            .with_workflows(workflows.clone())
            .with_approvals(approvals.clone());
        let command_center = CommandCenterService::new(cc_ctx);

        let view = recovery_view(&last_recovery, Some(project_id.clone()));
        self.running = Some(Running {
            storage,
            project_id,
            bus,
            broker,
            tasks,
            approvals,
            intents,
            orchestrator,
            last_recovery,
            strategy: self.config.strategy,
            cancel_tx,
            relay_handle,
            maintenance_handle,
            trace_handle,
            worker_handles,
            traces,
            command_center,
        });
        Ok(view)
    }

    /// Stop workers and relays. Idempotent.
    pub async fn shutdown(&mut self) -> RuntimeResult<()> {
        let Some(mut running) = self.running.take() else {
            return Ok(());
        };
        let _ = running.cancel_tx.send(true);
        let _ = running.relay_handle.await;
        let _ = running.maintenance_handle.await;
        let _ = running.trace_handle.await;
        for handle in running.worker_handles.drain(..) {
            let _ = handle.await;
        }
        running.traces.append_event("host.shutdown", "ok");
        Ok(())
    }

    pub fn recovery_report(&self) -> RuntimeResult<RecoveryReportView> {
        let running = self.running.as_ref().ok_or(RuntimeError::NotRunning)?;
        Ok(recovery_view(
            &running.last_recovery,
            Some(running.project_id.clone()),
        ))
    }

    pub fn project_id(&self) -> RuntimeResult<ProjectId> {
        Ok(self
            .running
            .as_ref()
            .ok_or(RuntimeError::NotRunning)?
            .project_id
            .clone())
    }

    pub fn storage(&self) -> RuntimeResult<&AgentStorage> {
        Ok(&self.running.as_ref().ok_or(RuntimeError::NotRunning)?.storage)
    }

    pub fn tasks(&self) -> RuntimeResult<&TaskManager> {
        Ok(&self.running.as_ref().ok_or(RuntimeError::NotRunning)?.tasks)
    }

    pub fn approvals(&self) -> RuntimeResult<&ApprovalService> {
        Ok(&self
            .running
            .as_ref()
            .ok_or(RuntimeError::NotRunning)?
            .approvals)
    }

    pub fn intents(&self) -> RuntimeResult<&ToolIntentLog> {
        Ok(&self.running.as_ref().ok_or(RuntimeError::NotRunning)?.intents)
    }

    pub fn broker(&self) -> RuntimeResult<&SqliteBroker> {
        Ok(&self.running.as_ref().ok_or(RuntimeError::NotRunning)?.broker)
    }

    pub fn orchestrator(&self) -> RuntimeResult<&OrchestratorService> {
        Ok(&self
            .running
            .as_ref()
            .ok_or(RuntimeError::NotRunning)?
            .orchestrator)
    }

    pub fn traces(&self) -> RuntimeResult<&TraceBridge> {
        Ok(&self.running.as_ref().ok_or(RuntimeError::NotRunning)?.traces)
    }

    pub fn bus(&self) -> RuntimeResult<&EventBus> {
        Ok(&self.running.as_ref().ok_or(RuntimeError::NotRunning)?.bus)
    }

    pub async fn command_center_snapshot(&self) -> RuntimeResult<CommandCenterSnapshot> {
        let running = self.running.as_ref().ok_or(RuntimeError::NotRunning)?;
        running
            .command_center
            .snapshot(&running.project_id)
            .await
            .map_err(|e| RuntimeError::Invalid(e.to_string()))
    }

    pub async fn resolve_approval(
        &self,
        id: &ApprovalId,
        decision: ApprovalDecision,
        note: Option<String>,
    ) -> RuntimeResult<agent_approval::ApprovalRecord> {
        let running = self.running.as_ref().ok_or(RuntimeError::NotRunning)?;
        resolve_approval(&running.approvals, id, decision, note).await
    }

    pub async fn cancel_task(&self, task_id: &TaskId, reason: &str) -> RuntimeResult<()> {
        let running = self.running.as_ref().ok_or(RuntimeError::NotRunning)?;
        running.tasks.cancel_task(task_id, reason).await?;
        running
            .traces
            .append_event("task.cancelled", format!("{task_id}: {reason}"));
        Ok(())
    }

    /// Pause = transition Running/Ready → Blocked.
    pub async fn pause_task(&self, task_id: &TaskId) -> RuntimeResult<()> {
        let running = self.running.as_ref().ok_or(RuntimeError::NotRunning)?;
        let rec = running
            .tasks
            .get_task(task_id)
            .await?
            .ok_or_else(|| RuntimeError::Invalid(format!("task {task_id} missing")))?;
        if rec.status == TaskLifecycleStatus::Running || rec.status == TaskLifecycleStatus::Ready {
            running
                .tasks
                .transition(task_id, TaskLifecycleStatus::Blocked)
                .await?;
        }
        running
            .traces
            .append_event("task.paused", task_id.to_string());
        Ok(())
    }

    /// Resume = Blocked/WaitingForApproval → Ready (+ resolve_ready).
    pub async fn resume_task(&self, task_id: &TaskId) -> RuntimeResult<()> {
        let running = self.running.as_ref().ok_or(RuntimeError::NotRunning)?;
        let rec = running
            .tasks
            .get_task(task_id)
            .await?
            .ok_or_else(|| RuntimeError::Invalid(format!("task {task_id} missing")))?;
        if rec.status == TaskLifecycleStatus::Blocked
            || rec.status == TaskLifecycleStatus::WaitingForApproval
        {
            running
                .tasks
                .transition(task_id, TaskLifecycleStatus::Ready)
                .await?;
        }
        running.tasks.resolve_ready(&running.project_id).await?;
        running
            .traces
            .append_event("task.resumed", task_id.to_string());
        Ok(())
    }

    /// Submit a multi-agent plan and drive it until children terminate (or timeout).
    pub async fn submit_user_task(
        &self,
        goal: &str,
        plan: Vec<SubTask>,
        timeout: Duration,
    ) -> RuntimeResult<SubmitReport> {
        let running = self.running.as_ref().ok_or(RuntimeError::NotRunning)?;
        let (root_id, correlation, id_map) =
            running.orchestrator.submit_plan(goal, &plan).await?;
        running.traces.set_correlation(correlation.clone()).await;
        running.traces.append_event(
            "task.submitted",
            format!("root={} corr={}", root_id, correlation),
        );

        let deadline = now_unix_ms() + timeout.as_millis() as i64;
        let cancel = running.cancel_tx.subscribe();

        loop {
            if *cancel.borrow() {
                break;
            }
            running.tasks.resolve_ready(&running.project_id).await?;
            running
                .orchestrator
                .dispatch_ready(&root_id, &id_map, &plan, &correlation)
                .await?;

            let child_tasks = load_children(&running.tasks, &id_map).await?;
            if !child_tasks.is_empty() && child_tasks.iter().all(|t| t.status.is_terminal()) {
                let all_completed = child_tasks
                    .iter()
                    .all(|t| t.status == TaskLifecycleStatus::Completed);
                if all_completed {
                    let _ = running
                        .tasks
                        .transition(&root_id, TaskLifecycleStatus::Completed)
                        .await;
                } else {
                    let _ = running
                        .tasks
                        .transition(&root_id, TaskLifecycleStatus::Failed)
                        .await;
                }

                let verified_summary = verified_summary_from_tasks(&child_tasks);
                let root = running
                    .tasks
                    .get_task(&root_id)
                    .await?
                    .ok_or_else(|| RuntimeError::Invalid("root task missing".into()))?;
                let succeeded = all_completed
                    && root.status == TaskLifecycleStatus::Completed
                    && verified_summary.is_some();

                running.traces.append_event(
                    if succeeded {
                        "task.completed"
                    } else {
                        "task.failed"
                    },
                    format!("root={root_id}"),
                );

                return Ok(SubmitReport {
                    root_task_id: root_id.clone(),
                    correlation_id: correlation.clone(),
                    orchestration: OrchestrationReport {
                        root_task_id: root_id,
                        strategy: running.strategy,
                        tasks: child_tasks,
                        succeeded,
                        correlation_id: correlation.to_string(),
                    },
                    verified_summary,
                    succeeded,
                });
            }
            if now_unix_ms() > deadline {
                break;
            }
            tokio::time::sleep(self.config.poll_idle).await;
        }

        let child_tasks = load_children(&running.tasks, &id_map).await?;
        let _ = running
            .tasks
            .transition(&root_id, TaskLifecycleStatus::Failed)
            .await;
        Ok(SubmitReport {
            root_task_id: root_id.clone(),
            correlation_id: correlation.clone(),
            orchestration: OrchestrationReport {
                root_task_id: root_id,
                strategy: running.strategy,
                tasks: child_tasks,
                succeeded: false,
                correlation_id: correlation.to_string(),
            },
            verified_summary: None,
            succeeded: false,
        })
    }
}

async fn load_children(
    tasks: &TaskManager,
    id_map: &std::collections::HashMap<String, TaskId>,
) -> RuntimeResult<Vec<TaskRecord>> {
    let mut out = Vec::new();
    for id in id_map.values() {
        if let Some(rec) = tasks.get_task(id).await? {
            out.push(rec);
        }
    }
    Ok(out)
}

fn recovery_view(report: &StartupRecoveryReport, project_id: Option<ProjectId>) -> RecoveryReportView {
    let drained = report
        .steps
        .iter()
        .find(|s| s.step == "drain_outbox")
        .and_then(|s| s.counts.get("drained").and_then(|v| v.as_u64()))
        .unwrap_or(0) as usize;
    RecoveryReportView {
        all_ok: report.all_ok(),
        drained_outbox: drained,
        ambiguous_tool_execution_ids: report.ambiguous_tool_execution_ids.clone(),
        approval_ids: report.approval_ids.clone(),
        recovered_workflow_execution_ids: report.recovered_workflow_execution_ids.clone(),
        elapsed_ms: report.elapsed_ms,
        project_id,
    }
}

fn verified_summary_from_tasks(tasks: &[TaskRecord]) -> Option<String> {
    let mut parts = Vec::new();
    for task in tasks {
        if task.status != TaskLifecycleStatus::Completed {
            return None;
        }
        let summary = task
            .result
            .as_ref()
            .and_then(verified_result_text)
            .or_else(|| task.result.as_ref().map(|v| v.to_string()))?;
        parts.push(format!("{}: {summary}", task.title));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}
