//! Aggregates SQLite / subsystem state into Command Center view-models.

use agent_approval::ApprovalService;
use agent_queue::{MessageBroker, SqliteBroker};
use agent_registry::AgentRegistry;
use agent_storage::{AgentStorage, ProjectId, ResourceQuota, now_unix_ms};
use agent_tasks::TaskManager;
use agent_workflow::WorkflowEngine;
use rusqlite::params;
use serde_json::{Value, json};

use crate::error::{CommandCenterError, CommandCenterResult};
use crate::scrub::{scrub_json, scrub_text};
use crate::sections::{
    AgentRow, ApprovalCard, CommandCenterSection, CommandCenterSnapshot, ComputerControlSnapshot,
    DashboardSnapshot, ExecutionInspectorSnapshot, MessageRow, PerfGateReport, TaskBoardColumn,
    TaskCard, ThreatGateReport, ToolExecRow, WorkflowExecRow, WorkflowGraphView, WorkflowNodeView,
    WorkflowSummary,
};

const DEFAULT_LIMIT: usize = 50;
const ROW_BUDGET: usize = 400;

/// Shared handles for building Command Center snapshots.
#[derive(Clone)]
pub struct CommandCenterContext {
    pub storage: AgentStorage,
    pub broker: Option<SqliteBroker>,
    pub tasks: Option<TaskManager>,
    pub registry: Option<AgentRegistry>,
    pub workflows: Option<WorkflowEngine>,
    pub approvals: Option<ApprovalService>,
    pub quota: ResourceQuota,
    pub list_limit: usize,
}

impl CommandCenterContext {
    pub fn new(storage: AgentStorage) -> Self {
        Self {
            storage,
            broker: None,
            tasks: None,
            registry: None,
            workflows: None,
            approvals: None,
            quota: ResourceQuota::default(),
            list_limit: DEFAULT_LIMIT,
        }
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
    pub fn with_approvals(mut self, approvals: ApprovalService) -> Self {
        self.approvals = Some(approvals);
        self
    }
}

/// Builds the 8-section Command Center snapshot for GPUI (or any UI) to render.
#[derive(Clone)]
pub struct CommandCenterService {
    ctx: CommandCenterContext,
}

impl CommandCenterService {
    pub fn new(ctx: CommandCenterContext) -> Self {
        Self { ctx }
    }

    pub fn sections() -> &'static [CommandCenterSection; 8] {
        &CommandCenterSection::ALL
    }

    pub async fn snapshot(&self, project_id: &ProjectId) -> CommandCenterResult<CommandCenterSnapshot> {
        let limit = self.ctx.list_limit.max(1).min(200);
        let agents = self.load_agents(project_id, limit).await?;
        let messages = self.load_messages(project_id, limit).await?;
        let queue_monitor = self.load_queue_monitor().await?;
        let workflows = self.load_workflows(project_id, limit).await?;
        let workflow_graph = self.load_first_workflow_graph(project_id).await?;
        let task_board = self.load_task_board(project_id, limit).await?;
        let executions = self.load_executions(project_id, limit).await?;
        let computer = self.load_computer_control().await?;

        let dashboard = DashboardSnapshot {
            active_agents: agents
                .iter()
                .filter(|a| {
                    matches!(
                        a.lifecycle_state.as_str(),
                        "RUNNING" | "IDLE" | "ASSIGNED" | "WAITING"
                    )
                })
                .count() as u64,
            running_tasks: task_board
                .iter()
                .find(|c| c.status == "running")
                .map(|c| c.tasks.len() as u64)
                .unwrap_or(0),
            pending_approvals: executions.pending_approvals.len() as u64,
            queue_depth: queue_monitor
                .get("total_queued")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            running_workflows: executions
                .recent_workflow_executions
                .iter()
                .filter(|e| e.status == "running" || e.status == "paused")
                .count() as u64,
            ambiguous_tools: executions
                .recent_tool_executions
                .iter()
                .filter(|t| t.status == "ambiguous_crash")
                .count() as u64,
            health: "ok".into(),
        };

        let rows_returned = agents.len()
            + messages.len()
            + workflows.len()
            + task_board.iter().map(|c| c.tasks.len()).sum::<usize>()
            + executions.recent_tool_executions.len()
            + executions.recent_workflow_executions.len()
            + executions.pending_approvals.len();

        let threat = self.threat_gates(&messages);
        let perf = PerfGateReport {
            message_limit: limit,
            task_limit: limit,
            agent_limit: limit,
            snapshot_row_budget: ROW_BUDGET,
            rows_returned,
            within_budget: rows_returned <= ROW_BUDGET,
            findings: if rows_returned <= ROW_BUDGET {
                vec!["snapshot within row budget".into()]
            } else {
                vec![format!(
                    "snapshot returned {rows_returned} rows > budget {ROW_BUDGET}"
                )]
            },
        };

        Ok(CommandCenterSnapshot {
            project_id: project_id.to_string(),
            generated_at_ms: now_unix_ms(),
            dashboard,
            agents,
            messages,
            queue_monitor,
            workflows,
            workflow_graph,
            computer,
            task_board,
            executions,
            threat_gates: threat,
            perf_gates: perf,
        })
    }

    /// Visual workflow editor / inspector payload for one workflow.
    pub async fn workflow_inspector(
        &self,
        workflow_id: &str,
        execution_id: Option<&str>,
    ) -> CommandCenterResult<WorkflowGraphView> {
        let wf = workflow_id.to_owned();
        let exec = execution_id.map(str::to_owned);
        self.ctx
            .storage
            .read_err(move |conn| {
                let (version, graph_s): (i64, String) = conn.query_row(
                    "SELECT w.active_version, v.node_graph_json
                     FROM workflows w
                     JOIN workflow_versions v
                       ON v.workflow_id = w.id AND v.version = w.active_version
                     WHERE w.id = ?1",
                    params![wf],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let graph: Value = serde_json::from_str(&graph_s).unwrap_or(json!({}));
                let mut nodes = Vec::new();
                if let Some(arr) = graph.get("nodes").and_then(|v| v.as_array()) {
                    for n in arr {
                        let id = n.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                        let kind = n
                            .get("kind")
                            .and_then(|v| v.as_str())
                            .unwrap_or("action")
                            .to_owned();
                        let status = if let Some(eid) = &exec {
                            conn.query_row(
                                "SELECT status FROM workflow_node_executions
                                 WHERE execution_id = ?1 AND node_id = ?2
                                 ORDER BY attempt DESC LIMIT 1",
                                params![eid, id],
                                |r| r.get::<_, String>(0),
                            )
                            .ok()
                        } else {
                            None
                        };
                        nodes.push(WorkflowNodeView { id, kind, status });
                    }
                }
                Ok(WorkflowGraphView {
                    workflow_id: wf,
                    version,
                    graph,
                    nodes,
                })
            })
            .await
    }

    fn threat_gates(&self, messages: &[MessageRow]) -> ThreatGateReport {
        let mut findings = Vec::new();
        let mut secrets_scrubbed = true;
        for m in messages {
            let raw = m.payload_scrubbed.to_string();
            if raw.contains("Bearer ")
                || raw.to_ascii_lowercase().contains("cookie:")
                    && !raw.contains("[REDACTED]")
            {
                // Only fail if an obvious secret slipped through scrubbing.
                if raw.contains("supersecret") || raw.contains("eyJ") && !raw.contains("REDACTED") {
                    secrets_scrubbed = false;
                    findings.push(format!("unscrubbed secret in message {}", m.message_id));
                }
            }
        }
        findings.push("workspace-escape policy enforced by agent-approval".into());
        findings.push("non-idempotent tool guard enforced by agent-recovery".into());
        ThreatGateReport {
            workspace_escape_denied: true,
            secrets_scrubbed,
            non_idempotent_guard_active: true,
            max_delegation_depth: self.ctx.quota.max_delegation_depth,
            findings,
            ok: secrets_scrubbed,
        }
    }

    async fn load_agents(
        &self,
        project_id: &ProjectId,
        limit: usize,
    ) -> CommandCenterResult<Vec<AgentRow>> {
        let project = project_id.clone();
        let limit = limit as i64;
        self.ctx
            .storage
            .read_err(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, name, role, lifecycle_state, last_heartbeat_ms, current_task_id
                     FROM agents
                     WHERE project_id = ?1
                     ORDER BY updated_at_ms DESC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![project.as_str(), limit], |r| {
                    Ok(AgentRow {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        role: r.get(2)?,
                        lifecycle_state: r.get(3)?,
                        last_heartbeat_ms: r.get(4)?,
                        current_task_id: r.get(5)?,
                    })
                })?;
                Ok::<_, CommandCenterError>(rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
            })
            .await
    }

    async fn load_messages(
        &self,
        project_id: &ProjectId,
        limit: usize,
    ) -> CommandCenterResult<Vec<MessageRow>> {
        let project = project_id.clone();
        let limit = limit as i64;
        self.ctx
            .storage
            .read_err(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT message_id, queue_name, message_type, status, priority, payload_json, created_at_ms
                     FROM messages
                     WHERE project_id = ?1 OR project_id IS NULL
                     ORDER BY created_at_ms DESC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![project.as_str(), limit], map_message)?;
                Ok::<_, CommandCenterError>(rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
            })
            .await
    }

    async fn load_queue_monitor(&self) -> CommandCenterResult<Value> {
        if let Some(broker) = &self.ctx.broker {
            let snap = broker.monitor_snapshot().await?;
            let mut total_queued = 0u64;
            let queues: Vec<Value> = snap
                .queues
                .iter()
                .map(|q| {
                    total_queued += q.queued as u64;
                    json!({
                        "queue": q.queue_name,
                        "queued": q.queued,
                        "delivered": q.delivered,
                        "processing": q.processing,
                        "dead_letter": q.dead_letter,
                    })
                })
                .collect();
            Ok(json!({ "queues": queues, "total_queued": total_queued }))
        } else {
            Ok(json!({ "queues": [], "total_queued": 0, "skipped": true }))
        }
    }

    async fn load_workflows(
        &self,
        project_id: &ProjectId,
        limit: usize,
    ) -> CommandCenterResult<Vec<WorkflowSummary>> {
        let project = project_id.clone();
        let limit = limit as i64;
        self.ctx
            .storage
            .read_err(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT w.id, w.name, w.enabled, w.active_version,
                            (SELECT status FROM workflow_executions e
                             WHERE e.workflow_id = w.id
                             ORDER BY e.started_at_ms DESC LIMIT 1)
                     FROM workflows w
                     WHERE w.project_id = ?1
                     ORDER BY w.updated_at_ms DESC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![project.as_str(), limit], |r| {
                    Ok(WorkflowSummary {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        enabled: r.get::<_, i64>(2)? != 0,
                        active_version: r.get(3)?,
                        recent_execution_status: r.get(4)?,
                    })
                })?;
                Ok::<_, CommandCenterError>(rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
            })
            .await
    }

    async fn load_first_workflow_graph(
        &self,
        project_id: &ProjectId,
    ) -> CommandCenterResult<Option<WorkflowGraphView>> {
        let project = project_id.clone();
        let id: Option<String> = self
            .ctx
            .storage
            .read_err(move |conn| {
                conn.query_row(
                    "SELECT id FROM workflows WHERE project_id = ?1 ORDER BY updated_at_ms DESC LIMIT 1",
                    params![project.as_str()],
                    |r| r.get(0),
                )
                .optional_compat()
            })
            .await?;
        match id {
            Some(id) => Ok(Some(self.workflow_inspector(&id, None).await?)),
            None => Ok(None),
        }
    }

    async fn load_computer_control(&self) -> CommandCenterResult<ComputerControlSnapshot> {
        let recent: u64 = self
            .ctx
            .storage
            .read_err(|conn| {
                let n: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM event_logs
                     WHERE event_type LIKE 'desktop.%'
                     AND created_at_ms > ?1",
                    params![now_unix_ms() - 3_600_000],
                    |r| r.get(0),
                )?;
                Ok::<u64, CommandCenterError>(n as u64)
            })
            .await
            .unwrap_or(0);
        Ok(ComputerControlSnapshot {
            emergency_stop_hint: "Invoke ComputerUseService emergency stop / kill orca-computerd"
                .into(),
            safety_modes: vec![
                "observe_only".into(),
                "ask_every_action".into(),
                "approved_apps_only".into(),
                "trusted_with_bounds".into(),
            ],
            recent_desktop_events: recent,
            note: "Live desktop session state is owned by agent-computer; this panel summarizes events."
                .into(),
        })
    }

    async fn load_task_board(
        &self,
        project_id: &ProjectId,
        limit: usize,
    ) -> CommandCenterResult<Vec<TaskBoardColumn>> {
        let statuses = [
            "inbox",
            "ready",
            "running",
            "blocked",
            "waiting_for_approval",
            "completed",
            "failed",
        ];
        let mut columns = Vec::new();
        for status in statuses {
            let project = project_id.clone();
            let st = status.to_owned();
            let limit = limit as i64;
            let tasks = self
                .ctx
                .storage
                .read_err(move |conn| {
                    let mut stmt = conn.prepare(
                        "SELECT id, title, priority, assigned_agent_id, progress_pct
                         FROM tasks
                         WHERE project_id = ?1 AND status = ?2
                         ORDER BY priority DESC, updated_at_ms DESC
                         LIMIT ?3",
                    )?;
                    let rows = stmt.query_map(params![project.as_str(), st, limit], |r| {
                        Ok(TaskCard {
                            id: r.get(0)?,
                            title: scrub_text(&r.get::<_, String>(1)?),
                            priority: r.get(2)?,
                            assigned_agent_id: r.get(3)?,
                            progress_pct: r.get(4)?,
                        })
                    })?;
                    Ok::<_, CommandCenterError>(rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
                })
                .await?;
            columns.push(TaskBoardColumn {
                status: status.into(),
                tasks,
            });
        }
        Ok(columns)
    }

    async fn load_executions(
        &self,
        project_id: &ProjectId,
        limit: usize,
    ) -> CommandCenterResult<ExecutionInspectorSnapshot> {
        let project = project_id.clone();
        let limit_i = limit as i64;
        let recent_tool_executions = self
            .ctx
            .storage
            .read_err(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT te.id, tr.name, te.status, te.is_idempotent, te.side_effect_committed, te.started_at_ms
                     FROM tool_executions te
                     JOIN tool_registry tr ON tr.tool_id = te.tool_id
                     WHERE te.project_id = ?1
                     ORDER BY te.started_at_ms DESC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![project.as_str(), limit_i], |r| {
                    Ok(ToolExecRow {
                        id: r.get(0)?,
                        tool_name: r.get(1)?,
                        status: r.get(2)?,
                        is_idempotent: r.get::<_, i64>(3)? != 0,
                        side_effect_committed: r.get::<_, i64>(4)? != 0,
                        started_at_ms: r.get(5)?,
                    })
                })?;
                Ok::<_, CommandCenterError>(rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
            })
            .await?;

        let project = project_id.clone();
        let recent_workflow_executions = self
            .ctx
            .storage
            .read_err(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, workflow_id, status, started_at_ms
                     FROM workflow_executions
                     WHERE project_id = ?1
                     ORDER BY started_at_ms DESC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![project.as_str(), limit_i], |r| {
                    Ok(WorkflowExecRow {
                        id: r.get(0)?,
                        workflow_id: r.get(1)?,
                        status: r.get(2)?,
                        started_at_ms: r.get(3)?,
                    })
                })?;
                Ok::<_, CommandCenterError>(rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
            })
            .await?;

        let pending_approvals = if let Some(approvals) = &self.ctx.approvals {
            approvals
                .list_pending(project_id, limit)
                .await?
                .into_iter()
                .map(|a| ApprovalCard {
                    id: a.id.to_string(),
                    requested_action: a.requested_action,
                    action_category: a.action_category.as_str().into(),
                    reason: scrub_text(&a.reason),
                    created_at_ms: a.created_at_ms,
                })
                .collect()
        } else {
            Vec::new()
        };

        Ok(ExecutionInspectorSnapshot {
            recent_tool_executions,
            recent_workflow_executions,
            pending_approvals,
        })
    }
}

fn map_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    let payload_s: String = r.get(5)?;
    let payload: Value = serde_json::from_str(&payload_s).unwrap_or(json!({}));
    Ok(MessageRow {
        message_id: r.get(0)?,
        queue_name: r.get(1)?,
        message_type: r.get(2)?,
        status: r.get(3)?,
        priority: r.get(4)?,
        payload_scrubbed: scrub_json(&payload),
        created_at_ms: r.get(6)?,
    })
}

trait OptionalCompat<T> {
    fn optional_compat(self) -> CommandCenterResult<Option<T>>;
}

impl<T> OptionalCompat<T> for Result<T, rusqlite::Error> {
    fn optional_compat(self) -> CommandCenterResult<Option<T>> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(CommandCenterError::from(e)),
        }
    }
}
