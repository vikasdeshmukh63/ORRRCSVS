//! Durable approval records and resolution scopes.

use agent_storage::{AgentId, ApprovalId, ProjectId, TaskId, WorkflowExecutionId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    ApproveOnce,
    ApproveForTask,
    Deny,
    CancelTask,
    Expired,
}

impl ApprovalStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::ApproveOnce => "approve_once",
            Self::ApproveForTask => "approve_for_task",
            Self::Deny => "deny",
            Self::CancelTask => "cancel_task",
            Self::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "approve_once" => Some(Self::ApproveOnce),
            "approve_for_task" => Some(Self::ApproveForTask),
            "deny" => Some(Self::Deny),
            "cancel_task" => Some(Self::CancelTask),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }

    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::Pending)
    }
}

/// Operator resolution mapped onto durable status values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    ApproveOnce,
    ApproveForTask,
    Deny,
    CancelTask,
}

impl ApprovalDecision {
    pub fn as_status(self) -> ApprovalStatus {
        match self {
            Self::ApproveOnce => ApprovalStatus::ApproveOnce,
            Self::ApproveForTask => ApprovalStatus::ApproveForTask,
            Self::Deny => ApprovalStatus::Deny,
            Self::CancelTask => ApprovalStatus::CancelTask,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionCategory {
    Filesystem,
    Terminal,
    Git,
    Network,
    Browser,
    Computer,
    Payment,
    AgentRequest,
    ToolRecovery,
    External,
}

impl ActionCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Filesystem => "filesystem",
            Self::Terminal => "terminal",
            Self::Git => "git",
            Self::Network => "network",
            Self::Browser => "browser",
            Self::Computer => "computer",
            Self::Payment => "payment",
            Self::AgentRequest => "agent_request",
            Self::ToolRecovery => "tool_recovery",
            Self::External => "external",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "filesystem" => Self::Filesystem,
            "terminal" => Self::Terminal,
            "git" => Self::Git,
            "network" => Self::Network,
            "browser" => Self::Browser,
            "computer" => Self::Computer,
            "payment" => Self::Payment,
            "agent_request" => Self::AgentRequest,
            "tool_recovery" => Self::ToolRecovery,
            _ => Self::External,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub id: ApprovalId,
    pub project_id: ProjectId,
    pub task_id: Option<TaskId>,
    pub workflow_execution_id: Option<WorkflowExecutionId>,
    pub requesting_agent_id: Option<AgentId>,
    pub requested_action: String,
    pub action_category: ActionCategory,
    pub target_resource: String,
    pub reason: String,
    pub potential_impact: String,
    pub choices_json: Value,
    pub status: ApprovalStatus,
    pub resolution_note: Option<String>,
    pub created_at_ms: i64,
    pub resolved_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct CreateApprovalRequest {
    pub project_id: ProjectId,
    pub task_id: Option<TaskId>,
    pub workflow_execution_id: Option<WorkflowExecutionId>,
    pub requesting_agent_id: Option<AgentId>,
    pub requested_action: String,
    pub action_category: ActionCategory,
    pub target_resource: String,
    pub reason: String,
    pub potential_impact: String,
}
