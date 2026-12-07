//! Canonical typed identifiers, actor addressing, lifecycle state machines,
//! resource quotas, and outbox records shared across all Agent OS subsystems.

use std::fmt;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{StorageError, StorageResult};

/// Current UTC wall-clock timestamp in milliseconds since Unix epoch.
pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

macro_rules! define_id {
    ($name:ident, $label:literal) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new() -> Self {
                Self(Uuid::new_v4().to_string())
            }

            pub fn from_string(raw: impl Into<String>) -> StorageResult<Self> {
                let s = raw.into();
                let trimmed = s.trim();
                if trimmed.is_empty() || trimmed.len() > 128 {
                    return Err(StorageError::InvalidIdentifier {
                        kind: $label,
                        value: s,
                    });
                }
                Ok(Self(trimmed.to_owned()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = StorageError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::from_string(s)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

define_id!(UserId, "user_id");
define_id!(ProjectId, "project_id");
define_id!(AgentId, "agent_id");
define_id!(AgentConfigId, "agent_config_id");
define_id!(ConversationId, "conversation_id");
define_id!(TaskId, "task_id");
define_id!(WorkflowId, "workflow_id");
define_id!(WorkflowExecutionId, "workflow_execution_id");
define_id!(MessageId, "message_id");
define_id!(CorrelationId, "correlation_id");
define_id!(ApprovalId, "approval_id");
define_id!(ScheduleId, "schedule_id");
define_id!(ExecutionSessionId, "execution_session_id");

/// Typed addressable participant in the Agent OS messaging & event fabric.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum ActorId {
    User(String),
    Orchestrator,
    Agent(String),
    Workflow(String),
    Scheduler,
    Tool(String),
    System(String),
}

impl ActorId {
    /// Canonical wire string (`user:local`, `orchestrator`, `agent:backend-1`, …).
    pub fn to_wire(&self) -> String {
        match self {
            Self::User(id) => format!("user:{id}"),
            Self::Orchestrator => "orchestrator".to_owned(),
            Self::Agent(id) => format!("agent:{id}"),
            Self::Workflow(id) => format!("workflow:{id}"),
            Self::Scheduler => "scheduler".to_owned(),
            Self::Tool(id) => format!("tool:{id}"),
            Self::System(id) => format!("system:{id}"),
        }
    }

    pub fn parse_wire(raw: &str) -> StorageResult<Self> {
        let trimmed = raw.trim();
        if trimmed == "orchestrator" {
            return Ok(Self::Orchestrator);
        }
        if trimmed == "scheduler" {
            return Ok(Self::Scheduler);
        }
        let Some((prefix, rest)) = trimmed.split_once(':') else {
            return Err(StorageError::InvalidIdentifier {
                kind: "actor_id",
                value: raw.to_owned(),
            });
        };
        let rest = rest.trim();
        if rest.is_empty() {
            return Err(StorageError::InvalidIdentifier {
                kind: "actor_id",
                value: raw.to_owned(),
            });
        }
        match prefix {
            "user" => Ok(Self::User(rest.to_owned())),
            "agent" => Ok(Self::Agent(rest.to_owned())),
            "workflow" => Ok(Self::Workflow(rest.to_owned())),
            "tool" => Ok(Self::Tool(rest.to_owned())),
            "system" => Ok(Self::System(rest.to_owned())),
            _ => Err(StorageError::InvalidIdentifier {
                kind: "actor_id",
                value: raw.to_owned(),
            }),
        }
    }

    pub fn agent_id(&self) -> Option<&str> {
        match self {
            Self::Agent(id) => Some(id.as_str()),
            _ => None,
        }
    }
}

impl fmt::Display for ActorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_wire())
    }
}

/// All 10 states of the Agent Registry & Lifecycle subsystem (Section 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AgentLifecycleState {
    Registered,
    Initializing,
    Idle,
    Assigned,
    Running,
    Waiting,
    Paused,
    Completed,
    Failed,
    Stopped,
}

impl AgentLifecycleState {
    pub const ALL: [Self; 10] = [
        Self::Registered,
        Self::Initializing,
        Self::Idle,
        Self::Assigned,
        Self::Running,
        Self::Waiting,
        Self::Paused,
        Self::Completed,
        Self::Failed,
        Self::Stopped,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Registered => "REGISTERED",
            Self::Initializing => "INITIALIZING",
            Self::Idle => "IDLE",
            Self::Assigned => "ASSIGNED",
            Self::Running => "RUNNING",
            Self::Waiting => "WAITING",
            Self::Paused => "PAUSED",
            Self::Completed => "COMPLETED",
            Self::Failed => "FAILED",
            Self::Stopped => "STOPPED",
        }
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        use AgentLifecycleState::*;
        matches!(
            (self, next),
            (Registered, Initializing | Stopped)
                | (Initializing, Idle | Failed | Stopped)
                | (Idle, Assigned | Paused | Stopped)
                | (Assigned, Running | Idle | Failed | Stopped)
                | (Running, Waiting | Paused | Completed | Failed | Stopped)
                | (Waiting, Running | Paused | Failed | Stopped)
                | (Paused, Running | Waiting | Idle | Stopped)
                | (Completed, Idle | Assigned | Stopped)
                | (Failed, Initializing | Idle | Stopped)
                | (Stopped, Initializing)
        )
    }

    pub fn ensure_transition(self, next: Self) -> StorageResult<()> {
        if self.can_transition_to(next) {
            Ok(())
        } else {
            Err(StorageError::InvalidTransition {
                entity: "agent",
                from: self.as_str().to_owned(),
                to: next.as_str().to_owned(),
            })
        }
    }
}

impl FromStr for AgentLifecycleState {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_uppercase().as_str() {
            "REGISTERED" => Ok(Self::Registered),
            "INITIALIZING" => Ok(Self::Initializing),
            "IDLE" => Ok(Self::Idle),
            "ASSIGNED" => Ok(Self::Assigned),
            "RUNNING" => Ok(Self::Running),
            "WAITING" => Ok(Self::Waiting),
            "PAUSED" => Ok(Self::Paused),
            "COMPLETED" => Ok(Self::Completed),
            "FAILED" => Ok(Self::Failed),
            "STOPPED" => Ok(Self::Stopped),
            _ => Err(StorageError::InvalidIdentifier {
                kind: "agent_lifecycle_state",
                value: s.to_owned(),
            }),
        }
    }
}

/// All 10 task statuses of the Central Task Management Engine (Section 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskLifecycleStatus {
    Inbox,
    Queued,
    Planning,
    Ready,
    Running,
    Blocked,
    WaitingForApproval,
    Completed,
    Failed,
    Cancelled,
}

impl TaskLifecycleStatus {
    pub const ALL: [Self; 10] = [
        Self::Inbox,
        Self::Queued,
        Self::Planning,
        Self::Ready,
        Self::Running,
        Self::Blocked,
        Self::WaitingForApproval,
        Self::Completed,
        Self::Failed,
        Self::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Queued => "queued",
            Self::Planning => "planning",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Blocked => "blocked",
            Self::WaitingForApproval => "waiting_for_approval",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        use TaskLifecycleStatus::*;
        if matches!(next, Cancelled) && !self.is_terminal() {
            return true;
        }
        matches!(
            (self, next),
            (Inbox, Queued | Planning | Ready)
                | (Queued, Planning | Ready | Blocked)
                | (Planning, Ready | Blocked | WaitingForApproval | Failed)
                | (Ready, Running | Blocked | WaitingForApproval)
                | (Running, WaitingForApproval | Blocked | Completed | Failed | Ready)
                | (Blocked, Ready | Running | Failed)
                | (WaitingForApproval, Running | Ready | Failed)
                | (Failed, Queued | Ready)
        )
    }

    pub fn ensure_transition(self, next: Self) -> StorageResult<()> {
        if self.can_transition_to(next) {
            Ok(())
        } else {
            Err(StorageError::InvalidTransition {
                entity: "task",
                from: self.as_str().to_owned(),
                to: next.as_str().to_owned(),
            })
        }
    }
}

impl FromStr for TaskLifecycleStatus {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "inbox" => Ok(Self::Inbox),
            "queued" => Ok(Self::Queued),
            "planning" => Ok(Self::Planning),
            "ready" => Ok(Self::Ready),
            "running" => Ok(Self::Running),
            "blocked" => Ok(Self::Blocked),
            "waiting_for_approval" => Ok(Self::WaitingForApproval),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(StorageError::InvalidIdentifier {
                kind: "task_status",
                value: s.to_owned(),
            }),
        }
    }
}

/// Configurable global or per-project resource limits (Section 17).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResourceQuota {
    pub max_active_agents: u32,
    pub max_concurrent_tasks: u32,
    pub max_concurrent_llm_requests: u32,
    pub max_tokens_per_task: u64,
    pub max_cost_usd_per_task: f64,
    pub default_tool_timeout_ms: u64,
    pub max_browser_sessions: u32,
    pub max_desktop_sessions: u32,
    pub max_queue_depth: usize,
    pub max_delegation_depth: u8,
}

impl Default for ResourceQuota {
    fn default() -> Self {
        Self {
            max_active_agents: 8,
            max_concurrent_tasks: 6,
            max_concurrent_llm_requests: 4,
            max_tokens_per_task: 500_000,
            max_cost_usd_per_task: 10.0,
            default_tool_timeout_ms: 60_000,
            max_browser_sessions: 2,
            max_desktop_sessions: 1,
            max_queue_depth: 10_000,
            max_delegation_depth: 4,
        }
    }
}

/// Input event written atomically to `event_logs` as part of a state transaction.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewOutboxEvent {
    pub event_id: String,
    pub project_id: Option<String>,
    pub event_type: String,
    pub aggregate_kind: String,
    pub aggregate_id: String,
    pub correlation_id: Option<String>,
    pub causation_id: Option<String>,
    pub payload: serde_json::Value,
    pub created_at_ms: i64,
}

impl NewOutboxEvent {
    pub fn new(
        event_type: impl Into<String>,
        aggregate_kind: impl Into<String>,
        aggregate_id: impl Into<String>,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            event_id: Uuid::new_v4().to_string(),
            project_id: None,
            event_type: event_type.into(),
            aggregate_kind: aggregate_kind.into(),
            aggregate_id: aggregate_id.into(),
            correlation_id: None,
            causation_id: None,
            payload,
            created_at_ms: now_unix_ms(),
        }
    }

    pub fn with_project(mut self, project_id: impl Into<String>) -> Self {
        self.project_id = Some(project_id.into());
        self
    }

    pub fn with_correlation(
        mut self,
        correlation_id: Option<String>,
        causation_id: Option<String>,
    ) -> Self {
        self.correlation_id = correlation_id;
        self.causation_id = causation_id;
        self
    }
}

/// Persisted row read from `event_logs` by the transactional outbox relay or Execution Inspector.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutboxRecord {
    pub seq: i64,
    pub event_id: String,
    pub project_id: Option<String>,
    pub event_type: String,
    pub aggregate_kind: String,
    pub aggregate_id: String,
    pub correlation_id: Option<String>,
    pub causation_id: Option<String>,
    pub payload: serde_json::Value,
    pub outbox_published: bool,
    pub created_at_ms: i64,
    pub published_at_ms: Option<i64>,
}
