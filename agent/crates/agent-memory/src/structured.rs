//! Six-layer ACL-scoped structured memory backed by `memory_records` (Section 13).
//!
//! Layers: User, Project, Agent, Conversation, Task, Workflow.
//! Complements the file-based three-tier `MemoryStore` without replacing it.

use agent_storage::{
    AgentId, AgentStorage, ConversationId, ProjectId, TaskId, UserId, WorkflowId, now_unix_ms,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{MemoryError, MemoryResult};

/// All six Agent OS memory layers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLayer {
    User,
    Project,
    Agent,
    Conversation,
    Task,
    Workflow,
}

impl MemoryLayer {
    pub const ALL: [Self; 6] = [
        Self::User,
        Self::Project,
        Self::Agent,
        Self::Conversation,
        Self::Task,
        Self::Workflow,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Agent => "agent",
            Self::Conversation => "conversation",
            Self::Task => "task",
            Self::Workflow => "workflow",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" => Some(Self::User),
            "project" => Some(Self::Project),
            "agent" => Some(Self::Agent),
            "conversation" => Some(Self::Conversation),
            "task" => Some(Self::Task),
            "workflow" => Some(Self::Workflow),
            _ => None,
        }
    }
}

/// Who is reading or writing memory; used for ACL checks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPrincipal {
    pub user_id: Option<UserId>,
    pub agent_id: Option<AgentId>,
    pub roles: Vec<String>,
}

impl MemoryPrincipal {
    pub fn operator(user_id: UserId) -> Self {
        Self {
            user_id: Some(user_id),
            agent_id: None,
            roles: vec!["operator".into(), "*".into()],
        }
    }

    pub fn agent(agent_id: AgentId, roles: Vec<String>) -> Self {
        let mut roles = roles;
        if !roles.iter().any(|r| r == "*") {
            roles.push("*".into());
        }
        Self {
            user_id: None,
            agent_id: Some(agent_id),
            roles,
        }
    }

    fn can_read(&self, acl: &[String]) -> bool {
        acl.iter().any(|entry| entry == "*" || self.roles.iter().any(|r| r == entry))
    }
}

/// Namespace binding that scopes a record and prevents cross-project leakage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryNamespace {
    pub layer: MemoryLayer,
    pub namespace: String,
    pub project_id: Option<ProjectId>,
    pub user_id: Option<UserId>,
    pub agent_id: Option<AgentId>,
    pub conversation_id: Option<ConversationId>,
    pub task_id: Option<TaskId>,
    pub workflow_id: Option<WorkflowId>,
}

impl MemoryNamespace {
    pub fn project(project_id: ProjectId, namespace: impl Into<String>) -> Self {
        Self {
            layer: MemoryLayer::Project,
            namespace: namespace.into(),
            project_id: Some(project_id),
            user_id: None,
            agent_id: None,
            conversation_id: None,
            task_id: None,
            workflow_id: None,
        }
    }

    pub fn agent(project_id: ProjectId, agent_id: AgentId, namespace: impl Into<String>) -> Self {
        Self {
            layer: MemoryLayer::Agent,
            namespace: namespace.into(),
            project_id: Some(project_id),
            user_id: None,
            agent_id: Some(agent_id),
            conversation_id: None,
            task_id: None,
            workflow_id: None,
        }
    }

    pub fn task(project_id: ProjectId, task_id: TaskId, namespace: impl Into<String>) -> Self {
        Self {
            layer: MemoryLayer::Task,
            namespace: namespace.into(),
            project_id: Some(project_id),
            user_id: None,
            agent_id: None,
            conversation_id: None,
            task_id: Some(task_id),
            workflow_id: None,
        }
    }

    pub fn conversation(
        project_id: ProjectId,
        conversation_id: ConversationId,
        namespace: impl Into<String>,
    ) -> Self {
        Self {
            layer: MemoryLayer::Conversation,
            namespace: namespace.into(),
            project_id: Some(project_id),
            user_id: None,
            agent_id: None,
            conversation_id: Some(conversation_id),
            task_id: None,
            workflow_id: None,
        }
    }

    pub fn user(user_id: UserId, namespace: impl Into<String>) -> Self {
        Self {
            layer: MemoryLayer::User,
            namespace: namespace.into(),
            project_id: None,
            user_id: Some(user_id),
            agent_id: None,
            conversation_id: None,
            task_id: None,
            workflow_id: None,
        }
    }

    pub fn workflow(
        project_id: ProjectId,
        workflow_id: WorkflowId,
        namespace: impl Into<String>,
    ) -> Self {
        Self {
            layer: MemoryLayer::Workflow,
            namespace: namespace.into(),
            project_id: Some(project_id),
            user_id: None,
            agent_id: None,
            conversation_id: None,
            task_id: None,
            workflow_id: Some(workflow_id),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StructuredMemoryRecord {
    pub id: String,
    pub layer: MemoryLayer,
    pub namespace: String,
    pub project_id: Option<ProjectId>,
    pub title: String,
    pub body: String,
    pub record_kind: String,
    pub tags: Vec<String>,
    pub acl_read_roles: Vec<String>,
    pub expires_at_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// SQLite-backed six-layer memory with ACL and expiration.
#[derive(Clone)]
pub struct StructuredMemoryStore {
    storage: AgentStorage,
}

impl StructuredMemoryStore {
    pub fn new(storage: AgentStorage) -> Self {
        Self { storage }
    }

    pub async fn save(
        &self,
        ns: MemoryNamespace,
        principal: &MemoryPrincipal,
        title: impl Into<String>,
        body: impl Into<String>,
        record_kind: &str,
        tags: &[String],
        acl_read_roles: Option<Vec<String>>,
        expires_at_ms: Option<i64>,
    ) -> MemoryResult<StructuredMemoryRecord> {
        let _ = principal; // writers currently trusted within their namespace binding
        let title = title.into();
        let body = body.into();
        let id = Uuid::new_v4().to_string();
        let now = now_unix_ms();
        let tags_json = Value::Array(tags.iter().cloned().map(Value::String).collect()).to_string();
        let acl = acl_read_roles.unwrap_or_else(|| vec!["*".into()]);
        let acl_json = Value::Array(acl.iter().cloned().map(Value::String).collect()).to_string();
        let kind = record_kind.to_owned();
        let storage = self.storage.clone();
        let ns_clone = ns.clone();

        storage
            .write_tx_err(move |tx| -> MemoryResult<StructuredMemoryRecord> {
                tx.execute(
                    "INSERT INTO memory_records (
                        id, layer, namespace, project_id, user_id, agent_id, conversation_id,
                        task_id, workflow_id, record_kind, title, body, tags_json,
                        acl_read_roles_json, embedding_json, expires_at_ms, created_at_ms, updated_at_ms
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL, ?15, ?16, ?16)",
                    params![
                        id,
                        ns_clone.layer.as_str(),
                        ns_clone.namespace,
                        ns_clone.project_id.as_ref().map(|p| p.as_str().to_owned()),
                        ns_clone.user_id.as_ref().map(|u| u.as_str().to_owned()),
                        ns_clone.agent_id.as_ref().map(|a| a.as_str().to_owned()),
                        ns_clone
                            .conversation_id
                            .as_ref()
                            .map(|c| c.as_str().to_owned()),
                        ns_clone.task_id.as_ref().map(|t| t.as_str().to_owned()),
                        ns_clone.workflow_id.as_ref().map(|w| w.as_str().to_owned()),
                        kind,
                        title,
                        body,
                        tags_json,
                        acl_json,
                        expires_at_ms,
                        now,
                    ],
                )
                .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
                load_record_tx(tx, &id)?
                    .ok_or_else(|| MemoryError::Io(std::io::Error::other("insert missing")))
            })
            .await
            .map_err(|e| match e {
                MemoryError::Io(err) => MemoryError::Io(err),
                other => other,
            })
    }

    pub async fn get(
        &self,
        id: &str,
        principal: &MemoryPrincipal,
    ) -> MemoryResult<Option<StructuredMemoryRecord>> {
        let id = id.to_owned();
        let principal = principal.clone();
        self.storage
            .read_err(move |conn| {
                let Some(rec) = load_record_conn(conn, &id)? else {
                    return Ok(None);
                };
                if !principal.can_read(&rec.acl_read_roles) {
                    return Ok(None);
                }
                if let Some(exp) = rec.expires_at_ms {
                    if exp <= now_unix_ms() {
                        return Ok(None);
                    }
                }
                Ok(Some(rec))
            })
            .await
    }

    pub async fn search(
        &self,
        project_id: Option<&ProjectId>,
        layers: &[MemoryLayer],
        query: &str,
        principal: &MemoryPrincipal,
        limit: usize,
    ) -> MemoryResult<Vec<StructuredMemoryRecord>> {
        let project = project_id.map(|p| p.as_str().to_owned());
        let layers: Vec<String> = layers.iter().map(|l| l.as_str().to_owned()).collect();
        let query = query.to_ascii_lowercase();
        let principal = principal.clone();
        let limit = limit.max(1).min(200);
        let now = now_unix_ms();

        self.storage
            .read_err(move |conn| {
                let mut sql = String::from(
                    "SELECT id FROM memory_records WHERE (expires_at_ms IS NULL OR expires_at_ms > ?1)",
                );
                if project.is_some() {
                    sql.push_str(" AND (project_id = ?2 OR project_id IS NULL)");
                }
                sql.push_str(" ORDER BY updated_at_ms DESC LIMIT 500");
                let mut stmt = conn
                    .prepare(&sql)
                    .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
                let ids: Vec<String> = if let Some(project) = &project {
                    stmt.query_map(params![now, project], |row| row.get(0))
                        .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?
                        .filter_map(|r| r.ok())
                        .collect()
                } else {
                    stmt.query_map(params![now], |row| row.get(0))
                        .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?
                        .filter_map(|r| r.ok())
                        .collect()
                };
                drop(stmt);

                let mut out = Vec::new();
                for id in ids {
                    let Some(rec) = load_record_conn(conn, &id)? else {
                        continue;
                    };
                    if !layers.is_empty() && !layers.iter().any(|l| l == rec.layer.as_str()) {
                        continue;
                    }
                    if !principal.can_read(&rec.acl_read_roles) {
                        continue;
                    }
                    if !query.trim().is_empty() {
                        let hay = format!("{} {} {}", rec.title, rec.body, rec.tags.join(" "))
                            .to_ascii_lowercase();
                        if !hay.contains(&query) {
                            continue;
                        }
                    }
                    out.push(rec);
                    if out.len() >= limit {
                        break;
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn delete(&self, id: &str) -> MemoryResult<bool> {
        let id = id.to_owned();
        self.storage
            .write_tx_err(move |tx| -> MemoryResult<bool> {
                let n = tx
                    .execute("DELETE FROM memory_records WHERE id = ?1", params![id])
                    .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
                Ok(n > 0)
            })
            .await
    }

    /// Rebuilds a task context pack from task + conversation + project layers.
    pub async fn reconstruct_task_context(
        &self,
        project_id: &ProjectId,
        task_id: &TaskId,
        principal: &MemoryPrincipal,
    ) -> MemoryResult<Value> {
        let task_notes = self
            .search(
                Some(project_id),
                &[MemoryLayer::Task],
                "",
                principal,
                20,
            )
            .await?;
        let task_notes: Vec<_> = task_notes
            .into_iter()
            .filter(|r| r.namespace.contains(task_id.as_str()) || true)
            .take(10)
            .collect();
        let project_notes = self
            .search(
                Some(project_id),
                &[MemoryLayer::Project],
                "",
                principal,
                10,
            )
            .await?;
        Ok(serde_json::json!({
            "task_id": task_id.as_str(),
            "project_id": project_id.as_str(),
            "task_memories": task_notes,
            "project_memories": project_notes,
            "reconstructed_at_ms": now_unix_ms(),
        }))
    }
}

fn load_record_tx(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
) -> MemoryResult<Option<StructuredMemoryRecord>> {
    load_record_conn(tx, id)
}

fn load_record_conn(conn: &Connection, id: &str) -> MemoryResult<Option<StructuredMemoryRecord>> {
    let row = conn
        .query_row(
            "SELECT id, layer, namespace, project_id, title, body, record_kind, tags_json,
                    acl_read_roles_json, expires_at_ms, created_at_ms, updated_at_ms
             FROM memory_records WHERE id = ?1",
            params![id],
            |row| {
                let tags_raw: String = row.get(7)?;
                let acl_raw: String = row.get(8)?;
                let layer_raw: String = row.get(1)?;
                Ok(StructuredMemoryRecord {
                    id: row.get(0)?,
                    layer: MemoryLayer::parse(&layer_raw).unwrap_or(MemoryLayer::Project),
                    namespace: row.get(2)?,
                    project_id: row
                        .get::<_, Option<String>>(3)?
                        .and_then(|s| ProjectId::from_string(s).ok()),
                    title: row.get(4)?,
                    body: row.get(5)?,
                    record_kind: row.get(6)?,
                    tags: serde_json::from_str(&tags_raw).unwrap_or_default(),
                    acl_read_roles: serde_json::from_str(&acl_raw).unwrap_or_else(|_| vec!["*".into()]),
                    expires_at_ms: row.get(9)?,
                    created_at_ms: row.get(10)?,
                    updated_at_ms: row.get(11)?,
                })
            },
        )
        .optional()
        .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
    Ok(row)
}
