//! Durable workflow registry + DAG executor with per-node checkpointing.

use std::collections::HashMap;
use std::sync::Arc;

use agent_bus::{EventBus, EventKind};
use agent_storage::{
    AgentStorage, NewOutboxEvent, ProjectId, WorkflowExecutionId, WorkflowId, now_unix_ms,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use crate::error::{WorkflowError, WorkflowResult};
use crate::graph::{NodeKind, RetryPolicy, WorkflowGraph};
use crate::model::{
    CreateWorkflowRequest, ExecutionStatus, NodeExecStatus, NodeExecution, StartExecutionRequest,
    WorkflowExecution, WorkflowRecord, WorkflowVersionRecord,
};
use crate::nodes::{HandlerRegistry, NodeContext, NodeOutcome, run_builtin};

/// Durable n8n-style workflow engine.
#[derive(Clone)]
pub struct WorkflowEngine {
    storage: AgentStorage,
    bus: Option<EventBus>,
    handlers: Arc<HandlerRegistry>,
}

impl WorkflowEngine {
    pub fn new(storage: AgentStorage, bus: Option<EventBus>) -> Self {
        Self {
            storage,
            bus,
            handlers: Arc::new(HandlerRegistry::new()),
        }
    }

    pub fn with_handlers(mut self, handlers: HandlerRegistry) -> Self {
        self.handlers = Arc::new(handlers);
        self
    }

    pub fn storage(&self) -> &AgentStorage {
        &self.storage
    }

    pub fn handlers(&self) -> &HandlerRegistry {
        &self.handlers
    }

    /// Create a workflow and publish version 1.
    pub async fn create_workflow(
        &self,
        request: CreateWorkflowRequest,
    ) -> WorkflowResult<(WorkflowRecord, WorkflowVersionRecord)> {
        let graph = WorkflowGraph::parse(&request.graph)?;
        let _ = graph; // validated
        let storage = self.storage.clone();
        storage
            .write_tx_err(move |tx| {
                let now = now_unix_ms();
                let id = WorkflowId::new();
                tx.execute(
                    "INSERT INTO workflows (
                        id, project_id, name, description, active_version, enabled,
                        created_at_ms, updated_at_ms
                    ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?6)",
                    params![
                        id.as_str(),
                        request.project_id.as_str(),
                        request.name,
                        request.description,
                        if request.enabled { 1 } else { 0 },
                        now,
                    ],
                )?;
                tx.execute(
                    "INSERT INTO workflow_versions (
                        workflow_id, version, trigger_spec_json, node_graph_json,
                        error_policy_json, retry_policy_json, created_at_ms
                    ) VALUES (?1, 1, ?2, ?3, '{}', ?4, ?5)",
                    params![
                        id.as_str(),
                        request.trigger_spec.to_string(),
                        request.graph.to_string(),
                        request.retry_policy.to_string(),
                        now,
                    ],
                )?;
                let wf = load_workflow_tx(tx, &id)?.expect("just inserted");
                let ver = load_version_tx(tx, &id, 1)?.expect("just inserted");
                Ok((wf, ver))
            })
            .await
    }

    pub async fn get_workflow(&self, id: &WorkflowId) -> WorkflowResult<Option<WorkflowRecord>> {
        let id = id.clone();
        self.storage
            .read_err(move |conn| load_workflow_conn(conn, &id))
            .await
    }

    pub async fn get_execution(
        &self,
        id: &WorkflowExecutionId,
    ) -> WorkflowResult<Option<WorkflowExecution>> {
        let id = id.clone();
        self.storage
            .read_err(move |conn| load_execution_conn(conn, &id))
            .await
    }

    pub async fn list_node_executions(
        &self,
        execution_id: &WorkflowExecutionId,
    ) -> WorkflowResult<Vec<NodeExecution>> {
        let id = execution_id.clone();
        self.storage
            .read_err(move |conn| load_node_execs_conn(conn, &id))
            .await
    }

    /// Start a new execution of the workflow's active version and run until blocked or complete.
    pub async fn start_and_run(
        &self,
        request: StartExecutionRequest,
    ) -> WorkflowResult<WorkflowExecution> {
        let exec = self.start_execution(request).await?;
        self.run_until_idle(&exec.id).await
    }

    pub async fn start_execution(
        &self,
        request: StartExecutionRequest,
    ) -> WorkflowResult<WorkflowExecution> {
        let storage = self.storage.clone();
        let bus = self.bus.clone();
        storage
            .write_tx_err(move |tx| {
                let wf = load_workflow_tx(tx, &request.workflow_id)?.ok_or_else(|| {
                    WorkflowError::NotFound {
                        workflow_id: request.workflow_id.to_string(),
                    }
                })?;
                if !wf.enabled {
                    return Err(WorkflowError::Invalid(format!(
                        "workflow `{}` is disabled",
                        wf.id
                    )));
                }
                let ver = load_version_tx(tx, &wf.id, wf.active_version)?.ok_or_else(|| {
                    WorkflowError::Invalid(format!(
                        "active version {} missing for workflow {}",
                        wf.active_version, wf.id
                    ))
                })?;
                let graph = WorkflowGraph::parse(&ver.node_graph_json)?;
                let now = now_unix_ms();
                let exec_id = WorkflowExecutionId::new();
                let correlation = request
                    .correlation_id
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

                tx.execute(
                    "INSERT INTO workflow_executions (
                        id, project_id, workflow_id, version, status, trigger_source,
                        correlation_id, input_json, output_json, error_json,
                        started_at_ms, updated_at_ms, finished_at_ms
                    ) VALUES (?1, ?2, ?3, ?4, 'running', ?5, ?6, ?7, NULL, NULL, ?8, ?8, NULL)",
                    params![
                        exec_id.as_str(),
                        wf.project_id.as_str(),
                        wf.id.as_str(),
                        ver.version,
                        request.trigger_source,
                        correlation,
                        request.input.to_string(),
                        now,
                    ],
                )?;

                // Seed trigger node as completed with the execution input.
                let trigger_id = graph.trigger_id().to_owned();
                let trigger_kind = NodeKind::Trigger.as_str();
                let idem = format!("{}:{}:1", exec_id.as_str(), trigger_id);
                tx.execute(
                    "INSERT INTO workflow_node_executions (
                        execution_id, node_id, attempt, node_kind, status, idempotency_key,
                        input_json, output_json, error_json, started_at_ms, finished_at_ms
                    ) VALUES (?1, ?2, 1, ?3, 'completed', ?4, ?5, ?5, NULL, ?6, ?6)",
                    params![
                        exec_id.as_str(),
                        trigger_id,
                        trigger_kind,
                        idem,
                        request.input.to_string(),
                        now,
                    ],
                )?;

                let exec = load_execution_tx(tx, &exec_id)?.expect("just inserted");
                emit_workflow_event(
                    tx,
                    &bus,
                    EventKind::WorkflowStarted,
                    &exec,
                    json!({ "trigger_source": exec.trigger_source }),
                )?;
                Ok(exec)
            })
            .await
    }

    /// Advance an execution until no more nodes are runnable (complete, wait, or fail).
    pub async fn run_until_idle(
        &self,
        execution_id: &WorkflowExecutionId,
    ) -> WorkflowResult<WorkflowExecution> {
        let mut guard = 0u32;
        loop {
            guard += 1;
            if guard > 10_000 {
                return Err(WorkflowError::Invalid(
                    "workflow run exceeded step budget".into(),
                ));
            }
            let progressed = self.step_once(execution_id).await?;
            let exec = self
                .get_execution(execution_id)
                .await?
                .ok_or_else(|| WorkflowError::ExecutionNotFound {
                    execution_id: execution_id.to_string(),
                })?;
            if exec.status.is_terminal()
                || exec.status == ExecutionStatus::WaitingForApproval
                || exec.status == ExecutionStatus::Paused
                || !progressed
            {
                return Ok(exec);
            }
        }
    }

    /// Resume a waiting execution after delay expiry or human approval injection.
    pub async fn resume(
        &self,
        execution_id: &WorkflowExecutionId,
        inject: Option<Value>,
    ) -> WorkflowResult<WorkflowExecution> {
        if let Some(patch) = inject {
            let storage = self.storage.clone();
            let eid = execution_id.clone();
            storage
                .write_tx_err(move |tx| {
                    let mut exec = load_execution_tx(tx, &eid)?.ok_or_else(|| {
                        WorkflowError::ExecutionNotFound {
                            execution_id: eid.to_string(),
                        }
                    })?;
                    if let Some(obj) = exec.input_json.as_object_mut() {
                        if let Some(p) = patch.as_object() {
                            for (k, v) in p {
                                obj.insert(k.clone(), v.clone());
                            }
                        }
                    } else {
                        exec.input_json = patch.clone();
                    }
                    let now = now_unix_ms();
                    tx.execute(
                        "UPDATE workflow_executions
                         SET input_json = ?1, status = 'running', updated_at_ms = ?2
                         WHERE id = ?3",
                        params![exec.input_json.to_string(), now, eid.as_str()],
                    )?;

                    // Clear waiting node rows so they can re-run with injected input.
                    tx.execute(
                        "DELETE FROM workflow_node_executions
                         WHERE execution_id = ?1 AND status = 'waiting'",
                        params![eid.as_str()],
                    )?;
                    Ok::<(), WorkflowError>(())
                })
                .await?;
        } else {
            let storage = self.storage.clone();
            let eid = execution_id.clone();
            storage
                .write_tx_err(move |tx| {
                    let now = now_unix_ms();
                    tx.execute(
                        "UPDATE workflow_executions
                         SET status = 'running', updated_at_ms = ?1
                         WHERE id = ?2 AND status IN ('waiting_for_approval','paused','running')",
                        params![now, eid.as_str()],
                    )?;
                    tx.execute(
                        "DELETE FROM workflow_node_executions
                         WHERE execution_id = ?1 AND status = 'waiting'",
                        params![eid.as_str()],
                    )?;
                    Ok::<(), WorkflowError>(())
                })
                .await?;
        }
        self.run_until_idle(execution_id).await
    }

    /// Recover interrupted executions (running/waiting) after process restart.
    pub async fn recover_interrupted(&self) -> WorkflowResult<Vec<WorkflowExecution>> {
        let storage = self.storage.clone();
        let ids: Vec<WorkflowExecutionId> = storage
            .read_err(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id FROM workflow_executions
                     WHERE status IN ('running','paused','waiting_for_approval','queued')
                     ORDER BY started_at_ms ASC",
                )?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(WorkflowExecutionId::from_string(row?)?);
                }
                Ok::<Vec<WorkflowExecutionId>, WorkflowError>(out)
            })
            .await?;

        let mut recovered = Vec::new();
        for id in ids {
            // Drop in-flight `running` node attempts so they restart safely;
            // keep `completed`/`skipped` checkpoints for durable replay.
            let storage = self.storage.clone();
            let eid = id.clone();
            storage
                .write_tx_err(move |tx| {
                    tx.execute(
                        "DELETE FROM workflow_node_executions
                         WHERE execution_id = ?1 AND status IN ('pending','running')",
                        params![eid.as_str()],
                    )?;
                    let now = now_unix_ms();
                    tx.execute(
                        "UPDATE workflow_executions SET status = 'running', updated_at_ms = ?1
                         WHERE id = ?2",
                        params![now, eid.as_str()],
                    )?;
                    Ok::<(), WorkflowError>(())
                })
                .await?;
            recovered.push(self.run_until_idle(&id).await?);
        }
        Ok(recovered)
    }

    async fn step_once(&self, execution_id: &WorkflowExecutionId) -> WorkflowResult<bool> {
        let snapshot = self.load_run_snapshot(execution_id).await?;
        if snapshot.exec.status.is_terminal() {
            return Ok(false);
        }

        let ready = find_ready_nodes(&snapshot)?;
        if ready.is_empty() {
            // No runnable work: either waiting somewhere or finished.
            return self.finalize_if_done(&snapshot).await.map(|_| false);
        }

        let mut any = false;
        for node_id in ready {
            any = true;
            let outcome = self.execute_node(&snapshot, &node_id).await?;
            match outcome {
                StepResult::WaitingApproval => {
                    self.set_execution_status(
                        execution_id,
                        ExecutionStatus::WaitingForApproval,
                        None,
                        None,
                    )
                    .await?;
                    return Ok(false);
                }
                StepResult::WaitingDelay => {
                    self.set_execution_status(
                        execution_id,
                        ExecutionStatus::Paused,
                        None,
                        None,
                    )
                    .await?;
                    return Ok(false);
                }
                StepResult::Failed { error } => {
                    self.set_execution_status(
                        execution_id,
                        ExecutionStatus::Failed,
                        None,
                        Some(json!({ "error": error, "node_id": node_id })),
                    )
                    .await?;
                    let exec = self.get_execution(execution_id).await?.unwrap();
                    self.emit_standalone(&exec, EventKind::WorkflowFailed, json!({ "error": error }))
                        .await?;
                    return Ok(false);
                }
                StepResult::Completed => {}
            }
        }
        // Re-check completion after progress.
        let snap = self.load_run_snapshot(execution_id).await?;
        self.finalize_if_done(&snap).await?;
        Ok(any)
    }

    async fn finalize_if_done(&self, snapshot: &RunSnapshot) -> WorkflowResult<bool> {
        let has_inflight = snapshot.node_status.values().any(|s| {
            matches!(
                s,
                NodeExecStatus::Waiting | NodeExecStatus::Running | NodeExecStatus::Pending
            )
        });
        if has_inflight {
            return Ok(false);
        }

        // Exhausted failures already flip the execution to Failed in step_once.
        let has_failed = snapshot
            .node_status
            .values()
            .any(|s| matches!(s, NodeExecStatus::Failed));
        if has_failed {
            return Ok(false);
        }

        // Still have newly ready nodes (branch-aware) → not done.
        if !find_ready_nodes(snapshot)?.is_empty() {
            return Ok(false);
        }

        // No in-flight work and nothing newly ready: untaken branches stay inactive.
        let output = collect_terminal_output(snapshot);
        self.set_execution_status(
            &snapshot.exec.id,
            ExecutionStatus::Completed,
            Some(output),
            None,
        )
        .await?;
        let exec = self.get_execution(&snapshot.exec.id).await?.unwrap();
        self.emit_standalone(&exec, EventKind::WorkflowCompleted, json!({}))
            .await?;
        Ok(true)
    }

    async fn execute_node(
        &self,
        snapshot: &RunSnapshot,
        node_id: &str,
    ) -> WorkflowResult<StepResult> {
        let node = snapshot
            .graph
            .node(node_id)
            .ok_or_else(|| WorkflowError::InvalidGraph(format!("missing node `{node_id}`")))?
            .clone();

        // Durable replay: already completed/skipped → no-op.
        if let Some(status) = snapshot.node_status.get(node_id) {
            if status.is_success_terminal() {
                return Ok(StepResult::Completed);
            }
        }

        let mut input = merge_predecessor_outputs(snapshot, node_id);
        // Overlay execution-level injection keys (e.g. `_approved` from resume).
        if let Some(exec_obj) = snapshot.exec.input_json.as_object() {
            let mut overlays = serde_json::Map::new();
            for (k, v) in exec_obj {
                if k.starts_with('_') {
                    overlays.insert(k.clone(), v.clone());
                }
            }
            if !overlays.is_empty() {
                if let Some(obj) = input.as_object_mut() {
                    obj.extend(overlays);
                } else {
                    let mut wrapped = serde_json::Map::new();
                    wrapped.insert("value".into(), input);
                    wrapped.extend(overlays);
                    input = Value::Object(wrapped);
                }
            }
        }
        let attempt = snapshot
            .attempts
            .get(node_id)
            .copied()
            .unwrap_or(0)
            .max(0)
            + 1;
        let now = now_unix_ms();
        let idem = format!("{}:{}:{}", snapshot.exec.id.as_str(), node_id, attempt);

        // Insert running checkpoint before side effects.
        {
            let storage = self.storage.clone();
            let eid = snapshot.exec.id.clone();
            let nid = node_id.to_owned();
            let kind = node.kind.as_str().to_owned();
            let input_s = input.to_string();
            let idem_s = idem.clone();
            storage
                .write_tx_err(move |tx| {
                    tx.execute(
                        "INSERT INTO workflow_node_executions (
                            execution_id, node_id, attempt, node_kind, status, idempotency_key,
                            input_json, output_json, error_json, started_at_ms, finished_at_ms
                        ) VALUES (?1, ?2, ?3, ?4, 'running', ?5, ?6, NULL, NULL, ?7, NULL)",
                        params![
                            eid.as_str(),
                            nid,
                            attempt,
                            kind,
                            idem_s,
                            input_s,
                            now,
                        ],
                    )?;
                    Ok::<(), WorkflowError>(())
                })
                .await?;
        }

        let ctx = NodeContext {
            execution_id: snapshot.exec.id.to_string(),
            node: node.clone(),
            input: input.clone(),
            attempt,
            now_ms: now,
        };
        let outcome = run_builtin(&ctx, &self.handlers).await?;

        match outcome {
            NodeOutcome::Completed { output, branch } => {
                self.finish_node(
                    &snapshot.exec.id,
                    node_id,
                    attempt,
                    NodeExecStatus::Completed,
                    Some(output),
                    None,
                    branch,
                )
                .await?;
                Ok(StepResult::Completed)
            }
            NodeOutcome::Waiting { output } => {
                self.finish_node(
                    &snapshot.exec.id,
                    node_id,
                    attempt,
                    NodeExecStatus::Waiting,
                    Some(output),
                    None,
                    None,
                )
                .await?;
                if node.kind == NodeKind::HumanApproval {
                    Ok(StepResult::WaitingApproval)
                } else {
                    Ok(StepResult::WaitingDelay)
                }
            }
            NodeOutcome::Failed { error } => {
                let retry: RetryPolicy = serde_json::from_value(
                    snapshot
                        .version
                        .retry_policy_json
                        .clone(),
                )
                .unwrap_or_default();
                if (attempt as u32) < retry.max_attempts {
                    // Leave failed attempt recorded; next step will create attempt+1.
                    self.finish_node(
                        &snapshot.exec.id,
                        node_id,
                        attempt,
                        NodeExecStatus::Failed,
                        None,
                        Some(json!({ "error": error })),
                        None,
                    )
                    .await?;
                    Ok(StepResult::Completed) // allow retry on next step
                } else {
                    self.finish_node(
                        &snapshot.exec.id,
                        node_id,
                        attempt,
                        NodeExecStatus::Failed,
                        None,
                        Some(json!({ "error": error.clone() })),
                        None,
                    )
                    .await?;
                    Ok(StepResult::Failed { error })
                }
            }
        }
    }

    async fn finish_node(
        &self,
        execution_id: &WorkflowExecutionId,
        node_id: &str,
        attempt: i64,
        status: NodeExecStatus,
        output: Option<Value>,
        error: Option<Value>,
        _branch: Option<String>,
    ) -> WorkflowResult<()> {
        // Store branch selector inside output metadata when present.
        let storage = self.storage.clone();
        let eid = execution_id.clone();
        let nid = node_id.to_owned();
        let now = now_unix_ms();
        let finished = if matches!(
            status,
            NodeExecStatus::Completed | NodeExecStatus::Failed | NodeExecStatus::Skipped
        ) {
            Some(now)
        } else {
            None
        };
        storage
            .write_tx_err(move |tx| {
                tx.execute(
                    "UPDATE workflow_node_executions
                     SET status = ?1, output_json = ?2, error_json = ?3, finished_at_ms = ?4
                     WHERE execution_id = ?5 AND node_id = ?6 AND attempt = ?7",
                    params![
                        status.as_str(),
                        output.as_ref().map(|v| v.to_string()),
                        error.as_ref().map(|v| v.to_string()),
                        finished,
                        eid.as_str(),
                        nid,
                        attempt,
                    ],
                )?;
                Ok::<(), WorkflowError>(())
            })
            .await?;

        // Persist selected branch on the node output for edge filtering.
        if let Some(branch) = _branch {
            let storage = self.storage.clone();
            let eid = execution_id.clone();
            let nid = node_id.to_owned();
            storage
                .write_tx_err(move |tx| {
                    let current: String = tx.query_row(
                        "SELECT COALESCE(output_json, '{}') FROM workflow_node_executions
                         WHERE execution_id = ?1 AND node_id = ?2 AND attempt = ?3",
                        params![eid.as_str(), nid, attempt],
                        |r| r.get(0),
                    )?;
                    let mut val: Value = serde_json::from_str(&current).unwrap_or(json!({}));
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("_branch".into(), Value::String(branch));
                    } else {
                        val = json!({ "_branch": branch, "value": val });
                    }
                    tx.execute(
                        "UPDATE workflow_node_executions SET output_json = ?1
                         WHERE execution_id = ?2 AND node_id = ?3 AND attempt = ?4",
                        params![val.to_string(), eid.as_str(), nid, attempt],
                    )?;
                    Ok::<(), WorkflowError>(())
                })
                .await?;
        }
        Ok::<(), WorkflowError>(())
    }

    async fn set_execution_status(
        &self,
        execution_id: &WorkflowExecutionId,
        status: ExecutionStatus,
        output: Option<Value>,
        error: Option<Value>,
    ) -> WorkflowResult<()> {
        let storage = self.storage.clone();
        let eid = execution_id.clone();
        let now = now_unix_ms();
        let finished = if status.is_terminal() {
            Some(now)
        } else {
            None
        };
        storage
            .write_tx_err(move |tx| {
                tx.execute(
                    "UPDATE workflow_executions
                     SET status = ?1, output_json = COALESCE(?2, output_json),
                         error_json = COALESCE(?3, error_json),
                         updated_at_ms = ?4, finished_at_ms = COALESCE(?5, finished_at_ms)
                     WHERE id = ?6",
                    params![
                        status.as_str(),
                        output.as_ref().map(|v| v.to_string()),
                        error.as_ref().map(|v| v.to_string()),
                        now,
                        finished,
                        eid.as_str(),
                    ],
                )?;
                Ok::<(), WorkflowError>(())
            })
            .await
    }

    async fn load_run_snapshot(
        &self,
        execution_id: &WorkflowExecutionId,
    ) -> WorkflowResult<RunSnapshot> {
        let storage = self.storage.clone();
        let eid = execution_id.clone();
        storage
            .read_err(move |conn| {
                let exec = load_execution_conn(conn, &eid)?.ok_or_else(|| {
                    WorkflowError::ExecutionNotFound {
                        execution_id: eid.to_string(),
                    }
                })?;
                let version = load_version_conn(conn, &exec.workflow_id, exec.version)?.ok_or_else(
                    || WorkflowError::Invalid("workflow version missing".into()),
                )?;
                let graph = WorkflowGraph::parse(&version.node_graph_json)?;
                let nodes = load_node_execs_conn(conn, &eid)?;
                let mut node_status = HashMap::new();
                let mut outputs = HashMap::new();
                let mut attempts = HashMap::new();
                for n in &nodes {
                    let prev = attempts.get(&n.node_id).copied().unwrap_or(0);
                    if n.attempt >= prev {
                        attempts.insert(n.node_id.clone(), n.attempt);
                        node_status.insert(n.node_id.clone(), n.status.clone());
                        if let Some(out) = &n.output_json {
                            outputs.insert(n.node_id.clone(), out.clone());
                        }
                    }
                }
                Ok(RunSnapshot {
                    exec,
                    version,
                    graph,
                    node_status,
                    outputs,
                    attempts,
                })
            })
            .await
    }

    async fn emit_standalone(
        &self,
        exec: &WorkflowExecution,
        kind: EventKind,
        payload: Value,
    ) -> WorkflowResult<()> {
        let Some(bus) = &self.bus else {
            return Ok::<(), WorkflowError>(());
        };
        let mut ev = NewOutboxEvent::new(
            kind.as_str(),
            "workflow_execution",
            exec.id.as_str(),
            payload,
        )
        .with_project(exec.project_id.as_str());
        ev.correlation_id = Some(exec.correlation_id.clone());
        bus.publish(ev).await?;
        Ok::<(), WorkflowError>(())
    }
}

enum StepResult {
    Completed,
    WaitingApproval,
    WaitingDelay,
    Failed { error: String },
}

struct RunSnapshot {
    exec: WorkflowExecution,
    version: WorkflowVersionRecord,
    graph: WorkflowGraph,
    node_status: HashMap<String, NodeExecStatus>,
    outputs: HashMap<String, Value>,
    attempts: HashMap<String, i64>,
}

fn find_ready_nodes(snapshot: &RunSnapshot) -> WorkflowResult<Vec<String>> {
    let mut ready = Vec::new();
    for node in &snapshot.graph.nodes {
        if node.kind == NodeKind::Trigger {
            continue;
        }
        if let Some(status) = snapshot.node_status.get(&node.id) {
            if status.is_success_terminal() || matches!(status, NodeExecStatus::Waiting) {
                continue;
            }
            // Failed with retries remaining is handled by execute_node creating a new attempt;
            // treat latest failed as retriable if under max_attempts.
            if matches!(status, NodeExecStatus::Failed) {
                let retry: RetryPolicy =
                    serde_json::from_value(snapshot.version.retry_policy_json.clone())
                        .unwrap_or_default();
                let attempt = snapshot.attempts.get(&node.id).copied().unwrap_or(1);
                if (attempt as u32) >= retry.max_attempts {
                    continue;
                }
                // fall through to re-queue
            } else if matches!(status, NodeExecStatus::Running | NodeExecStatus::Pending) {
                continue;
            }
        }

        let preds = snapshot.graph.predecessors(&node.id);
        if preds.is_empty() {
            // Only trigger has no preds in a valid graph; skip orphans.
            continue;
        }

        let mut preds_ok = true;
        for pred in &preds {
            let Some(st) = snapshot.node_status.get(*pred) else {
                preds_ok = false;
                break;
            };
            if !st.is_success_terminal() {
                preds_ok = false;
                break;
            }
            // Edge label gating for If/Switch/Loop.
            let edges: Vec<_> = snapshot
                .graph
                .edges
                .iter()
                .filter(|e| e.from == *pred && e.to == node.id)
                .collect();
            for edge in edges {
                if let Some(label) = &edge.label {
                    let branch = snapshot
                        .outputs
                        .get(*pred)
                        .and_then(|o| o.get("_branch"))
                        .and_then(|v| v.as_str());
                    if branch != Some(label.as_str()) {
                        preds_ok = false;
                    }
                }
            }
        }

        // Join: every inbound predecessor that is on a taken path must be done.
        if node.kind == NodeKind::Join {
            for edge in snapshot.graph.inbound(&node.id) {
                // If predecessor completed with a branch that doesn't match this edge, ignore.
                if let Some(label) = &edge.label {
                    let branch = snapshot
                        .outputs
                        .get(&edge.from)
                        .and_then(|o| o.get("_branch"))
                        .and_then(|v| v.as_str());
                    if branch != Some(label.as_str()) {
                        continue;
                    }
                }
                match snapshot.node_status.get(&edge.from) {
                    Some(s) if s.is_success_terminal() => {}
                    _ => {
                        preds_ok = false;
                        break;
                    }
                }
            }
        }

        if preds_ok {
            ready.push(node.id.clone());
        }
    }
    Ok(ready)
}

fn merge_predecessor_outputs(snapshot: &RunSnapshot, node_id: &str) -> Value {
    let preds = snapshot.graph.predecessors(node_id);
    if preds.is_empty() {
        return snapshot.exec.input_json.clone();
    }
    if preds.len() == 1 {
        return snapshot
            .outputs
            .get(preds[0])
            .cloned()
            .unwrap_or_else(|| snapshot.exec.input_json.clone());
    }
    let mut map = serde_json::Map::new();
    for p in preds {
        if let Some(out) = snapshot.outputs.get(p) {
            map.insert(p.to_owned(), out.clone());
        }
    }
    Value::Object(map)
}

fn collect_terminal_output(snapshot: &RunSnapshot) -> Value {
    // Prefer outputs of sink nodes (no outbound edges).
    let sinks: Vec<_> = snapshot
        .graph
        .nodes
        .iter()
        .filter(|n| snapshot.graph.outbound(&n.id).is_empty())
        .filter_map(|n| snapshot.outputs.get(&n.id).cloned())
        .collect();
    if sinks.len() == 1 {
        sinks.into_iter().next().unwrap()
    } else if sinks.is_empty() {
        snapshot.exec.input_json.clone()
    } else {
        Value::Array(sinks)
    }
}

fn emit_workflow_event(
    tx: &Transaction<'_>,
    bus: &Option<EventBus>,
    kind: EventKind,
    exec: &WorkflowExecution,
    payload: Value,
) -> WorkflowResult<()> {
    let Some(bus) = bus else {
        return Ok::<(), WorkflowError>(());
    };
    let mut ev = NewOutboxEvent::new(
        kind.as_str(),
        "workflow_execution",
        exec.id.as_str(),
        payload,
    )
    .with_project(exec.project_id.as_str());
    ev.correlation_id = Some(exec.correlation_id.clone());
    bus.record_in_tx(tx, &ev)?;
    Ok::<(), WorkflowError>(())
}

fn load_workflow_tx(tx: &Transaction<'_>, id: &WorkflowId) -> WorkflowResult<Option<WorkflowRecord>> {
    load_workflow_conn(tx, id)
}

fn load_workflow_conn(conn: &Connection, id: &WorkflowId) -> WorkflowResult<Option<WorkflowRecord>> {
    let row = conn
        .query_row(
            "SELECT id, project_id, name, description, active_version, enabled,
                    created_at_ms, updated_at_ms
             FROM workflows WHERE id = ?1",
            params![id.as_str()],
            |r| {
                Ok(WorkflowRecord {
                    id: WorkflowId::from_string(r.get::<_, String>(0)?).unwrap(),
                    project_id: ProjectId::from_string(r.get::<_, String>(1)?).unwrap(),
                    name: r.get(2)?,
                    description: r.get(3)?,
                    active_version: r.get(4)?,
                    enabled: r.get::<_, i64>(5)? != 0,
                    created_at_ms: r.get(6)?,
                    updated_at_ms: r.get(7)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn load_version_tx(
    tx: &Transaction<'_>,
    workflow_id: &WorkflowId,
    version: i64,
) -> WorkflowResult<Option<WorkflowVersionRecord>> {
    load_version_conn(tx, workflow_id, version)
}

fn load_version_conn(
    conn: &Connection,
    workflow_id: &WorkflowId,
    version: i64,
) -> WorkflowResult<Option<WorkflowVersionRecord>> {
    let row = conn
        .query_row(
            "SELECT workflow_id, version, trigger_spec_json, node_graph_json,
                    error_policy_json, retry_policy_json, created_at_ms
             FROM workflow_versions WHERE workflow_id = ?1 AND version = ?2",
            params![workflow_id.as_str(), version],
            |r| {
                Ok(WorkflowVersionRecord {
                    workflow_id: WorkflowId::from_string(r.get::<_, String>(0)?).unwrap(),
                    version: r.get(1)?,
                    trigger_spec_json: serde_json::from_str(&r.get::<_, String>(2)?)
                        .unwrap_or(json!({})),
                    node_graph_json: serde_json::from_str(&r.get::<_, String>(3)?)
                        .unwrap_or(json!({})),
                    error_policy_json: serde_json::from_str(&r.get::<_, String>(4)?)
                        .unwrap_or(json!({})),
                    retry_policy_json: serde_json::from_str(&r.get::<_, String>(5)?)
                        .unwrap_or(json!({})),
                    created_at_ms: r.get(6)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn load_execution_tx(
    tx: &Transaction<'_>,
    id: &WorkflowExecutionId,
) -> WorkflowResult<Option<WorkflowExecution>> {
    load_execution_conn(tx, id)
}

fn load_execution_conn(
    conn: &Connection,
    id: &WorkflowExecutionId,
) -> WorkflowResult<Option<WorkflowExecution>> {
    let row = conn
        .query_row(
            "SELECT id, project_id, workflow_id, version, status, trigger_source, correlation_id,
                    input_json, output_json, error_json, started_at_ms, updated_at_ms, finished_at_ms
             FROM workflow_executions WHERE id = ?1",
            params![id.as_str()],
            |r| {
                let status_s: String = r.get(4)?;
                Ok(WorkflowExecution {
                    id: WorkflowExecutionId::from_string(r.get::<_, String>(0)?).unwrap(),
                    project_id: ProjectId::from_string(r.get::<_, String>(1)?).unwrap(),
                    workflow_id: WorkflowId::from_string(r.get::<_, String>(2)?).unwrap(),
                    version: r.get(3)?,
                    status: ExecutionStatus::parse(&status_s).unwrap_or(ExecutionStatus::Running),
                    trigger_source: r.get(5)?,
                    correlation_id: r.get(6)?,
                    input_json: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or(json!({})),
                    output_json: r
                        .get::<_, Option<String>>(8)?
                        .and_then(|s| serde_json::from_str(&s).ok()),
                    error_json: r
                        .get::<_, Option<String>>(9)?
                        .and_then(|s| serde_json::from_str(&s).ok()),
                    started_at_ms: r.get(10)?,
                    updated_at_ms: r.get(11)?,
                    finished_at_ms: r.get(12)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn load_node_execs_conn(
    conn: &Connection,
    execution_id: &WorkflowExecutionId,
) -> WorkflowResult<Vec<NodeExecution>> {
    let mut stmt = conn.prepare(
        "SELECT execution_id, node_id, attempt, node_kind, status, idempotency_key,
                input_json, output_json, error_json, started_at_ms, finished_at_ms
         FROM workflow_node_executions
         WHERE execution_id = ?1
         ORDER BY started_at_ms ASC, attempt ASC",
    )?;
    let rows = stmt.query_map(params![execution_id.as_str()], |r| {
        let status_s: String = r.get(4)?;
        Ok(NodeExecution {
            execution_id: WorkflowExecutionId::from_string(r.get::<_, String>(0)?).unwrap(),
            node_id: r.get(1)?,
            attempt: r.get(2)?,
            node_kind: r.get(3)?,
            status: NodeExecStatus::parse(&status_s).unwrap_or(NodeExecStatus::Pending),
            idempotency_key: r.get(5)?,
            input_json: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or(json!({})),
            output_json: r
                .get::<_, Option<String>>(7)?
                .and_then(|s| serde_json::from_str(&s).ok()),
            error_json: r
                .get::<_, Option<String>>(8)?
                .and_then(|s| serde_json::from_str(&s).ok()),
            started_at_ms: r.get(9)?,
            finished_at_ms: r.get(10)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}
