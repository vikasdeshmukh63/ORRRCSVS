//! Agent definitions, config snapshots, and portable import/export documents.

use agent_storage::{AgentConfigId, AgentId, AgentLifecycleState, ProjectId, ResourceQuota, now_unix_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Portable agent blueprint used for create / clone / import / export (Section 5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentDefinition {
    pub name: String,
    pub role: String,
    pub description: String,
    pub system_instructions: String,
    pub model_config: Value,
    pub available_tools: Vec<String>,
    pub permission_profile: Value,
    pub memory_namespace: String,
    pub max_concurrency: u32,
    pub timeout_ms: u64,
    pub project_id: Option<ProjectId>,
}

impl AgentDefinition {
    pub fn new(name: impl Into<String>, role: impl Into<String>) -> Self {
        let name = name.into();
        let role = role.into();
        let ns = format!("agent/{}", slug(&name));
        Self {
            name,
            role,
            description: String::new(),
            system_instructions: String::new(),
            model_config: json!({ "provider": "default", "model": "default" }),
            available_tools: Vec::new(),
            permission_profile: json!({ "mode": "ask" }),
            memory_namespace: ns,
            max_concurrency: 1,
            timeout_ms: 120_000,
            project_id: None,
        }
    }

    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.system_instructions = instructions.into();
        self
    }

    pub fn with_tools(mut self, tools: Vec<String>) -> Self {
        self.available_tools = tools;
        self
    }

    pub fn with_project(mut self, project_id: ProjectId) -> Self {
        self.project_id = Some(project_id);
        self
    }

    pub fn with_model(mut self, model_config: Value) -> Self {
        self.model_config = model_config;
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("agent name must be non-empty".into());
        }
        if self.role.trim().is_empty() {
            return Err("agent role must be non-empty".into());
        }
        if self.max_concurrency == 0 {
            return Err("max_concurrency must be >= 1".into());
        }
        if self.timeout_ms == 0 {
            return Err("timeout_ms must be > 0".into());
        }
        if self.memory_namespace.trim().is_empty() {
            return Err("memory_namespace must be non-empty".into());
        }
        Ok(())
    }
}

/// Versioned configuration row attached to a registered agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentConfigRecord {
    pub id: AgentConfigId,
    pub agent_id: AgentId,
    pub version: i64,
    pub system_instructions: String,
    pub model_config: Value,
    pub available_tools: Vec<String>,
    pub permission_profile: Value,
    pub memory_namespace: String,
    pub max_concurrency: u32,
    pub timeout_ms: u64,
    pub created_at_ms: i64,
}

/// Live agent instance row from the registry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentRecord {
    pub id: AgentId,
    pub project_id: Option<ProjectId>,
    pub name: String,
    pub role: String,
    pub description: String,
    pub lifecycle_state: AgentLifecycleState,
    pub active_config_version: i64,
    pub current_task_id: Option<String>,
    pub last_heartbeat_ms: Option<i64>,
    pub resource_usage: Value,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub config: Option<AgentConfigRecord>,
}

impl AgentRecord {
    pub fn is_runnable(&self) -> bool {
        matches!(
            self.lifecycle_state,
            AgentLifecycleState::Idle
                | AgentLifecycleState::Assigned
                | AgentLifecycleState::Running
                | AgentLifecycleState::Waiting
        )
    }
}

/// Export document for cloning agents across workspaces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentExportDocument {
    pub schema_version: u32,
    pub exported_at_ms: i64,
    pub definition: AgentDefinition,
}

impl AgentExportDocument {
    pub const SCHEMA_VERSION: u32 = 1;

    pub fn from_definition(definition: AgentDefinition) -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            exported_at_ms: now_unix_ms(),
            definition,
        }
    }
}

/// Registry-wide resource quota + heartbeat thresholds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RegistryPolicy {
    pub quota: ResourceQuota,
    pub heartbeat_timeout_ms: i64,
    pub heartbeat_interval_ms: i64,
}

impl Default for RegistryPolicy {
    fn default() -> Self {
        Self {
            quota: ResourceQuota::default(),
            heartbeat_timeout_ms: 15_000,
            heartbeat_interval_ms: 5_000,
        }
    }
}

fn slug(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == ' ' || ch == '-' || ch == '_' {
            if !out.ends_with('-') {
                out.push('-');
            }
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "agent".into()
    } else {
        trimmed
    }
}
