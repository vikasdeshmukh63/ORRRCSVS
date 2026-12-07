//! Canonical 9 logical queues, 17 typed message kinds, 11 delivery lifecycle states,
//! typed payload structures, and strict schema validation (Section 3).

use std::fmt;
use std::str::FromStr;

use agent_storage::{
    ActorId, ConversationId, CorrelationId, MessageId, ProjectId, StorageError, TaskId, WorkflowId,
    now_unix_ms,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{QueueError, QueueResult};

/// The 9 logical queues of the Agent OS messaging backbone (Section 3).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum QueueName {
    /// 1. System-wide ingress for user/webhook/scheduler submissions before routing.
    Incoming,
    /// 2. Dedicated private inbox per registered agent (`agent_inbox:<agent_id>`).
    AgentInbox(String),
    /// 3. Outgoing staging queue for messages emitted by running agents.
    AgentOutbox,
    /// 4. Ready-to-assign or ready-to-run task execution work items.
    TaskExecution,
    /// 5. Isolated tool & sidecar invocation queue.
    ToolExecution,
    /// 6. Human-in-the-loop approval requests awaiting operator resolution.
    Approval,
    /// 7. Time-delayed / scheduled messages promoted when `available_at_ms <= now`.
    Scheduled,
    /// 8. Poisoned or unrecoverable messages preserved for operator inspection & replay.
    DeadLetter,
    /// 9. Urgent control-plane preemptions (cancellation, stop, heartbeats).
    PriorityExpress,
}

impl QueueName {
    pub fn as_str(&self) -> String {
        match self {
            Self::Incoming => "incoming_messages".to_owned(),
            Self::AgentInbox(agent_id) => format!("agent_inbox:{agent_id}"),
            Self::AgentOutbox => "agent_outbox".to_owned(),
            Self::TaskExecution => "task_execution".to_owned(),
            Self::ToolExecution => "tool_execution".to_owned(),
            Self::Approval => "approval_requests".to_owned(),
            Self::Scheduled => "scheduled_messages".to_owned(),
            Self::DeadLetter => "dead_letter_queue".to_owned(),
            Self::PriorityExpress => "priority_express".to_owned(),
        }
    }

    pub fn parse(raw: &str) -> QueueResult<Self> {
        let s = raw.trim();
        match s {
            "incoming_messages" => Ok(Self::Incoming),
            "agent_outbox" => Ok(Self::AgentOutbox),
            "task_execution" => Ok(Self::TaskExecution),
            "tool_execution" => Ok(Self::ToolExecution),
            "approval_requests" => Ok(Self::Approval),
            "scheduled_messages" => Ok(Self::Scheduled),
            "dead_letter_queue" => Ok(Self::DeadLetter),
            "priority_express" => Ok(Self::PriorityExpress),
            other => {
                if let Some(agent_id) = other.strip_prefix("agent_inbox:") {
                    let trimmed = agent_id.trim();
                    if !trimmed.is_empty() {
                        return Ok(Self::AgentInbox(trimmed.to_owned()));
                    }
                }
                Err(QueueError::Validation {
                    message_type: "queue_name".into(),
                    reason: format!("unknown queue `{raw}`"),
                })
            }
        }
    }
}

impl fmt::Display for QueueName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_str())
    }
}

/// All 17 message types required by Section 3.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MessageType {
    UserMessage,
    AgentMessage,
    TaskRequest,
    TaskAssigned,
    TaskStarted,
    TaskCompleted,
    TaskFailed,
    TaskCancelled,
    ToolRequest,
    ToolResponse,
    ApprovalRequest,
    ApprovalResponse,
    AgentHandoff,
    AgentStatus,
    WorkflowTrigger,
    SystemEvent,
    Heartbeat,
}

impl MessageType {
    pub const ALL: [Self; 17] = [
        Self::UserMessage,
        Self::AgentMessage,
        Self::TaskRequest,
        Self::TaskAssigned,
        Self::TaskStarted,
        Self::TaskCompleted,
        Self::TaskFailed,
        Self::TaskCancelled,
        Self::ToolRequest,
        Self::ToolResponse,
        Self::ApprovalRequest,
        Self::ApprovalResponse,
        Self::AgentHandoff,
        Self::AgentStatus,
        Self::WorkflowTrigger,
        Self::SystemEvent,
        Self::Heartbeat,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserMessage => "USER_MESSAGE",
            Self::AgentMessage => "AGENT_MESSAGE",
            Self::TaskRequest => "TASK_REQUEST",
            Self::TaskAssigned => "TASK_ASSIGNED",
            Self::TaskStarted => "TASK_STARTED",
            Self::TaskCompleted => "TASK_COMPLETED",
            Self::TaskFailed => "TASK_FAILED",
            Self::TaskCancelled => "TASK_CANCELLED",
            Self::ToolRequest => "TOOL_REQUEST",
            Self::ToolResponse => "TOOL_RESPONSE",
            Self::ApprovalRequest => "APPROVAL_REQUEST",
            Self::ApprovalResponse => "APPROVAL_RESPONSE",
            Self::AgentHandoff => "AGENT_HANDOFF",
            Self::AgentStatus => "AGENT_STATUS",
            Self::WorkflowTrigger => "WORKFLOW_TRIGGER",
            Self::SystemEvent => "SYSTEM_EVENT",
            Self::Heartbeat => "HEARTBEAT",
        }
    }

    pub fn is_delegation(self) -> bool {
        matches!(self, Self::TaskRequest | Self::TaskAssigned | Self::AgentHandoff)
    }
}

impl FromStr for MessageType {
    type Err = QueueError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "USER_MESSAGE" => Ok(Self::UserMessage),
            "AGENT_MESSAGE" => Ok(Self::AgentMessage),
            "TASK_REQUEST" => Ok(Self::TaskRequest),
            "TASK_ASSIGNED" => Ok(Self::TaskAssigned),
            "TASK_STARTED" => Ok(Self::TaskStarted),
            "TASK_COMPLETED" => Ok(Self::TaskCompleted),
            "TASK_FAILED" => Ok(Self::TaskFailed),
            "TASK_CANCELLED" => Ok(Self::TaskCancelled),
            "TOOL_REQUEST" => Ok(Self::ToolRequest),
            "TOOL_RESPONSE" => Ok(Self::ToolResponse),
            "APPROVAL_REQUEST" => Ok(Self::ApprovalRequest),
            "APPROVAL_RESPONSE" => Ok(Self::ApprovalResponse),
            "AGENT_HANDOFF" => Ok(Self::AgentHandoff),
            "AGENT_STATUS" => Ok(Self::AgentStatus),
            "WORKFLOW_TRIGGER" => Ok(Self::WorkflowTrigger),
            "SYSTEM_EVENT" => Ok(Self::SystemEvent),
            "HEARTBEAT" => Ok(Self::Heartbeat),
            other => Err(QueueError::Validation {
                message_type: other.to_owned(),
                reason: "unrecognized message_type".into(),
            }),
        }
    }
}

/// Priority levels ordered from `Low (0)` to `Urgent (3)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagePriority {
    Low = 0,
    #[default]
    Normal = 1,
    High = 2,
    Urgent = 3,
}

impl MessagePriority {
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

/// Complete 11-state message delivery lifecycle (Section 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MessageStatus {
    Created,
    Queued,
    Delivered,
    Processing,
    Acknowledged,
    Completed,
    RetryPending,
    Failed,
    DeadLetter,
    Expired,
    Cancelled,
}

impl MessageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "CREATED",
            Self::Queued => "QUEUED",
            Self::Delivered => "DELIVERED",
            Self::Processing => "PROCESSING",
            Self::Acknowledged => "ACKNOWLEDGED",
            Self::Completed => "COMPLETED",
            Self::RetryPending => "RETRY_PENDING",
            Self::Failed => "FAILED",
            Self::DeadLetter => "DEAD_LETTER",
            Self::Expired => "EXPIRED",
            Self::Cancelled => "CANCELLED",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::DeadLetter | Self::Expired | Self::Cancelled
        )
    }
}

impl FromStr for MessageStatus {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "CREATED" => Ok(Self::Created),
            "QUEUED" => Ok(Self::Queued),
            "DELIVERED" => Ok(Self::Delivered),
            "PROCESSING" => Ok(Self::Processing),
            "ACKNOWLEDGED" => Ok(Self::Acknowledged),
            "COMPLETED" => Ok(Self::Completed),
            "RETRY_PENDING" => Ok(Self::RetryPending),
            "FAILED" => Ok(Self::Failed),
            "DEAD_LETTER" => Ok(Self::DeadLetter),
            "EXPIRED" => Ok(Self::Expired),
            "CANCELLED" => Ok(Self::Cancelled),
            other => Err(StorageError::InvalidIdentifier {
                kind: "message_status",
                value: other.to_owned(),
            }),
        }
    }
}

/// Typed payload schemas for common message types.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserMessagePayload {
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentMessagePayload {
    pub content: String,
    #[serde(default)]
    pub artifacts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskRequestPayload {
    pub title: String,
    pub instruction: String,
    #[serde(default)]
    pub requested_role: Option<String>,
    #[serde(default)]
    pub write_paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRequestPayload {
    pub tool_name: String,
    pub arguments: Value,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequestPayload {
    pub approval_id: String,
    pub requested_action: String,
    pub target_resource: String,
    pub reason: String,
    pub potential_impact: String,
}

/// Canonical persistent message envelope containing every required field of Section 3 & Section 4.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub message_id: MessageId,
    pub project_id: Option<ProjectId>,
    pub queue_name: QueueName,
    pub original_queue: QueueName,
    pub conversation_id: Option<ConversationId>,
    pub task_id: Option<TaskId>,
    pub workflow_id: Option<WorkflowId>,
    pub sender_id: ActorId,
    pub receiver_id: ActorId,
    pub message_type: MessageType,
    pub priority: MessagePriority,
    pub payload: Value,
    pub correlation_id: CorrelationId,
    pub causation_id: Option<MessageId>,
    pub idempotency_key: Option<String>,
    pub delegation_depth: u8,
    pub hop_count: u32,
    pub ancestor_agents: Vec<String>,
    pub created_at_ms: i64,
    pub available_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    pub status: MessageStatus,
    pub retry_count: u32,
    pub max_retries: u32,
    pub last_error: Option<String>,
}

impl Envelope {
    pub fn new(
        queue_name: QueueName,
        sender_id: ActorId,
        receiver_id: ActorId,
        message_type: MessageType,
        payload: Value,
    ) -> Self {
        let now = now_unix_ms();
        Self {
            message_id: MessageId::new(),
            project_id: None,
            original_queue: queue_name.clone(),
            queue_name,
            conversation_id: None,
            task_id: None,
            workflow_id: None,
            sender_id,
            receiver_id,
            message_type,
            priority: MessagePriority::Normal,
            payload,
            correlation_id: CorrelationId::new(),
            causation_id: None,
            idempotency_key: None,
            delegation_depth: 0,
            hop_count: 0,
            ancestor_agents: Vec::new(),
            created_at_ms: now,
            available_at_ms: now,
            expires_at_ms: None,
            status: MessageStatus::Created,
            retry_count: 0,
            max_retries: 3,
            last_error: None,
        }
    }

    pub fn with_project(mut self, project_id: ProjectId) -> Self {
        self.project_id = Some(project_id);
        self
    }

    pub fn with_conversation(mut self, conversation_id: ConversationId) -> Self {
        self.conversation_id = Some(conversation_id);
        self
    }

    pub fn with_task(mut self, task_id: TaskId) -> Self {
        self.task_id = Some(task_id);
        self
    }

    pub fn with_workflow(mut self, workflow_id: WorkflowId) -> Self {
        self.workflow_id = Some(workflow_id);
        self
    }

    pub fn with_priority(mut self, priority: MessagePriority) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_correlation(
        mut self,
        correlation_id: CorrelationId,
        causation_id: Option<MessageId>,
    ) -> Self {
        self.correlation_id = correlation_id;
        self.causation_id = causation_id;
        self
    }

    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn with_delay_ms(mut self, delay_ms: i64) -> Self {
        let target_time = self.created_at_ms.saturating_add(delay_ms.max(0));
        self.available_at_ms = target_time;
        if delay_ms > 0 && self.queue_name != QueueName::Scheduled {
            self.original_queue = self.queue_name.clone();
            self.queue_name = QueueName::Scheduled;
        }
        self
    }

    pub fn with_ttl_ms(mut self, ttl_ms: i64) -> Self {
        self.expires_at_ms = Some(self.created_at_ms.saturating_add(ttl_ms.max(1)));
        self
    }

    /// Derives a causally linked child/reply envelope preserving `correlation_id`, setting
    /// `causation_id = parent.message_id`, incrementing `hop_count`, and extending `ancestor_agents`
    /// when delegating subtasks across agents.
    pub fn derive_followup(
        &self,
        queue_name: QueueName,
        sender_id: ActorId,
        receiver_id: ActorId,
        message_type: MessageType,
        payload: Value,
    ) -> Self {
        let mut child = Self::new(queue_name, sender_id.clone(), receiver_id, message_type, payload);
        child.project_id = self.project_id.clone();
        child.conversation_id = self.conversation_id.clone();
        child.task_id = self.task_id.clone();
        child.workflow_id = self.workflow_id.clone();
        child.correlation_id = self.correlation_id.clone();
        child.causation_id = Some(self.message_id.clone());
        child.hop_count = self.hop_count.saturating_add(1);
        child.ancestor_agents = self.ancestor_agents.clone();
        child.delegation_depth = if message_type.is_delegation() {
            if let Some(agent) = sender_id.agent_id() {
                if !child.ancestor_agents.iter().any(|a| a == agent) {
                    child.ancestor_agents.push(agent.to_owned());
                }
            }
            self.delegation_depth.saturating_add(1)
        } else {
            self.delegation_depth
        };
        child
    }
}

/// Validates structural invariants and required per-message-type JSON payload keys.
pub fn validate_envelope(env: &Envelope) -> QueueResult<()> {
    let kind = env.message_type.as_str();
    let fail = |reason: &str| {
        Err(QueueError::Validation {
            message_type: kind.to_owned(),
            reason: reason.to_owned(),
        })
    };

    if !env.payload.is_object() {
        return fail("payload must be a JSON object");
    }
    if let Some(exp) = env.expires_at_ms {
        if exp <= env.created_at_ms {
            return fail("expires_at_ms must be strictly greater than created_at_ms");
        }
    }
    if let Some(key) = &env.idempotency_key {
        if key.trim().is_empty() || key.len() > 256 {
            return fail("idempotency_key must be non-empty and <= 256 chars");
        }
    }

    let obj = env.payload.as_object().expect("checked is_object");
    let require_non_empty_str = |field: &str| -> QueueResult<()> {
        match obj.get(field).and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => Ok(()),
            _ => fail(&format!("payload.{field} must be a non-empty string")),
        }
    };

    match env.message_type {
        MessageType::UserMessage => require_non_empty_str("text")?,
        MessageType::AgentMessage => require_non_empty_str("content")?,
        MessageType::TaskRequest | MessageType::TaskAssigned => {
            require_non_empty_str("title")?;
            require_non_empty_str("instruction")?;
        }
        MessageType::TaskStarted => {}
        MessageType::TaskCompleted => require_non_empty_str("summary")?,
        MessageType::TaskFailed => require_non_empty_str("error")?,
        MessageType::TaskCancelled => require_non_empty_str("reason")?,
        MessageType::ToolRequest => {
            require_non_empty_str("tool_name")?;
            if !obj.contains_key("arguments") {
                return fail("payload.arguments is required for TOOL_REQUEST");
            }
        }
        MessageType::ToolResponse => {
            require_non_empty_str("tool_name")?;
            if !obj.contains_key("is_error") {
                return fail("payload.is_error boolean is required for TOOL_RESPONSE");
            }
        }
        MessageType::ApprovalRequest => {
            require_non_empty_str("approval_id")?;
            require_non_empty_str("requested_action")?;
            require_non_empty_str("target_resource")?;
            require_non_empty_str("reason")?;
        }
        MessageType::ApprovalResponse => {
            require_non_empty_str("approval_id")?;
            require_non_empty_str("decision")?;
        }
        MessageType::AgentHandoff => {
            require_non_empty_str("reason")?;
            require_non_empty_str("context_summary")?;
        }
        MessageType::AgentStatus => require_non_empty_str("state")?,
        MessageType::WorkflowTrigger => require_non_empty_str("workflow_id")?,
        MessageType::SystemEvent => require_non_empty_str("event")?,
        MessageType::Heartbeat => require_non_empty_str("worker_id")?,
    }

    Ok(())
}
