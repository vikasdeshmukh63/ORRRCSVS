//! Workflow / execution / node-execution records and lifecycle statuses.

use agent_storage::{ProjectId, WorkflowExecutionId, WorkflowId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Queued,
    Running,
    Paused,
    WaitingForApproval,
    Completed,
    Failed,
    Cancelled,
}

impl ExecutionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::WaitingForApproval => "waiting_for_approval",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "paused" => Some(Self::Paused),
            "waiting_for_approval" => Some(Self::WaitingForApproval),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeExecStatus {
    Pending,
    Running,
    Waiting,
    Completed,
    Failed,
    Skipped,
    Cancelled,
}

impl NodeExecStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "running" => Some(Self::Running),
            "waiting" => Some(Self::Waiting),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "skipped" => Some(Self::Skipped),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_success_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Skipped)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowRecord {
    pub id: WorkflowId,
    pub project_id: ProjectId,
    pub name: String,
    pub description: String,
    pub active_version: i64,
    pub enabled: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowVersionRecord {
    pub workflow_id: WorkflowId,
    pub version: i64,
    pub trigger_spec_json: Value,
    pub node_graph_json: Value,
    pub error_policy_json: Value,
    pub retry_policy_json: Value,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowExecution {
    pub id: WorkflowExecutionId,
    pub project_id: ProjectId,
    pub workflow_id: WorkflowId,
    pub version: i64,
    pub status: ExecutionStatus,
    pub trigger_source: String,
    pub correlation_id: String,
    pub input_json: Value,
    pub output_json: Option<Value>,
    pub error_json: Option<Value>,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeExecution {
    pub execution_id: WorkflowExecutionId,
    pub node_id: String,
    pub attempt: i64,
    pub node_kind: String,
    pub status: NodeExecStatus,
    pub idempotency_key: String,
    pub input_json: Value,
    pub output_json: Option<Value>,
    pub error_json: Option<Value>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct CreateWorkflowRequest {
    pub project_id: ProjectId,
    pub name: String,
    pub description: String,
    pub graph: Value,
    pub trigger_spec: Value,
    pub retry_policy: Value,
    pub enabled: bool,
}

impl CreateWorkflowRequest {
    pub fn new(project_id: ProjectId, name: impl Into<String>, graph: Value) -> Self {
        Self {
            project_id,
            name: name.into(),
            description: String::new(),
            graph,
            trigger_spec: serde_json::json!({ "kind": "manual" }),
            retry_policy: serde_json::json!({ "max_attempts": 1, "backoff_ms": 0 }),
            enabled: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct StartExecutionRequest {
    pub workflow_id: WorkflowId,
    pub trigger_source: String,
    pub input: Value,
    pub correlation_id: Option<String>,
}

impl StartExecutionRequest {
    pub fn manual(workflow_id: WorkflowId, input: Value) -> Self {
        Self {
            workflow_id,
            trigger_source: "manual".into(),
            input,
            correlation_id: None,
        }
    }

    pub fn scheduled(workflow_id: WorkflowId, schedule_id: &str, input: Value) -> Self {
        Self {
            workflow_id,
            trigger_source: format!("schedule:{schedule_id}"),
            input,
            correlation_id: Some(schedule_id.to_owned()),
        }
    }
}
