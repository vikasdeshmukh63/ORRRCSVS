//! Central Task Management Engine with DAG dependencies and lease ownership.

use std::collections::{HashMap, HashSet};

use agent_bus::{EventBus, EventKind};
use agent_storage::{
    AgentId, AgentStorage, NewOutboxEvent, ProjectId, TaskId, TaskLifecycleStatus, now_unix_ms,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use crate::error::{TaskError, TaskResult};
use crate::model::{
    CreateTaskRequest, LeaseReclaimReport, TaskDependency, TaskLease, TaskPriority, TaskRecord,
};

const DEFAULT_LEASE_TTL_MS: i64 = 30_000;

/// Persistent task engine coordinating status transitions, DAG readiness, and leases.
#[derive(Clone)]
pub struct TaskManager {
    storage: AgentStorage,
    bus: Option<EventBus>,
    max_delegation_depth: u8,
    default_lease_ttl_ms: i64,
}

impl TaskManager {
    pub fn new(storage: AgentStorage, bus: Option<EventBus>) -> Self {
        Self {
            storage,
            bus,
            max_delegation_depth: 4,
            default_lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
        }
    }

    pub fn with_max_delegation_depth(mut self, depth: u8) -> Self {
        self.max_delegation_depth = depth.max(1);
        self
    }

    pub fn with_lease_ttl_ms(mut self, ttl_ms: i64) -> Self {
        self.default_lease_ttl_ms = ttl_ms.max(1_000);
        self
    }

    pub fn storage(&self) -> &AgentStorage {
        &self.storage
    }

    pub async fn create_task(&self, request: CreateTaskRequest) -> TaskResult<TaskRecord> {
        if request.delegation_depth > self.max_delegation_depth {
            return Err(TaskError::MaxDelegationDepth {
                depth: request.delegation_depth,
                max: self.max_delegation_depth,
            });
        }
        if request.title.trim().is_empty() {
            return Err(TaskError::Invalid("task title must be non-empty".into()));
        }

        let storage = self.storage.clone();
        let bus = self.bus.clone();
        let max_depth = self.max_delegation_depth;
        storage
            .write_tx_err(move |tx| {
                for dep in &request.depends_on {
                    let exists: Option<String> = tx
                        .query_row(
                            "SELECT id FROM tasks WHERE id = ?1",
                            params![dep.as_str()],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if exists.is_none() {
                        return Err(TaskError::MissingDependency {
                            task_id: "(new)".into(),
                            depends_on: dep.to_string(),
                        });
                    }
                }

                if let Some(parent) = &request.parent_task_id {
                    let parent_depth: i64 = tx.query_row(
                        "SELECT delegation_depth FROM tasks WHERE id = ?1",
                        params![parent.as_str()],
                        |row| row.get(0),
                    )?;
                    if parent_depth as u8 >= max_depth {
                        return Err(TaskError::MaxDelegationDepth {
                            depth: parent_depth as u8 + 1,
                            max: max_depth,
                        });
                    }
                }

                let now = now_unix_ms();
                let id = TaskId::new();
                let initial = if request.depends_on.is_empty() {
                    TaskLifecycleStatus::Ready
                } else {
                    TaskLifecycleStatus::Blocked
                };

                tx.execute(
                    "INSERT INTO tasks (
                        id, project_id, conversation_id, parent_task_id, title, description,
                        priority, status, assigned_agent_id, lease_owner, lease_token, lease_expires_ms,
                        fencing_token, delegation_depth, retry_count, max_retries, progress_pct,
                        execution_plan_json, result_json, error_json, deadline_ms, created_at_ms, updated_at_ms
                    ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6,
                        ?7, ?8, ?9, NULL, NULL, NULL,
                        0, ?10, 0, ?11, 0,
                        ?12, NULL, NULL, ?13, ?14, ?14
                    )",
                    params![
                        id.as_str(),
                        request.project_id.as_str(),
                        request.conversation_id.as_ref().map(|c| c.as_str().to_owned()),
                        request.parent_task_id.as_ref().map(|p| p.as_str().to_owned()),
                        request.title,
                        request.description,
                        request.priority.as_i64(),
                        initial.as_str(),
                        request.assigned_agent_id.as_ref().map(|a| a.as_str().to_owned()),
                        request.delegation_depth as i64,
                        request.max_retries as i64,
                        request.execution_plan.to_string(),
                        request.deadline_ms,
                        now,
                    ],
                )?;

                for dep in &request.depends_on {
                    tx.execute(
                        "INSERT INTO task_dependencies (task_id, depends_on_task_id, dependency_kind, satisfied_at_ms, created_at_ms)
                         VALUES (?1, ?2, 'finish_to_start', NULL, ?3)",
                        params![id.as_str(), dep.as_str(), now],
                    )?;
                }

                detect_cycle_tx(tx, &id)?;

                let record = load_task_tx(tx, &id)?.expect("just inserted");
                emit_task_event(tx, &bus, EventKind::TaskCreated, &record, json!({
                    "status": record.status.as_str(),
                    "title": record.title,
                }))?;
                Ok(record)
            })
            .await
    }

    pub async fn get_task(&self, task_id: &TaskId) -> TaskResult<Option<TaskRecord>> {
        let id = task_id.clone();
        self.storage
            .read_err(move |conn| load_task_conn(conn, &id))
            .await
    }

    pub async fn list_tasks(
        &self,
        project_id: &ProjectId,
        status: Option<TaskLifecycleStatus>,
        limit: usize,
    ) -> TaskResult<Vec<TaskRecord>> {
        let project = project_id.clone();
        let limit = limit.max(1).min(1_000);
        self.storage
            .read_err(move |conn| {
                let ids: Vec<TaskId> = if let Some(st) = status {
                    let mut stmt = conn.prepare(
                        "SELECT id FROM tasks WHERE project_id = ?1 AND status = ?2
                         ORDER BY priority DESC, created_at_ms ASC LIMIT ?3",
                    )?;
                    stmt.query_map(
                        params![project.as_str(), st.as_str(), limit as i64],
                        |row| row.get::<_, String>(0),
                    )?
                    .filter_map(|r| r.ok())
                    .filter_map(|s| TaskId::from_string(s).ok())
                    .collect()
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT id FROM tasks WHERE project_id = ?1
                         ORDER BY priority DESC, created_at_ms ASC LIMIT ?2",
                    )?;
                    stmt.query_map(params![project.as_str(), limit as i64], |row| {
                        row.get::<_, String>(0)
                    })?
                    .filter_map(|r| r.ok())
                    .filter_map(|s| TaskId::from_string(s).ok())
                    .collect()
                };
                let mut out = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Some(rec) = load_task_conn(conn, &id)? {
                        out.push(rec);
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn list_dependencies(&self, task_id: &TaskId) -> TaskResult<Vec<TaskDependency>> {
        let id = task_id.clone();
        self.storage
            .read_err(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT task_id, depends_on_task_id, dependency_kind, satisfied_at_ms, created_at_ms
                     FROM task_dependencies WHERE task_id = ?1",
                )?;
                let rows = stmt.query_map(params![id.as_str()], |row| {
                    Ok(TaskDependency {
                        task_id: TaskId::from_string(row.get::<_, String>(0)?).map_err(|e| {
                            rusqlite::Error::ToSqlConversionFailure(Box::new(e))
                        })?,
                        depends_on_task_id: TaskId::from_string(row.get::<_, String>(1)?)
                            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
                        dependency_kind: row.get(2)?,
                        satisfied_at_ms: row.get(3)?,
                        created_at_ms: row.get(4)?,
                    })
                })?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(TaskError::from)?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn add_dependency(
        &self,
        task_id: &TaskId,
        depends_on: &TaskId,
    ) -> TaskResult<()> {
        if task_id == depends_on {
            return Err(TaskError::Invalid(
                "a task cannot depend on itself".into(),
            ));
        }
        let task_id = task_id.clone();
        let depends_on = depends_on.clone();
        let bus = self.bus.clone();
        self.storage
            .write_tx_err(move |tx| {
                let task = load_task_tx(tx, &task_id)?
                    .ok_or_else(|| StorageNotFound::task(task_id.as_str()))?;
                let _dep = load_task_tx(tx, &depends_on)?
                    .ok_or_else(|| TaskError::MissingDependency {
                        task_id: task_id.to_string(),
                        depends_on: depends_on.to_string(),
                    })?;
                let now = now_unix_ms();
                tx.execute(
                    "INSERT OR IGNORE INTO task_dependencies
                     (task_id, depends_on_task_id, dependency_kind, satisfied_at_ms, created_at_ms)
                     VALUES (?1, ?2, 'finish_to_start', NULL, ?3)",
                    params![task_id.as_str(), depends_on.as_str(), now],
                )?;
                detect_cycle_tx(tx, &task_id)?;
                if !task.status.is_terminal() && task.status != TaskLifecycleStatus::Blocked {
                    task.status.ensure_transition(TaskLifecycleStatus::Blocked)?;
                    set_status_tx(tx, &task_id, TaskLifecycleStatus::Blocked, now)?;
                }
                let _ = bus;
                Ok(())
            })
            .await
    }

    pub async fn transition(
        &self,
        task_id: &TaskId,
        next: TaskLifecycleStatus,
    ) -> TaskResult<TaskRecord> {
        let task_id = task_id.clone();
        let bus = self.bus.clone();
        self.storage
            .write_tx_err(move |tx| {
                let mut task = load_task_tx(tx, &task_id)?
                    .ok_or_else(|| StorageNotFound::task(task_id.as_str()))?;
                task.status.ensure_transition(next)?;
                let now = now_unix_ms();
                set_status_tx(tx, &task_id, next, now)?;
                task.status = next;
                task.updated_at_ms = now;
                if next == TaskLifecycleStatus::Completed {
                    mark_dependents_satisfied_tx(tx, &task_id, now)?;
                    emit_task_event(tx, &bus, EventKind::TaskCompleted, &task, json!({
                        "status": next.as_str(),
                    }))?;
                } else if next == TaskLifecycleStatus::Failed {
                    emit_task_event(tx, &bus, EventKind::TaskFailed, &task, json!({
                        "status": next.as_str(),
                    }))?;
                }
                Ok(task)
            })
            .await
    }

    pub async fn assign_agent(
        &self,
        task_id: &TaskId,
        agent_id: &AgentId,
    ) -> TaskResult<TaskRecord> {
        let task_id = task_id.clone();
        let agent_id = agent_id.clone();
        let bus = self.bus.clone();
        self.storage
            .write_tx_err(move |tx| {
                let mut task = load_task_tx(tx, &task_id)?
                    .ok_or_else(|| StorageNotFound::task(task_id.as_str()))?;
                let now = now_unix_ms();
                tx.execute(
                    "UPDATE tasks SET assigned_agent_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params![agent_id.as_str(), now, task_id.as_str()],
                )?;
                task.assigned_agent_id = Some(agent_id.clone());
                task.updated_at_ms = now;
                if matches!(
                    task.status,
                    TaskLifecycleStatus::Inbox | TaskLifecycleStatus::Queued | TaskLifecycleStatus::Planning
                ) {
                    let next = if has_unsatisfied_deps_tx(tx, &task_id)? {
                        TaskLifecycleStatus::Blocked
                    } else {
                        TaskLifecycleStatus::Ready
                    };
                    if task.status.can_transition_to(next) {
                        set_status_tx(tx, &task_id, next, now)?;
                        task.status = next;
                    }
                }
                emit_task_event(tx, &bus, EventKind::TaskAssigned, &task, json!({
                    "agent_id": agent_id.as_str(),
                    "status": task.status.as_str(),
                }))?;
                Ok(task)
            })
            .await
    }

    /// Promotes blocked tasks whose dependencies are all completed into `ready`.
    pub async fn resolve_ready(&self, project_id: &ProjectId) -> TaskResult<Vec<TaskId>> {
        let project_id = project_id.clone();
        self.storage
            .write_tx_err(move |tx| {
                let now = now_unix_ms();
                let mut stmt = tx.prepare(
                    "SELECT id FROM tasks WHERE project_id = ?1 AND status = 'blocked'",
                )?;
                let blocked: Vec<String> = stmt
                    .query_map(params![project_id.as_str()], |row| row.get(0))?
                    .filter_map(|r| r.ok())
                    .collect();
                drop(stmt);

                let mut promoted = Vec::new();
                for id_str in blocked {
                    let id = TaskId::from_string(id_str)?;
                    if !has_unsatisfied_deps_tx(tx, &id)? {
                        set_status_tx(tx, &id, TaskLifecycleStatus::Ready, now)?;
                        promoted.push(id);
                    }
                }
                Ok(promoted)
            })
            .await
    }

    pub async fn acquire_lease(
        &self,
        task_id: &TaskId,
        owner: impl Into<String>,
    ) -> TaskResult<(TaskRecord, TaskLease)> {
        let owner = owner.into();
        let task_id = task_id.clone();
        let ttl = self.default_lease_ttl_ms;
        self.storage
            .write_tx_err(move |tx| {
                let mut task = load_task_tx(tx, &task_id)?
                    .ok_or_else(|| StorageNotFound::task(task_id.as_str()))?;
                if task.status != TaskLifecycleStatus::Ready
                    && task.status != TaskLifecycleStatus::Running
                {
                    return Err(TaskError::NotReady {
                        task_id: task_id.to_string(),
                        reason: format!("status is `{}`", task.status.as_str()),
                    });
                }
                if has_unsatisfied_deps_tx(tx, &task_id)? {
                    return Err(TaskError::NotReady {
                        task_id: task_id.to_string(),
                        reason: "unsatisfied dependencies".into(),
                    });
                }
                let now = now_unix_ms();
                if let Some(lease) = &task.lease {
                    if !lease.is_expired(now) && lease.owner != owner {
                        return Err(TaskError::LeaseMismatch {
                            task_id: task_id.to_string(),
                            expected: lease.owner.clone(),
                            got: owner,
                        });
                    }
                }
                let fencing = task.fencing_token.saturating_add(1);
                let mut lease = TaskLease::mint(owner, ttl);
                lease.fencing_token = fencing;
                tx.execute(
                    "UPDATE tasks SET status = ?1, lease_owner = ?2, lease_token = ?3,
                     lease_expires_ms = ?4, fencing_token = ?5, updated_at_ms = ?6
                     WHERE id = ?7",
                    params![
                        TaskLifecycleStatus::Running.as_str(),
                        lease.owner,
                        lease.token,
                        lease.expires_ms,
                        fencing,
                        now,
                        task_id.as_str(),
                    ],
                )?;
                task.status = TaskLifecycleStatus::Running;
                task.lease = Some(lease.clone());
                task.fencing_token = fencing;
                task.updated_at_ms = now;
                Ok((task, lease))
            })
            .await
    }

    pub async fn renew_lease(
        &self,
        task_id: &TaskId,
        lease_token: &str,
        fencing_token: i64,
    ) -> TaskResult<TaskLease> {
        let task_id = task_id.clone();
        let lease_token = lease_token.to_owned();
        let ttl = self.default_lease_ttl_ms;
        self.storage
            .write_tx_err(move |tx| {
                let task = load_task_tx(tx, &task_id)?
                    .ok_or_else(|| StorageNotFound::task(task_id.as_str()))?;
                let Some(lease) = task.lease else {
                    return Err(TaskError::LeaseMismatch {
                        task_id: task_id.to_string(),
                        expected: "(none)".into(),
                        got: lease_token,
                    });
                };
                if lease.token != lease_token {
                    return Err(TaskError::LeaseMismatch {
                        task_id: task_id.to_string(),
                        expected: lease.token,
                        got: lease_token,
                    });
                }
                if task.fencing_token != fencing_token {
                    return Err(TaskError::FencingMismatch {
                        task_id: task_id.to_string(),
                        expected: task.fencing_token,
                        got: fencing_token,
                    });
                }
                let now = now_unix_ms();
                let expires = now.saturating_add(ttl);
                tx.execute(
                    "UPDATE tasks SET lease_expires_ms = ?1, updated_at_ms = ?1 WHERE id = ?2",
                    params![expires, task_id.as_str()],
                )?;
                Ok(TaskLease {
                    owner: lease.owner,
                    token: lease.token,
                    expires_ms: expires,
                    fencing_token,
                })
            })
            .await
    }

    pub async fn complete_task(
        &self,
        task_id: &TaskId,
        lease_token: &str,
        result: Value,
    ) -> TaskResult<TaskRecord> {
        self.finish_with_lease(task_id, lease_token, TaskLifecycleStatus::Completed, Some(result), None)
            .await
    }

    pub async fn fail_task(
        &self,
        task_id: &TaskId,
        lease_token: &str,
        error: Value,
    ) -> TaskResult<TaskRecord> {
        self.finish_with_lease(task_id, lease_token, TaskLifecycleStatus::Failed, None, Some(error))
            .await
    }

    pub async fn cancel_task(&self, task_id: &TaskId, reason: &str) -> TaskResult<TaskRecord> {
        let task_id = task_id.clone();
        let reason = reason.to_owned();
        let bus = self.bus.clone();
        self.storage
            .write_tx_err(move |tx| {
                let mut task = load_task_tx(tx, &task_id)?
                    .ok_or_else(|| StorageNotFound::task(task_id.as_str()))?;
                if task.is_terminal() {
                    return Ok(task);
                }
                task.status.ensure_transition(TaskLifecycleStatus::Cancelled)?;
                let now = now_unix_ms();
                tx.execute(
                    "UPDATE tasks SET status = 'cancelled', error_json = ?1,
                     lease_owner = NULL, lease_token = NULL, lease_expires_ms = NULL,
                     updated_at_ms = ?2 WHERE id = ?3",
                    params![json!({ "reason": reason }).to_string(), now, task_id.as_str()],
                )?;
                task.status = TaskLifecycleStatus::Cancelled;
                task.updated_at_ms = now;
                task.lease = None;
                emit_task_event(tx, &bus, EventKind::Custom("task.cancelled".into()), &task, json!({
                    "reason": reason,
                }))?;
                Ok(task)
            })
            .await
    }

    pub async fn reclaim_expired_leases(&self, now_ms: Option<i64>) -> TaskResult<LeaseReclaimReport> {
        let now = now_ms.unwrap_or_else(now_unix_ms);
        self.storage
            .write_tx_err(move |tx| {
                let mut stmt = tx.prepare(
                    "SELECT id FROM tasks
                     WHERE status = 'running'
                       AND lease_expires_ms IS NOT NULL
                       AND lease_expires_ms <= ?1",
                )?;
                let ids: Vec<String> = stmt
                    .query_map(params![now], |row| row.get(0))?
                    .filter_map(|r| r.ok())
                    .collect();
                drop(stmt);

                let mut reclaimed = Vec::new();
                for id_str in ids {
                    let id = TaskId::from_string(id_str)?;
                    tx.execute(
                        "UPDATE tasks SET status = 'ready', lease_owner = NULL, lease_token = NULL,
                         lease_expires_ms = NULL, retry_count = retry_count + 1, updated_at_ms = ?1
                         WHERE id = ?2",
                        params![now, id.as_str()],
                    )?;
                    reclaimed.push(id);
                }
                Ok(LeaseReclaimReport {
                    reclaimed_task_ids: reclaimed,
                })
            })
            .await
    }

    /// Reconstructs a minimal context snapshot for resuming a task after restart.
    pub async fn reconstruct_context(&self, task_id: &TaskId) -> TaskResult<Value> {
        let task = self
            .get_task(task_id)
            .await?
            .ok_or_else(|| StorageNotFound::task(task_id.as_str()))?;
        let deps = self.list_dependencies(task_id).await?;
        let mut dep_summaries = Vec::new();
        for dep in deps {
            if let Some(dep_task) = self.get_task(&dep.depends_on_task_id).await? {
                dep_summaries.push(json!({
                    "task_id": dep_task.id.as_str(),
                    "title": dep_task.title,
                    "status": dep_task.status.as_str(),
                    "result": dep_task.result,
                }));
            }
        }
        Ok(json!({
            "task": {
                "id": task.id.as_str(),
                "title": task.title,
                "description": task.description,
                "status": task.status.as_str(),
                "assigned_agent_id": task.assigned_agent_id.as_ref().map(|a| a.as_str().to_owned()),
                "delegation_depth": task.delegation_depth,
                "execution_plan": task.execution_plan,
                "progress_pct": task.progress_pct,
                "retry_count": task.retry_count,
            },
            "dependencies": dep_summaries,
            "reconstructed_at_ms": now_unix_ms(),
        }))
    }

    async fn finish_with_lease(
        &self,
        task_id: &TaskId,
        lease_token: &str,
        status: TaskLifecycleStatus,
        result: Option<Value>,
        error: Option<Value>,
    ) -> TaskResult<TaskRecord> {
        let task_id = task_id.clone();
        let lease_token = lease_token.to_owned();
        let bus = self.bus.clone();
        self.storage
            .write_tx_err(move |tx| {
                let mut task = load_task_tx(tx, &task_id)?
                    .ok_or_else(|| StorageNotFound::task(task_id.as_str()))?;
                let Some(lease) = &task.lease else {
                    return Err(TaskError::LeaseMismatch {
                        task_id: task_id.to_string(),
                        expected: "(none)".into(),
                        got: lease_token,
                    });
                };
                if lease.token != lease_token {
                    return Err(TaskError::LeaseMismatch {
                        task_id: task_id.to_string(),
                        expected: lease.token.clone(),
                        got: lease_token,
                    });
                }
                task.status.ensure_transition(status)?;
                let now = now_unix_ms();
                let result_json = result.as_ref().map(|v| v.to_string());
                let error_json = error.as_ref().map(|v| v.to_string());
                tx.execute(
                    "UPDATE tasks SET status = ?1, result_json = COALESCE(?2, result_json),
                     error_json = COALESCE(?3, error_json), progress_pct = CASE WHEN ?1 = 'completed' THEN 100 ELSE progress_pct END,
                     lease_owner = NULL, lease_token = NULL, lease_expires_ms = NULL, updated_at_ms = ?4
                     WHERE id = ?5",
                    params![
                        status.as_str(),
                        result_json,
                        error_json,
                        now,
                        task_id.as_str(),
                    ],
                )?;
                task.status = status;
                task.result = result;
                task.error = error;
                task.lease = None;
                task.updated_at_ms = now;
                if status == TaskLifecycleStatus::Completed {
                    mark_dependents_satisfied_tx(tx, &task_id, now)?;
                    emit_task_event(tx, &bus, EventKind::TaskCompleted, &task, json!({
                        "status": status.as_str(),
                    }))?;
                } else if status == TaskLifecycleStatus::Failed {
                    emit_task_event(tx, &bus, EventKind::TaskFailed, &task, json!({
                        "status": status.as_str(),
                    }))?;
                }
                Ok(task)
            })
            .await
    }
}

/// Local helper mapping StorageError::NotFound into TaskError.
struct StorageNotFound;

impl StorageNotFound {
    fn task(id: &str) -> TaskError {
        TaskError::Storage(agent_storage::StorageError::NotFound {
            entity: "task",
            id: id.to_owned(),
        })
    }
}

fn emit_task_event(
    tx: &Transaction<'_>,
    bus: &Option<EventBus>,
    kind: EventKind,
    task: &TaskRecord,
    payload: Value,
) -> TaskResult<()> {
    let Some(bus) = bus else {
        return Ok(());
    };
    let mut event = NewOutboxEvent::new(kind.as_str(), "task", task.id.as_str(), payload)
        .with_project(task.project_id.as_str());
    event.created_at_ms = now_unix_ms();
    bus.record_in_tx(tx, &event)?;
    Ok(())
}

fn set_status_tx(
    tx: &Transaction<'_>,
    task_id: &TaskId,
    status: TaskLifecycleStatus,
    now: i64,
) -> TaskResult<()> {
    tx.execute(
        "UPDATE tasks SET status = ?1, updated_at_ms = ?2 WHERE id = ?3",
        params![status.as_str(), now, task_id.as_str()],
    )?;
    Ok(())
}

fn has_unsatisfied_deps_tx(tx: &Transaction<'_>, task_id: &TaskId) -> TaskResult<bool> {
    let count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM task_dependencies d
         JOIN tasks t ON t.id = d.depends_on_task_id
         WHERE d.task_id = ?1 AND t.status <> 'completed'",
        params![task_id.as_str()],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn mark_dependents_satisfied_tx(
    tx: &Transaction<'_>,
    completed_id: &TaskId,
    now: i64,
) -> TaskResult<()> {
    tx.execute(
        "UPDATE task_dependencies SET satisfied_at_ms = ?1
         WHERE depends_on_task_id = ?2 AND satisfied_at_ms IS NULL",
        params![now, completed_id.as_str()],
    )?;

    let mut stmt = tx.prepare(
        "SELECT task_id FROM task_dependencies WHERE depends_on_task_id = ?1",
    )?;
    let dependents: Vec<String> = stmt
        .query_map(params![completed_id.as_str()], |row| row.get(0))?
        .filter_map(|r| r.ok())
        .collect();
    drop(stmt);

    for dep_id in dependents {
        let id = TaskId::from_string(dep_id)?;
        let status: String = tx.query_row(
            "SELECT status FROM tasks WHERE id = ?1",
            params![id.as_str()],
            |row| row.get(0),
        )?;
        if status == "blocked" && !has_unsatisfied_deps_tx(tx, &id)? {
            set_status_tx(tx, &id, TaskLifecycleStatus::Ready, now)?;
        }
    }
    Ok(())
}

fn detect_cycle_tx(tx: &Transaction<'_>, start: &TaskId) -> TaskResult<()> {
    let mut graph: HashMap<String, Vec<String>> = HashMap::new();
    let mut stmt = tx.prepare(
        "SELECT task_id, depends_on_task_id FROM task_dependencies",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (task, dep) = row?;
        graph.entry(task).or_default().push(dep);
    }
    drop(stmt);

    fn dfs(
        node: &str,
        graph: &HashMap<String, Vec<String>>,
        visiting: &mut HashSet<String>,
        visited: &mut HashSet<String>,
        root: &str,
    ) -> TaskResult<()> {
        if visited.contains(node) {
            return Ok(());
        }
        if !visiting.insert(node.to_owned()) {
            return Err(TaskError::DependencyCycle {
                task_id: root.to_owned(),
                via: node.to_owned(),
            });
        }
        if let Some(deps) = graph.get(node) {
            for dep in deps {
                dfs(dep, graph, visiting, visited, root)?;
            }
        }
        visiting.remove(node);
        visited.insert(node.to_owned());
        Ok(())
    }

    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();
    dfs(start.as_str(), &graph, &mut visiting, &mut visited, start.as_str())
}

fn load_task_tx(tx: &Transaction<'_>, id: &TaskId) -> TaskResult<Option<TaskRecord>> {
    load_task_conn(tx, id)
}

fn load_task_conn(conn: &Connection, id: &TaskId) -> TaskResult<Option<TaskRecord>> {
    let row = conn
        .query_row(
            "SELECT id, project_id, conversation_id, parent_task_id, title, description,
                    priority, status, assigned_agent_id, lease_owner, lease_token, lease_expires_ms,
                    fencing_token, delegation_depth, retry_count, max_retries, progress_pct,
                    execution_plan_json, result_json, error_json, deadline_ms, created_at_ms, updated_at_ms
             FROM tasks WHERE id = ?1",
            params![id.as_str()],
            |row| {
                let lease_owner: Option<String> = row.get(9)?;
                let lease_token: Option<String> = row.get(10)?;
                let lease_expires: Option<i64> = row.get(11)?;
                let fencing: i64 = row.get(12)?;
                let lease = match (lease_owner, lease_token, lease_expires) {
                    (Some(owner), Some(token), Some(expires_ms)) => Some(TaskLease {
                        owner,
                        token,
                        expires_ms,
                        fencing_token: fencing,
                    }),
                    _ => None,
                };
                let plan_raw: String = row.get(17)?;
                let result_raw: Option<String> = row.get(18)?;
                let error_raw: Option<String> = row.get(19)?;
                Ok(TaskRecord {
                    id: TaskId::from_string(row.get::<_, String>(0)?).map_err(|e| {
                        rusqlite::Error::ToSqlConversionFailure(Box::new(e))
                    })?,
                    project_id: ProjectId::from_string(row.get::<_, String>(1)?).map_err(|e| {
                        rusqlite::Error::ToSqlConversionFailure(Box::new(e))
                    })?,
                    conversation_id: row
                        .get::<_, Option<String>>(2)?
                        .map(agent_storage::ConversationId::from_string)
                        .transpose()
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
                    parent_task_id: row
                        .get::<_, Option<String>>(3)?
                        .map(TaskId::from_string)
                        .transpose()
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
                    title: row.get(4)?,
                    description: row.get(5)?,
                    priority: TaskPriority::from_i64(row.get(6)?),
                    status: TaskLifecycleStatus::from_str_row(row.get::<_, String>(7)?)?,
                    assigned_agent_id: row
                        .get::<_, Option<String>>(8)?
                        .map(AgentId::from_string)
                        .transpose()
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
                    lease,
                    fencing_token: fencing,
                    delegation_depth: row.get::<_, i64>(13)? as u8,
                    retry_count: row.get::<_, i64>(14)? as u32,
                    max_retries: row.get::<_, i64>(15)? as u32,
                    progress_pct: row.get::<_, i64>(16)? as u8,
                    execution_plan: serde_json::from_str(&plan_raw).unwrap_or(Value::Null),
                    result: result_raw.and_then(|s| serde_json::from_str(&s).ok()),
                    error: error_raw.and_then(|s| serde_json::from_str(&s).ok()),
                    deadline_ms: row.get(20)?,
                    created_at_ms: row.get(21)?,
                    updated_at_ms: row.get(22)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

trait FromStrRow {
    fn from_str_row(s: String) -> Result<Self, rusqlite::Error>
    where
        Self: Sized;
}

impl FromStrRow for TaskLifecycleStatus {
    fn from_str_row(s: String) -> Result<Self, rusqlite::Error> {
        s.parse()
            .map_err(|e: agent_storage::StorageError| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(e))
            })
    }
}

