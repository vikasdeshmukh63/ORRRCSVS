//! Two-phase tool execution intent log + non-idempotent external action classifier.

use agent_storage::{
    AgentId, AgentStorage, ExecutionSessionId, ProjectId, TaskId, now_unix_ms,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::{RecoveryError, RecoveryResult};

/// Tools whose incomplete runs must never auto-replay after a crash.
const FORCE_NON_IDEMPOTENT_PREFIXES: &[&str] = &[
    "git_write",
    "computer.",
    "browser.submit",
    "http.post",
    "run_terminal",
    "run_terminal_cmd",
    "shell.",
    "payment.",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    AmbiguousCrash,
}

impl ToolExecStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::AmbiguousCrash => "ambiguous_crash",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "ambiguous_crash" => Some(Self::AmbiguousCrash),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolExecutionRecord {
    pub id: String,
    pub project_id: ProjectId,
    pub session_id: Option<String>,
    pub task_id: Option<TaskId>,
    pub agent_id: Option<AgentId>,
    pub tool_id: String,
    pub tool_name: String,
    pub idempotency_key: String,
    pub status: ToolExecStatus,
    pub is_idempotent: bool,
    pub side_effect_committed: bool,
    pub args_redacted_json: Value,
    pub output_summary_json: Option<Value>,
    pub error_text: Option<String>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct BeginToolExecution {
    pub project_id: ProjectId,
    pub tool_name: String,
    pub idempotency_key: String,
    pub args_redacted: Value,
    pub session_id: Option<ExecutionSessionId>,
    pub task_id: Option<TaskId>,
    pub agent_id: Option<AgentId>,
    pub is_idempotent: Option<bool>,
}

/// Returns true when the tool name is treated as externally destructive.
pub fn is_forced_non_idempotent(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    FORCE_NON_IDEMPOTENT_PREFIXES.iter().any(|p| {
        lower == *p || lower.starts_with(p) || lower.starts_with(&format!("{p}."))
    })
}

/// Two-phase intent log for tool invocations.
#[derive(Clone)]
pub struct ToolIntentLog {
    storage: AgentStorage,
}

impl ToolIntentLog {
    pub fn new(storage: AgentStorage) -> Self {
        Self { storage }
    }

    pub fn storage(&self) -> &AgentStorage {
        &self.storage
    }

    /// Ensure a tool_registry row exists (creates a minimal entry when missing).
    pub async fn ensure_registered(
        &self,
        name: &str,
        category: &str,
        is_idempotent: bool,
    ) -> RecoveryResult<String> {
        let name = name.to_owned();
        let category = category.to_owned();
        let storage = self.storage.clone();
        storage
            .write_tx_err(move |tx| {
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT tool_id FROM tool_registry WHERE name = ?1",
                        params![name],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(id) = existing {
                    tx.execute(
                        "UPDATE tool_registry SET is_idempotent = ?1, updated_at_ms = ?2 WHERE tool_id = ?3",
                        params![if is_idempotent { 1 } else { 0 }, now_unix_ms(), id],
                    )?;
                    return Ok::<String, RecoveryError>(id);
                }
                let id = Uuid::new_v4().to_string();
                let now = now_unix_ms();
                let cat = match category.as_str() {
                    "filesystem" | "terminal" | "computer" | "browser" | "git"
                    | "communication" | "external" => category,
                    _ => "external".into(),
                };
                tx.execute(
                    "INSERT INTO tool_registry (
                        tool_id, name, category, description, input_schema_json, output_schema_json,
                        permission_requirement, is_idempotent, timeout_ms, retry_policy_json,
                        resource_limits_json, enabled, updated_at_ms
                    ) VALUES (?1, ?2, ?3, ?4, '{}', '{}', 'allow', ?5, 30000, '{}', '{}', 1, ?6)",
                    params![
                        id,
                        name,
                        cat,
                        format!("Auto-registered tool `{name}`"),
                        if is_idempotent { 1 } else { 0 },
                        now,
                    ],
                )?;
                Ok(id)
            })
            .await
    }

    /// Phase 1: record intent before side effects.
    pub async fn begin(&self, req: BeginToolExecution) -> RecoveryResult<ToolExecutionRecord> {
        let forced = is_forced_non_idempotent(&req.tool_name);
        let idempotent = if forced {
            false
        } else {
            req.is_idempotent.unwrap_or(true)
        };
        let category = infer_category(&req.tool_name);
        let tool_id = self
            .ensure_registered(&req.tool_name, category, idempotent)
            .await?;

        let storage = self.storage.clone();
        storage
            .write_tx_err(move |tx| {
                // Dedup: return existing row for the same idempotency key.
                if let Some(existing) = load_tool_exec_by_key_tx(tx, &req.idempotency_key)? {
                    return Ok(existing);
                }
                let id = Uuid::new_v4().to_string();
                let now = now_unix_ms();
                tx.execute(
                    "INSERT INTO tool_executions (
                        id, project_id, session_id, task_id, agent_id, tool_id,
                        idempotency_key, status, is_idempotent, side_effect_committed,
                        args_redacted_json, output_summary_json, error_text,
                        duration_ms, started_at_ms, finished_at_ms
                    ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6,
                        ?7, 'running', ?8, 0,
                        ?9, NULL, NULL,
                        NULL, ?10, NULL
                    )",
                    params![
                        id,
                        req.project_id.as_str(),
                        req.session_id.as_ref().map(|s| s.as_str().to_owned()),
                        req.task_id.as_ref().map(|t| t.as_str().to_owned()),
                        req.agent_id.as_ref().map(|a| a.as_str().to_owned()),
                        tool_id,
                        req.idempotency_key,
                        if idempotent { 1 } else { 0 },
                        req.args_redacted.to_string(),
                        now,
                    ],
                )?;
                load_tool_exec_tx(tx, &id)?
                    .ok_or_else(|| RecoveryError::Invalid("insert vanished".into()))
            })
            .await
    }

    /// Phase 2a: mark that the external side effect was committed (before final status).
    pub async fn commit_side_effect(&self, tool_execution_id: &str) -> RecoveryResult<()> {
        let id = tool_execution_id.to_owned();
        let storage = self.storage.clone();
        storage
            .write_tx_err(move |tx| {
                let n = tx.execute(
                    "UPDATE tool_executions SET side_effect_committed = 1
                     WHERE id = ?1 AND status = 'running'",
                    params![id],
                )?;
                if n == 0 {
                    return Err(RecoveryError::ToolExecutionNotFound {
                        tool_execution_id: id,
                    });
                }
                Ok::<(), RecoveryError>(())
            })
            .await
    }

    pub async fn complete_success(
        &self,
        tool_execution_id: &str,
        output: Value,
    ) -> RecoveryResult<ToolExecutionRecord> {
        self.finish(tool_execution_id, ToolExecStatus::Succeeded, Some(output), None)
            .await
    }

    pub async fn complete_failure(
        &self,
        tool_execution_id: &str,
        error: impl Into<String>,
    ) -> RecoveryResult<ToolExecutionRecord> {
        self.finish(
            tool_execution_id,
            ToolExecStatus::Failed,
            None,
            Some(error.into()),
        )
        .await
    }

    async fn finish(
        &self,
        tool_execution_id: &str,
        status: ToolExecStatus,
        output: Option<Value>,
        error: Option<String>,
    ) -> RecoveryResult<ToolExecutionRecord> {
        let id = tool_execution_id.to_owned();
        let storage = self.storage.clone();
        storage
            .write_tx_err(move |tx| {
                let started: i64 = tx.query_row(
                    "SELECT started_at_ms FROM tool_executions WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                let now = now_unix_ms();
                let n = tx.execute(
                    "UPDATE tool_executions
                     SET status = ?1,
                         side_effect_committed = CASE WHEN ?1 = 'succeeded' THEN 1 ELSE side_effect_committed END,
                         output_summary_json = ?2,
                         error_text = ?3,
                         duration_ms = ?4,
                         finished_at_ms = ?5
                     WHERE id = ?6",
                    params![
                        status.as_str(),
                        output.as_ref().map(|v| v.to_string()),
                        error,
                        now - started,
                        now,
                        id,
                    ],
                )?;
                if n == 0 {
                    return Err(RecoveryError::ToolExecutionNotFound {
                        tool_execution_id: id,
                    });
                }
                load_tool_exec_tx(tx, &id)?
                    .ok_or_else(|| RecoveryError::Invalid("missing after update".into()))
            })
            .await
    }

    pub async fn get(&self, tool_execution_id: &str) -> RecoveryResult<Option<ToolExecutionRecord>> {
        let id = tool_execution_id.to_owned();
        self.storage
            .read_err(move |conn| load_tool_exec_conn(conn, &id))
            .await
    }

    pub async fn open_session(
        &self,
        project_id: &ProjectId,
        worker_pid: i64,
        task_id: Option<&TaskId>,
        lease_ttl_ms: i64,
    ) -> RecoveryResult<ExecutionSessionId> {
        let project_id = project_id.clone();
        let task_id = task_id.cloned();
        let storage = self.storage.clone();
        storage
            .write_tx_err(move |tx| {
                let id = ExecutionSessionId::new();
                let now = now_unix_ms();
                let expires = now + lease_ttl_ms.max(1);
                tx.execute(
                    "INSERT INTO execution_sessions (
                        id, project_id, agent_id, task_id, worker_pid, runtime_kind, status,
                        lease_heartbeat_ms, lease_expires_ms, metadata_json, started_at_ms, ended_at_ms
                    ) VALUES (?1, ?2, NULL, ?3, ?4, 'in_process', 'active', ?5, ?6, '{}', ?5, NULL)",
                    params![
                        id.as_str(),
                        project_id.as_str(),
                        task_id.as_ref().map(|t| t.as_str().to_owned()),
                        worker_pid,
                        now,
                        expires,
                    ],
                )?;
                Ok::<ExecutionSessionId, RecoveryError>(id)
            })
            .await
    }
}

fn infer_category(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("computer") {
        "computer"
    } else if lower.starts_with("browser") {
        "browser"
    } else if lower.starts_with("run_terminal") || lower.starts_with("shell") {
        "terminal"
    } else if lower.starts_with("git") {
        "git"
    } else if lower.starts_with("http") {
        "external"
    } else {
        "external"
    }
}

pub(crate) fn load_tool_exec_tx(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
) -> RecoveryResult<Option<ToolExecutionRecord>> {
    load_tool_exec_conn(tx, id)
}

pub(crate) fn load_tool_exec_by_key_tx(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
) -> RecoveryResult<Option<ToolExecutionRecord>> {
    let id: Option<String> = tx
        .query_row(
            "SELECT id FROM tool_executions WHERE idempotency_key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()?;
    match id {
        Some(id) => load_tool_exec_tx(tx, &id),
        None => Ok(None),
    }
}

pub(crate) fn load_tool_exec_conn(
    conn: &rusqlite::Connection,
    id: &str,
) -> RecoveryResult<Option<ToolExecutionRecord>> {
    let row = conn
        .query_row(
            "SELECT te.id, te.project_id, te.session_id, te.task_id, te.agent_id, te.tool_id,
                    tr.name, te.idempotency_key, te.status, te.is_idempotent, te.side_effect_committed,
                    te.args_redacted_json, te.output_summary_json, te.error_text,
                    te.started_at_ms, te.finished_at_ms
             FROM tool_executions te
             JOIN tool_registry tr ON tr.tool_id = te.tool_id
             WHERE te.id = ?1",
            params![id],
            |r| {
                let status_s: String = r.get(8)?;
                Ok(ToolExecutionRecord {
                    id: r.get(0)?,
                    project_id: ProjectId::from_string(r.get::<_, String>(1)?).unwrap(),
                    session_id: r.get(2)?,
                    task_id: r
                        .get::<_, Option<String>>(3)?
                        .and_then(|s| TaskId::from_string(s).ok()),
                    agent_id: r
                        .get::<_, Option<String>>(4)?
                        .and_then(|s| AgentId::from_string(s).ok()),
                    tool_id: r.get(5)?,
                    tool_name: r.get(6)?,
                    idempotency_key: r.get(7)?,
                    status: ToolExecStatus::parse(&status_s).unwrap_or(ToolExecStatus::Running),
                    is_idempotent: r.get::<_, i64>(9)? != 0,
                    side_effect_committed: r.get::<_, i64>(10)? != 0,
                    args_redacted_json: serde_json::from_str(&r.get::<_, String>(11)?)
                        .unwrap_or(json!({})),
                    output_summary_json: r
                        .get::<_, Option<String>>(12)?
                        .and_then(|s| serde_json::from_str(&s).ok()),
                    error_text: r.get(13)?,
                    started_at_ms: r.get(14)?,
                    finished_at_ms: r.get(15)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}
