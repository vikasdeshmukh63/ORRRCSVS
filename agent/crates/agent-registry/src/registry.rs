//! Persistent Agent Registry with 10-state lifecycle management.

use agent_bus::{EventBus, EventKind};
use agent_storage::{
    AgentConfigId, AgentId, AgentLifecycleState, AgentStorage, NewOutboxEvent, ProjectId,
    now_unix_ms,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use crate::definition::{
    AgentConfigRecord, AgentDefinition, AgentExportDocument, AgentRecord, RegistryPolicy,
};
use crate::error::{RegistryError, RegistryResult};

/// Central registry for creating, cloning, starting, stopping, and exporting agents.
#[derive(Clone)]
pub struct AgentRegistry {
    storage: AgentStorage,
    bus: Option<EventBus>,
    policy: RegistryPolicy,
}

impl AgentRegistry {
    pub fn new(storage: AgentStorage, bus: Option<EventBus>) -> Self {
        Self {
            storage,
            bus,
            policy: RegistryPolicy::default(),
        }
    }

    pub fn with_policy(mut self, policy: RegistryPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn storage(&self) -> &AgentStorage {
        &self.storage
    }

    pub fn policy(&self) -> &RegistryPolicy {
        &self.policy
    }

    pub async fn create_agent(&self, definition: AgentDefinition) -> RegistryResult<AgentRecord> {
        definition
            .validate()
            .map_err(RegistryError::ImportInvalid)?;
        let storage = self.storage.clone();
        let bus = self.bus.clone();
        let max_agents = self.policy.quota.max_active_agents;
        storage
            .write_tx_err(move |tx| {
                let active: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM agents WHERE lifecycle_state NOT IN ('STOPPED','FAILED')",
                    [],
                    |row| row.get(0),
                )?;
                if active as u32 >= max_agents {
                    return Err(RegistryError::QuotaExceeded(format!(
                        "max_active_agents={max_agents}"
                    )));
                }

                let now = now_unix_ms();
                let agent_id = AgentId::new();
                let config_id = AgentConfigId::new();

                tx.execute(
                    "INSERT INTO agents (
                        id, project_id, name, role, description, lifecycle_state,
                        active_config_version, current_task_id, last_heartbeat_ms,
                        resource_usage_json, created_at_ms, updated_at_ms
                    ) VALUES (?1, ?2, ?3, ?4, ?5, 'REGISTERED', 1, NULL, NULL, '{}', ?6, ?6)",
                    params![
                        agent_id.as_str(),
                        definition.project_id.as_ref().map(|p| p.as_str().to_owned()),
                        definition.name,
                        definition.role,
                        definition.description,
                        now,
                    ],
                )?;

                insert_config_tx(tx, &config_id, &agent_id, 1, &definition, now)?;

                let record = load_agent_tx(tx, &agent_id, true)?.expect("just inserted");
                emit_agent_event(
                    tx,
                    &bus,
                    EventKind::AgentCreated,
                    &record,
                    json!({ "role": record.role, "name": record.name }),
                )?;
                Ok(record)
            })
            .await
    }

    pub async fn get_agent(&self, agent_id: &AgentId) -> RegistryResult<Option<AgentRecord>> {
        let id = agent_id.clone();
        self.storage
            .read_err(move |conn| load_agent_conn(conn, &id, true))
            .await
    }

    pub async fn list_agents(
        &self,
        project_id: Option<&ProjectId>,
        limit: usize,
    ) -> RegistryResult<Vec<AgentRecord>> {
        let project = project_id.map(|p| p.clone());
        let limit = limit.max(1).min(1_000);
        self.storage
            .read_err(move |conn| {
                let ids: Vec<AgentId> = if let Some(project) = project {
                    let mut stmt = conn.prepare(
                        "SELECT id FROM agents WHERE project_id = ?1
                         ORDER BY created_at_ms ASC LIMIT ?2",
                    )?;
                    stmt.query_map(params![project.as_str(), limit as i64], |row| {
                        row.get::<_, String>(0)
                    })?
                    .filter_map(|r| r.ok())
                    .filter_map(|s| AgentId::from_string(s).ok())
                    .collect()
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT id FROM agents ORDER BY created_at_ms ASC LIMIT ?1",
                    )?;
                    stmt.query_map(params![limit as i64], |row| row.get::<_, String>(0))?
                        .filter_map(|r| r.ok())
                        .filter_map(|s| AgentId::from_string(s).ok())
                        .collect()
                };
                let mut out = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Some(rec) = load_agent_conn(conn, &id, true)? {
                        out.push(rec);
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn find_by_role(
        &self,
        project_id: &ProjectId,
        role: &str,
    ) -> RegistryResult<Option<AgentRecord>> {
        let project_id = project_id.clone();
        let role = role.to_owned();
        self.storage
            .read_err(move |conn| {
                let id: Option<String> = conn
                    .query_row(
                        "SELECT id FROM agents
                         WHERE project_id = ?1 AND lower(role) = lower(?2)
                           AND lifecycle_state NOT IN ('STOPPED')
                         ORDER BY created_at_ms ASC LIMIT 1",
                        params![project_id.as_str(), role],
                        |row| row.get(0),
                    )
                    .optional()?;
                match id {
                    Some(id) => load_agent_conn(conn, &AgentId::from_string(id)?, true),
                    None => Ok(None),
                }
            })
            .await
    }

    pub async fn transition(
        &self,
        agent_id: &AgentId,
        next: AgentLifecycleState,
    ) -> RegistryResult<AgentRecord> {
        let agent_id = agent_id.clone();
        let bus = self.bus.clone();
        self.storage
            .write_tx_err(move |tx| {
                let mut agent = load_agent_tx(tx, &agent_id, true)?
                    .ok_or_else(|| agent_storage::StorageError::NotFound {
                        entity: "agent",
                        id: agent_id.to_string(),
                    })?;
                agent.lifecycle_state.ensure_transition(next)?;
                let now = now_unix_ms();
                tx.execute(
                    "UPDATE agents SET lifecycle_state = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params![next.as_str(), now, agent_id.as_str()],
                )?;
                agent.lifecycle_state = next;
                agent.updated_at_ms = now;
                let kind = match next {
                    AgentLifecycleState::Idle | AgentLifecycleState::Running => EventKind::AgentStarted,
                    AgentLifecycleState::Stopped => EventKind::AgentStopped,
                    AgentLifecycleState::Failed => EventKind::AgentFailed,
                    _ => EventKind::Custom(format!("agent.{}", next.as_str().to_ascii_lowercase())),
                };
                emit_agent_event(tx, &bus, kind, &agent, json!({ "state": next.as_str() }))?;
                Ok(agent)
            })
            .await
    }

    pub async fn start_agent(&self, agent_id: &AgentId) -> RegistryResult<AgentRecord> {
        let current = self
            .get_agent(agent_id)
            .await?
            .ok_or_else(|| agent_storage::StorageError::NotFound {
                entity: "agent",
                id: agent_id.to_string(),
            })?;
        match current.lifecycle_state {
            AgentLifecycleState::Registered => {
                self.transition(agent_id, AgentLifecycleState::Initializing)
                    .await?;
                self.transition(agent_id, AgentLifecycleState::Idle).await
            }
            AgentLifecycleState::Stopped | AgentLifecycleState::Failed => {
                self.transition(agent_id, AgentLifecycleState::Initializing)
                    .await?;
                self.transition(agent_id, AgentLifecycleState::Idle).await
            }
            AgentLifecycleState::Paused => {
                self.transition(agent_id, AgentLifecycleState::Idle).await
            }
            AgentLifecycleState::Idle
            | AgentLifecycleState::Assigned
            | AgentLifecycleState::Running
            | AgentLifecycleState::Waiting
            | AgentLifecycleState::Completed => Ok(current),
            AgentLifecycleState::Initializing => {
                self.transition(agent_id, AgentLifecycleState::Idle).await
            }
        }
    }

    pub async fn stop_agent(&self, agent_id: &AgentId) -> RegistryResult<AgentRecord> {
        let current = self
            .get_agent(agent_id)
            .await?
            .ok_or_else(|| agent_storage::StorageError::NotFound {
                entity: "agent",
                id: agent_id.to_string(),
            })?;
        if current.lifecycle_state == AgentLifecycleState::Stopped {
            return Ok(current);
        }
        // Direct path: any non-terminal runnable state can go to STOPPED per state machine.
        self.transition(agent_id, AgentLifecycleState::Stopped).await
    }

    pub async fn pause_agent(&self, agent_id: &AgentId) -> RegistryResult<AgentRecord> {
        self.transition(agent_id, AgentLifecycleState::Paused).await
    }

    pub async fn resume_agent(&self, agent_id: &AgentId) -> RegistryResult<AgentRecord> {
        let current = self
            .get_agent(agent_id)
            .await?
            .ok_or_else(|| agent_storage::StorageError::NotFound {
                entity: "agent",
                id: agent_id.to_string(),
            })?;
        match current.lifecycle_state {
            AgentLifecycleState::Paused => {
                self.transition(agent_id, AgentLifecycleState::Idle).await
            }
            other => Err(RegistryError::Invalid(format!(
                "cannot resume agent in state {}",
                other.as_str()
            ))),
        }
    }

    pub async fn delete_agent(&self, agent_id: &AgentId) -> RegistryResult<()> {
        let agent_id = agent_id.clone();
        self.storage
            .write_tx_err(move |tx| {
                let changed = tx.execute(
                    "DELETE FROM agents WHERE id = ?1",
                    params![agent_id.as_str()],
                )?;
                if changed == 0 {
                    return Err(RegistryError::Storage(
                        agent_storage::StorageError::NotFound {
                            entity: "agent",
                            id: agent_id.to_string(),
                        },
                    ));
                }
                Ok(())
            })
            .await
    }

    pub async fn clone_agent(
        &self,
        source_id: &AgentId,
        new_name: impl Into<String>,
    ) -> RegistryResult<AgentRecord> {
        let source = self
            .get_agent(source_id)
            .await?
            .ok_or_else(|| agent_storage::StorageError::NotFound {
                entity: "agent",
                id: source_id.to_string(),
            })?;
        let config = source.config.ok_or_else(|| {
            RegistryError::Invalid("source agent has no active config".into())
        })?;
        let mut def = AgentDefinition::new(new_name, source.role);
        def.description = source.description;
        def.system_instructions = config.system_instructions;
        def.model_config = config.model_config;
        def.available_tools = config.available_tools;
        def.permission_profile = config.permission_profile;
        def.memory_namespace = format!("{}-clone", config.memory_namespace);
        def.max_concurrency = config.max_concurrency;
        def.timeout_ms = config.timeout_ms;
        def.project_id = source.project_id;
        self.create_agent(def).await
    }

    pub async fn export_agent(&self, agent_id: &AgentId) -> RegistryResult<AgentExportDocument> {
        let agent = self
            .get_agent(agent_id)
            .await?
            .ok_or_else(|| agent_storage::StorageError::NotFound {
                entity: "agent",
                id: agent_id.to_string(),
            })?;
        let config = agent.config.ok_or_else(|| {
            RegistryError::Invalid("agent has no active config to export".into())
        })?;
        let mut def = AgentDefinition::new(agent.name, agent.role);
        def.description = agent.description;
        def.system_instructions = config.system_instructions;
        def.model_config = config.model_config;
        def.available_tools = config.available_tools;
        def.permission_profile = config.permission_profile;
        def.memory_namespace = config.memory_namespace;
        def.max_concurrency = config.max_concurrency;
        def.timeout_ms = config.timeout_ms;
        def.project_id = None; // portable across projects
        Ok(AgentExportDocument::from_definition(def))
    }

    pub async fn import_agent(
        &self,
        document: AgentExportDocument,
        project_id: Option<ProjectId>,
    ) -> RegistryResult<AgentRecord> {
        if document.schema_version != AgentExportDocument::SCHEMA_VERSION {
            return Err(RegistryError::ImportInvalid(format!(
                "unsupported schema_version {}",
                document.schema_version
            )));
        }
        let mut def = document.definition;
        def.validate().map_err(RegistryError::ImportInvalid)?;
        if let Some(project_id) = project_id {
            def.project_id = Some(project_id);
        }
        self.create_agent(def).await
    }

    pub async fn set_current_task(
        &self,
        agent_id: &AgentId,
        task_id: Option<&str>,
    ) -> RegistryResult<()> {
        let agent_id = agent_id.clone();
        let task_id = task_id.map(str::to_owned);
        self.storage
            .write_tx_err(move |tx| {
                let now = now_unix_ms();
                tx.execute(
                    "UPDATE agents SET current_task_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params![task_id, now, agent_id.as_str()],
                )?;
                Ok(())
            })
            .await
    }

    pub async fn heartbeat(&self, agent_id: &AgentId) -> RegistryResult<i64> {
        let agent_id = agent_id.clone();
        self.storage
            .write_tx_err(move |tx| {
                let now = now_unix_ms();
                let changed = tx.execute(
                    "UPDATE agents SET last_heartbeat_ms = ?1, updated_at_ms = ?1 WHERE id = ?2",
                    params![now, agent_id.as_str()],
                )?;
                if changed == 0 {
                    return Err(RegistryError::Storage(
                        agent_storage::StorageError::NotFound {
                            entity: "agent",
                            id: agent_id.to_string(),
                        },
                    ));
                }
                Ok(now)
            })
            .await
    }

    /// Marks agents with stale heartbeats as FAILED (or WAITING when still assigned).
    pub async fn scan_stale_heartbeats(&self, now_ms: Option<i64>) -> RegistryResult<Vec<AgentId>> {
        let now = now_ms.unwrap_or_else(now_unix_ms);
        let timeout = self.policy.heartbeat_timeout_ms;
        let bus = self.bus.clone();
        self.storage
            .write_tx_err(move |tx| {
                let cutoff = now.saturating_sub(timeout);
                let mut stmt = tx.prepare(
                    "SELECT id, lifecycle_state FROM agents
                     WHERE lifecycle_state IN ('RUNNING','ASSIGNED','WAITING')
                       AND (last_heartbeat_ms IS NULL OR last_heartbeat_ms < ?1)",
                )?;
                let stale: Vec<(String, String)> = stmt
                    .query_map(params![cutoff], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .filter_map(|r| r.ok())
                    .collect();
                drop(stmt);

                let mut failed = Vec::new();
                for (id_str, state) in stale {
                    let id = AgentId::from_string(id_str)?;
                    let current: AgentLifecycleState = state.parse()?;
                    let next = if current == AgentLifecycleState::Assigned {
                        AgentLifecycleState::Waiting
                    } else {
                        AgentLifecycleState::Failed
                    };
                    if current.can_transition_to(next) {
                        tx.execute(
                            "UPDATE agents SET lifecycle_state = ?1, updated_at_ms = ?2 WHERE id = ?3",
                            params![next.as_str(), now, id.as_str()],
                        )?;
                        if let Some(agent) = load_agent_tx(tx, &id, false)? {
                            emit_agent_event(
                                tx,
                                &bus,
                                EventKind::AgentFailed,
                                &agent,
                                json!({ "reason": "heartbeat_timeout", "state": next.as_str() }),
                            )?;
                        }
                        failed.push(id);
                    }
                }
                Ok(failed)
            })
            .await
    }
}

fn insert_config_tx(
    tx: &Transaction<'_>,
    config_id: &AgentConfigId,
    agent_id: &AgentId,
    version: i64,
    definition: &AgentDefinition,
    now: i64,
) -> RegistryResult<()> {
    tx.execute(
        "INSERT INTO agent_configs (
            id, agent_id, version, system_instructions, model_config_json,
            available_tools_json, permission_profile_json, memory_namespace,
            max_concurrency, timeout_ms, created_at_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            config_id.as_str(),
            agent_id.as_str(),
            version,
            definition.system_instructions,
            definition.model_config.to_string(),
            Value::Array(
                definition
                    .available_tools
                    .iter()
                    .map(|t| Value::String(t.clone()))
                    .collect()
            )
            .to_string(),
            definition.permission_profile.to_string(),
            definition.memory_namespace,
            definition.max_concurrency as i64,
            definition.timeout_ms as i64,
            now,
        ],
    )?;
    Ok(())
}

fn emit_agent_event(
    tx: &Transaction<'_>,
    bus: &Option<EventBus>,
    kind: EventKind,
    agent: &AgentRecord,
    payload: Value,
) -> RegistryResult<()> {
    let Some(bus) = bus else {
        return Ok(());
    };
    let mut event = NewOutboxEvent::new(kind.as_str(), "agent", agent.id.as_str(), payload);
    if let Some(project) = &agent.project_id {
        event = event.with_project(project.as_str());
    }
    bus.record_in_tx(tx, &event)?;
    Ok(())
}

fn load_agent_tx(
    tx: &Transaction<'_>,
    id: &AgentId,
    with_config: bool,
) -> RegistryResult<Option<AgentRecord>> {
    load_agent_conn(tx, id, with_config)
}

fn load_agent_conn(
    conn: &Connection,
    id: &AgentId,
    with_config: bool,
) -> RegistryResult<Option<AgentRecord>> {
    let row = conn
        .query_row(
            "SELECT id, project_id, name, role, description, lifecycle_state,
                    active_config_version, current_task_id, last_heartbeat_ms,
                    resource_usage_json, created_at_ms, updated_at_ms
             FROM agents WHERE id = ?1",
            params![id.as_str()],
            |row| {
                let usage_raw: String = row.get(9)?;
                Ok(AgentRecord {
                    id: AgentId::from_string(row.get::<_, String>(0)?).map_err(|e| {
                        rusqlite::Error::ToSqlConversionFailure(Box::new(e))
                    })?,
                    project_id: row
                        .get::<_, Option<String>>(1)?
                        .map(ProjectId::from_string)
                        .transpose()
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
                    name: row.get(2)?,
                    role: row.get(3)?,
                    description: row.get(4)?,
                    lifecycle_state: row
                        .get::<_, String>(5)?
                        .parse()
                        .map_err(|e: agent_storage::StorageError| {
                            rusqlite::Error::ToSqlConversionFailure(Box::new(e))
                        })?,
                    active_config_version: row.get(6)?,
                    current_task_id: row.get(7)?,
                    last_heartbeat_ms: row.get(8)?,
                    resource_usage: serde_json::from_str(&usage_raw).unwrap_or(Value::Null),
                    created_at_ms: row.get(10)?,
                    updated_at_ms: row.get(11)?,
                    config: None,
                })
            },
        )
        .optional()?;

    let Some(mut agent) = row else {
        return Ok(None);
    };

    if with_config {
        agent.config = load_config_conn(conn, &agent.id, agent.active_config_version)?;
    }
    Ok(Some(agent))
}

fn load_config_conn(
    conn: &Connection,
    agent_id: &AgentId,
    version: i64,
) -> RegistryResult<Option<AgentConfigRecord>> {
    let row = conn
        .query_row(
            "SELECT id, agent_id, version, system_instructions, model_config_json,
                    available_tools_json, permission_profile_json, memory_namespace,
                    max_concurrency, timeout_ms, created_at_ms
             FROM agent_configs WHERE agent_id = ?1 AND version = ?2",
            params![agent_id.as_str(), version],
            |row| {
                let model_raw: String = row.get(4)?;
                let tools_raw: String = row.get(5)?;
                let perm_raw: String = row.get(6)?;
                let tools: Vec<String> = serde_json::from_str(&tools_raw).unwrap_or_default();
                Ok(AgentConfigRecord {
                    id: AgentConfigId::from_string(row.get::<_, String>(0)?).map_err(|e| {
                        rusqlite::Error::ToSqlConversionFailure(Box::new(e))
                    })?,
                    agent_id: AgentId::from_string(row.get::<_, String>(1)?).map_err(|e| {
                        rusqlite::Error::ToSqlConversionFailure(Box::new(e))
                    })?,
                    version: row.get(2)?,
                    system_instructions: row.get(3)?,
                    model_config: serde_json::from_str(&model_raw).unwrap_or(Value::Null),
                    available_tools: tools,
                    permission_profile: serde_json::from_str(&perm_raw).unwrap_or(Value::Null),
                    memory_namespace: row.get(7)?,
                    max_concurrency: row.get::<_, i64>(8)? as u32,
                    timeout_ms: row.get::<_, i64>(9)? as u64,
                    created_at_ms: row.get(10)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}
