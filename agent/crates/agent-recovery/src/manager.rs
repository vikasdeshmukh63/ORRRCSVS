//! Orchestrates the 7-step startup crash recovery sequence.

use std::str::FromStr;

use agent_bus::EventBus;
use agent_queue::{MessageBroker, SqliteBroker};
use agent_registry::AgentRegistry;
use agent_storage::{AgentStorage, ProjectId, TaskId, TaskLifecycleStatus, now_unix_ms};
use agent_tasks::TaskManager;
use agent_workflow::WorkflowEngine;
use rusqlite::params;
use serde_json::json;
use uuid::Uuid;

use crate::error::{RecoveryError, RecoveryResult};
use crate::protocol::{
    AmbiguousResolution, RecoveryStep, StartupRecoveryReport, StepReport,
};
use crate::tools::{ToolExecStatus, ToolIntentLog, load_tool_exec_tx};

/// Optional subsystem handles wired into startup recovery.
#[derive(Clone)]
pub struct RecoveryContext {
    pub storage: AgentStorage,
    pub bus: Option<EventBus>,
    pub broker: Option<SqliteBroker>,
    pub tasks: Option<TaskManager>,
    pub registry: Option<AgentRegistry>,
    pub workflows: Option<WorkflowEngine>,
}

impl RecoveryContext {
    pub fn storage_only(storage: AgentStorage) -> Self {
        Self {
            storage,
            bus: None,
            broker: None,
            tasks: None,
            registry: None,
            workflows: None,
        }
    }

    pub fn with_bus(mut self, bus: EventBus) -> Self {
        self.bus = Some(bus);
        self
    }

    pub fn with_broker(mut self, broker: SqliteBroker) -> Self {
        self.broker = Some(broker);
        self
    }

    pub fn with_tasks(mut self, tasks: TaskManager) -> Self {
        self.tasks = Some(tasks);
        self
    }

    pub fn with_registry(mut self, registry: AgentRegistry) -> Self {
        self.registry = Some(registry);
        self
    }

    pub fn with_workflows(mut self, workflows: WorkflowEngine) -> Self {
        self.workflows = Some(workflows);
        self
    }
}

/// Runs the ordered 7-step crash recovery protocol and resolves ambiguous tools.
#[derive(Clone)]
pub struct StartupRecoveryManager {
    ctx: RecoveryContext,
    tools: ToolIntentLog,
}

impl StartupRecoveryManager {
    pub fn new(ctx: RecoveryContext) -> Self {
        let tools = ToolIntentLog::new(ctx.storage.clone());
        Self { ctx, tools }
    }

    pub fn tools(&self) -> &ToolIntentLog {
        &self.tools
    }

    pub fn storage(&self) -> &AgentStorage {
        &self.ctx.storage
    }

    /// Execute all 7 recovery steps in order.
    pub async fn run_startup_recovery(&self) -> RecoveryResult<StartupRecoveryReport> {
        let started = now_unix_ms();
        let mut report = StartupRecoveryReport::default();

        report.steps.push(self.step_verify_storage().await?);
        report.steps.push(self.step_drain_outbox().await?);
        report.steps.push(self.step_reclaim_message_leases().await?);
        report.steps.push(self.step_expire_zombie_sessions().await?);
        report.steps.push(self.step_reclaim_task_leases().await?);

        let (classify, ambiguous, approvals) = self.step_classify_tool_executions().await?;
        report.steps.push(classify);
        report.ambiguous_tool_execution_ids = ambiguous;
        report.approval_ids = approvals;

        let (resume, wf_ids) = self.step_resume_workflows().await?;
        report.steps.push(resume);
        report.recovered_workflow_execution_ids = wf_ids;

        report.elapsed_ms = now_unix_ms().saturating_sub(started);
        Ok(report)
    }

    /// Operator resolves an `ambiguous_crash` tool execution.
    pub async fn resolve_ambiguous(
        &self,
        tool_execution_id: &str,
        resolution: AmbiguousResolution,
    ) -> RecoveryResult<()> {
        let storage = self.ctx.storage.clone();
        let id = tool_execution_id.to_owned();
        let task_id: Option<TaskId> = storage
            .write_tx_err(move |tx| {
                let rec = load_tool_exec_tx(tx, &id)?.ok_or_else(|| {
                    RecoveryError::ToolExecutionNotFound {
                        tool_execution_id: id.clone(),
                    }
                })?;
                if rec.status != ToolExecStatus::AmbiguousCrash {
                    return Err(RecoveryError::Invalid(format!(
                        "tool execution `{id}` is `{}`, not ambiguous_crash",
                        rec.status.as_str()
                    )));
                }
                let now = now_unix_ms();
                let (status, note) = match resolution {
                    AmbiguousResolution::Retry => ("failed", "operator_retry"),
                    AmbiguousResolution::Skip => ("cancelled", "operator_skip"),
                };
                tx.execute(
                    "UPDATE tool_executions
                     SET status = ?1, error_text = ?2, finished_at_ms = ?3,
                         duration_ms = ?3 - started_at_ms
                     WHERE id = ?4",
                    params![status, note, now, id],
                )?;

                // Resolve related pending approvals.
                if let Some(task) = &rec.task_id {
                    tx.execute(
                        "UPDATE approvals
                         SET status = 'approve_once', resolution_note = ?1, resolved_at_ms = ?2
                         WHERE task_id = ?3 AND status = 'pending'
                           AND requested_action LIKE 'ambiguous_tool:%'",
                        params![note, now, task.as_str()],
                    )?;
                }
                Ok::<Option<TaskId>, RecoveryError>(rec.task_id)
            })
            .await?;

        if let (Some(tasks), Some(task_id)) = (&self.ctx.tasks, task_id) {
            let current = tasks.get_task(&task_id).await?;
            if let Some(rec) = current {
                if rec.status == TaskLifecycleStatus::WaitingForApproval {
                    let _ = tasks
                        .transition(&task_id, TaskLifecycleStatus::Ready)
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn step_verify_storage(&self) -> RecoveryResult<StepReport> {
        let step = RecoveryStep::VerifyStorage;
        let tables = self.ctx.storage.list_tables()?;
        let journal = self.ctx.storage.journal_mode()?;
        let migrations = self.ctx.storage.applied_migrations()?;
        let ok = tables.len() >= 21 && journal.eq_ignore_ascii_case("wal") && !migrations.is_empty();
        Ok(StepReport {
            step: step.as_str().into(),
            step_number: step.number(),
            ok,
            detail: if ok {
                "storage healthy".into()
            } else {
                format!("unexpected storage state journal={journal} tables={}", tables.len())
            },
            counts: json!({
                "tables": tables.len(),
                "migrations": migrations.len(),
                "journal_mode": journal,
            }),
        })
    }

    async fn step_drain_outbox(&self) -> RecoveryResult<StepReport> {
        let step = RecoveryStep::DrainOutbox;
        let drained = if let Some(bus) = &self.ctx.bus {
            bus.recover_backlog().await?
        } else {
            0
        };
        Ok(StepReport {
            step: step.as_str().into(),
            step_number: step.number(),
            ok: true,
            detail: format!("drained {drained} outbox event(s)"),
            counts: json!({ "drained": drained }),
        })
    }

    async fn step_reclaim_message_leases(&self) -> RecoveryResult<StepReport> {
        let step = RecoveryStep::ReclaimMessageLeases;
        let counts = if let Some(broker) = &self.ctx.broker {
            let rep = broker.maintenance_tick(now_unix_ms()).await?;
            json!({
                "expired": rep.expired_count,
                "promoted_scheduled": rep.promoted_scheduled_count,
                "promoted_retry": rep.promoted_retry_count,
                "reclaimed_to_retry": rep.reclaimed_to_retry_count,
                "dead_lettered": rep.moved_to_dead_letter_count,
            })
        } else {
            json!({ "skipped": true })
        };
        Ok(StepReport {
            step: step.as_str().into(),
            step_number: step.number(),
            ok: true,
            detail: "message lease maintenance complete".into(),
            counts,
        })
    }

    async fn step_expire_zombie_sessions(&self) -> RecoveryResult<StepReport> {
        let step = RecoveryStep::ExpireZombieSessions;
        let now = now_unix_ms();
        let storage = self.ctx.storage.clone();
        let expired_sessions: usize = storage
            .write_tx_err(move |tx| {
                let n = tx.execute(
                    "UPDATE execution_sessions
                     SET status = 'expired', ended_at_ms = ?1
                     WHERE status = 'active' AND lease_expires_ms <= ?1",
                    params![now],
                )?;
                Ok::<usize, RecoveryError>(n)
            })
            .await?;

        let stale_agents = if let Some(registry) = &self.ctx.registry {
            registry.scan_stale_heartbeats(Some(now)).await?.len()
        } else {
            0
        };

        Ok(StepReport {
            step: step.as_str().into(),
            step_number: step.number(),
            ok: true,
            detail: format!(
                "expired {expired_sessions} session(s); stale agents={stale_agents}"
            ),
            counts: json!({
                "expired_sessions": expired_sessions,
                "stale_agents": stale_agents,
            }),
        })
    }

    async fn step_reclaim_task_leases(&self) -> RecoveryResult<StepReport> {
        let step = RecoveryStep::ReclaimTaskLeases;
        let (reclaimed, promoted) = if let Some(tasks) = &self.ctx.tasks {
            let rep = tasks.reclaim_expired_leases(None).await?;
            // Promote blocked tasks across all projects that had reclamations, or scan broadly.
            let project_ids = self.list_project_ids().await?;
            let mut promoted = 0usize;
            for pid in project_ids {
                promoted += tasks.resolve_ready(&pid).await?.len();
            }
            (rep.reclaimed_task_ids.len(), promoted)
        } else {
            (0, 0)
        };
        Ok(StepReport {
            step: step.as_str().into(),
            step_number: step.number(),
            ok: true,
            detail: format!("reclaimed {reclaimed} task lease(s); promoted {promoted}"),
            counts: json!({ "reclaimed": reclaimed, "promoted": promoted }),
        })
    }

    async fn step_classify_tool_executions(
        &self,
    ) -> RecoveryResult<(StepReport, Vec<String>, Vec<String>)> {
        let step = RecoveryStep::ClassifyToolExecutions;
        let storage = self.ctx.storage.clone();
        let (ambiguous, approvals, closed_committed, failed_idempotent) = storage
            .write_tx_err(move |tx| {
                let mut stmt = tx.prepare(
                    "SELECT te.id FROM tool_executions te WHERE te.status = 'running'",
                )?;
                let ids: Vec<String> = stmt
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;

                let mut ambiguous = Vec::new();
                let mut approvals = Vec::new();
                let mut closed_committed = 0usize;
                let mut failed_idempotent = 0usize;
                let now = now_unix_ms();

                for id in ids {
                    let rec = load_tool_exec_tx(tx, &id)?.expect("selected id");
                    if rec.side_effect_committed {
                        // Crash after commit, before status flip → treat as succeeded.
                        tx.execute(
                            "UPDATE tool_executions
                             SET status = 'succeeded', finished_at_ms = ?1,
                                 duration_ms = ?1 - started_at_ms,
                                 output_summary_json = COALESCE(output_summary_json, '{\"recovered\":true}')
                             WHERE id = ?2",
                            params![now, id],
                        )?;
                        closed_committed += 1;
                        continue;
                    }

                    if rec.is_idempotent && !crate::tools::is_forced_non_idempotent(&rec.tool_name)
                    {
                        tx.execute(
                            "UPDATE tool_executions
                             SET status = 'failed', error_text = 'interrupted_safe_retry',
                                 finished_at_ms = ?1, duration_ms = ?1 - started_at_ms
                             WHERE id = ?2",
                            params![now, id],
                        )?;
                        failed_idempotent += 1;
                        continue;
                    }

                    // Non-idempotent incomplete → NEVER auto-replay.
                    tx.execute(
                        "UPDATE tool_executions
                         SET status = 'ambiguous_crash',
                             error_text = 'non_idempotent_interrupted',
                             finished_at_ms = ?1,
                             duration_ms = ?1 - started_at_ms
                         WHERE id = ?2",
                        params![now, id],
                    )?;
                    ambiguous.push(id.clone());

                    if let Some(task_id) = &rec.task_id {
                        let approval_id = Uuid::new_v4().to_string();
                        tx.execute(
                            "INSERT INTO approvals (
                                id, project_id, task_id, workflow_execution_id, requesting_agent_id,
                                requested_action, action_category, target_resource, reason,
                                potential_impact, choices_json, status, resolved_by_user_id,
                                resolution_note, created_at_ms, expires_at_ms, resolved_at_ms
                            ) VALUES (
                                ?1, ?2, ?3, NULL, ?4,
                                ?5, 'tool_recovery', ?6, ?7,
                                'May duplicate an external side effect if retried blindly',
                                '[\"retry\",\"skip\"]', 'pending', NULL,
                                NULL, ?8, NULL, NULL
                            )",
                            params![
                                approval_id,
                                rec.project_id.as_str(),
                                task_id.as_str(),
                                rec.agent_id.as_ref().map(|a| a.as_str().to_owned()),
                                format!("ambiguous_tool:{}", rec.tool_name),
                                rec.tool_name,
                                format!(
                                    "Tool `{}` was RUNNING without side_effect_committed at crash",
                                    rec.tool_name
                                ),
                                now,
                            ],
                        )?;
                        approvals.push(approval_id);

                        // Park the parent task for operator decision.
                        let status: Option<String> = tx
                            .query_row(
                                "SELECT status FROM tasks WHERE id = ?1",
                                params![task_id.as_str()],
                                |r| r.get(0),
                            )
                            .optional_compat()?;
                        if let Some(status) = status {
                            if let Ok(cur) = TaskLifecycleStatus::from_str(&status) {
                                if cur.can_transition_to(TaskLifecycleStatus::WaitingForApproval) {
                                    tx.execute(
                                        "UPDATE tasks SET status = 'waiting_for_approval',
                                                lease_owner = NULL, lease_token = NULL,
                                                lease_expires_ms = NULL, updated_at_ms = ?1
                                         WHERE id = ?2",
                                        params![now, task_id.as_str()],
                                    )?;
                                }
                            }
                        }
                    }
                }

                Ok::<_, RecoveryError>((ambiguous, approvals, closed_committed, failed_idempotent))
            })
            .await?;

        let step_report = StepReport {
            step: step.as_str().into(),
            step_number: step.number(),
            ok: true,
            detail: format!(
                "ambiguous={}; committed_closed={}; idempotent_failed={}",
                ambiguous.len(),
                closed_committed,
                failed_idempotent
            ),
            counts: json!({
                "ambiguous": ambiguous.len(),
                "approvals": approvals.len(),
                "closed_committed": closed_committed,
                "failed_idempotent": failed_idempotent,
            }),
        };
        Ok((step_report, ambiguous, approvals))
    }

    async fn step_resume_workflows(&self) -> RecoveryResult<(StepReport, Vec<String>)> {
        let step = RecoveryStep::ResumeWorkflows;
        let ids = if let Some(workflows) = &self.ctx.workflows {
            let recovered = workflows.recover_interrupted().await?;
            recovered
                .into_iter()
                .map(|e| e.id.to_string())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        Ok((
            StepReport {
                step: step.as_str().into(),
                step_number: step.number(),
                ok: true,
                detail: format!("resumed {} workflow execution(s)", ids.len()),
                counts: json!({ "resumed": ids.len() }),
            },
            ids,
        ))
    }

    async fn list_project_ids(&self) -> RecoveryResult<Vec<ProjectId>> {
        self.ctx
            .storage
            .read_err(|conn| {
                let mut stmt = conn.prepare("SELECT id FROM projects")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(ProjectId::from_string(row?)?);
                }
                Ok::<Vec<ProjectId>, RecoveryError>(out)
            })
            .await
    }
}

trait OptionalCompat<T> {
    fn optional_compat(self) -> RecoveryResult<Option<T>>;
}

impl<T> OptionalCompat<T> for Result<T, rusqlite::Error> {
    fn optional_compat(self) -> RecoveryResult<Option<T>> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(RecoveryError::from(e)),
        }
    }
}
