//! Task records, create requests, lease tokens, and dependency edges.

use agent_storage::{
    AgentId, ConversationId, ProjectId, TaskId, TaskLifecycleStatus, now_unix_ms,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Priority levels aligned with message priorities (`0..=3`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskPriority {
    Low = 0,
    #[default]
    Normal = 1,
    High = 2,
    Urgent = 3,
}

impl TaskPriority {
    pub fn as_i64(self) -> i64 {
        self as i64
    }

    pub fn from_i64(v: i64) -> Self {
        match v {
            0 => Self::Low,
            1 => Self::Normal,
            2 => Self::High,
            _ => Self::Urgent,
        }
    }
}

/// Durable ownership lease for a running task (Section 16).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLease {
    pub owner: String,
    pub token: String,
    pub expires_ms: i64,
    pub fencing_token: i64,
}

impl TaskLease {
    pub fn mint(owner: impl Into<String>, ttl_ms: i64) -> Self {
        let now = now_unix_ms();
        Self {
            owner: owner.into(),
            token: Uuid::new_v4().to_string(),
            expires_ms: now.saturating_add(ttl_ms.max(1)),
            fencing_token: 0,
        }
    }

    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.expires_ms <= now_ms
    }
}

/// One edge in the task dependency DAG (`finish_to_start` by default).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDependency {
    pub task_id: TaskId,
    pub depends_on_task_id: TaskId,
    pub dependency_kind: String,
    pub satisfied_at_ms: Option<i64>,
    pub created_at_ms: i64,
}

/// Canonical persisted task row (Section 6).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: TaskId,
    pub project_id: ProjectId,
    pub conversation_id: Option<ConversationId>,
    pub parent_task_id: Option<TaskId>,
    pub title: String,
    pub description: String,
    pub priority: TaskPriority,
    pub status: TaskLifecycleStatus,
    pub assigned_agent_id: Option<AgentId>,
    pub lease: Option<TaskLease>,
    pub fencing_token: i64,
    pub delegation_depth: u8,
    pub retry_count: u32,
    pub max_retries: u32,
    pub progress_pct: u8,
    pub execution_plan: Value,
    pub result: Option<Value>,
    pub error: Option<Value>,
    pub deadline_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl TaskRecord {
    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }
}

/// Input for creating a new task (root or child).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CreateTaskRequest {
    pub project_id: ProjectId,
    pub conversation_id: Option<ConversationId>,
    pub parent_task_id: Option<TaskId>,
    pub title: String,
    pub description: String,
    pub priority: TaskPriority,
    pub assigned_agent_id: Option<AgentId>,
    pub depends_on: Vec<TaskId>,
    pub delegation_depth: u8,
    pub max_retries: u32,
    pub execution_plan: Value,
    pub deadline_ms: Option<i64>,
}

impl CreateTaskRequest {
    pub fn new(project_id: ProjectId, title: impl Into<String>) -> Self {
        Self {
            project_id,
            conversation_id: None,
            parent_task_id: None,
            title: title.into(),
            description: String::new(),
            priority: TaskPriority::Normal,
            assigned_agent_id: None,
            depends_on: Vec::new(),
            delegation_depth: 0,
            max_retries: 3,
            execution_plan: Value::Object(Default::default()),
            deadline_ms: None,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn with_parent(mut self, parent: TaskId) -> Self {
        self.parent_task_id = Some(parent);
        self
    }

    pub fn with_conversation(mut self, conversation_id: ConversationId) -> Self {
        self.conversation_id = Some(conversation_id);
        self
    }

    pub fn with_agent(mut self, agent_id: AgentId) -> Self {
        self.assigned_agent_id = Some(agent_id);
        self
    }

    pub fn with_depends_on(mut self, deps: Vec<TaskId>) -> Self {
        self.depends_on = deps;
        self
    }

    pub fn with_priority(mut self, priority: TaskPriority) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_delegation_depth(mut self, depth: u8) -> Self {
        self.delegation_depth = depth;
        self
    }

    pub fn with_plan(mut self, plan: Value) -> Self {
        self.execution_plan = plan;
        self
    }
}

/// Snapshot of tasks whose leases expired and were reclaimed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReclaimReport {
    pub reclaimed_task_ids: Vec<TaskId>,
}
