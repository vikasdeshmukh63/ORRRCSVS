//! Bridges `agent-core::Approver` to durable `agent-approval::ApprovalService`.

use std::sync::Arc;
use std::time::Duration;

use agent_approval::{
    ActionCategory, ActionRequest, ApprovalDecision as DurableDecision, ApprovalService,
    ApprovalStatus, AuthorizeOutcome, PolicyConfig, PolicyEngine,
};
use agent_core::{ApprovalRequest, Approver, Decision};
use agent_storage::{ApprovalId, ProjectId, TaskId};
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::watch;

use crate::error::{RuntimeError, RuntimeResult};

/// Maps tool names onto durable action categories.
pub fn category_for_tool(tool_name: &str) -> ActionCategory {
    let lower = tool_name.to_ascii_lowercase();
    // Paid external APIs (YepAPI MCP/HTTP) always map to Payment so STRICT + spend limits gate.
    if lower.contains("yepapi") || lower.starts_with("mcp__yepapi__") {
        ActionCategory::Payment
    } else if lower.starts_with("terminal") || lower == "run_terminal" || lower == "run_terminal_cmd" {
        ActionCategory::Terminal
    } else if lower.starts_with("browser") {
        ActionCategory::Browser
    } else if lower.starts_with("computer") {
        ActionCategory::Computer
    } else if lower.starts_with("git") {
        ActionCategory::Git
    } else if lower.starts_with("web_") || lower.starts_with("http") {
        ActionCategory::Network
    } else if lower.contains("payment") {
        ActionCategory::Payment
    } else {
        ActionCategory::External
    }
}

/// Durable HITL approver used by AgentLoop.
pub struct ApprovalBridge {
    service: ApprovalService,
    project_id: ProjectId,
    task_id: Option<TaskId>,
    poll: Duration,
    cancel: watch::Receiver<bool>,
}

impl ApprovalBridge {
    pub fn new(
        service: ApprovalService,
        project_id: ProjectId,
        task_id: Option<TaskId>,
        poll: Duration,
        cancel: watch::Receiver<bool>,
    ) -> Self {
        Self {
            service,
            project_id,
            task_id,
            poll,
            cancel,
        }
    }

    pub fn service(&self) -> &ApprovalService {
        &self.service
    }

    /// Wait until a pending approval becomes terminal or cancel fires.
    pub async fn wait_for_resolution(
        &self,
        approval_id: &ApprovalId,
    ) -> RuntimeResult<ApprovalStatus> {
        loop {
            if *self.cancel.borrow() {
                return Err(RuntimeError::Invalid("approval wait cancelled".into()));
            }
            let rec = self
                .service
                .get(approval_id)
                .await?
                .ok_or_else(|| RuntimeError::Invalid(format!("approval {approval_id} missing")))?;
            if rec.status.is_terminal() {
                return Ok(rec.status);
            }
            let mut cancel = self.cancel.clone();
            tokio::select! {
                _ = cancel.changed() => {
                    if *self.cancel.borrow() {
                        return Err(RuntimeError::Invalid("approval wait cancelled".into()));
                    }
                }
                _ = tokio::time::sleep(self.poll) => {}
            }
        }
    }

    fn map_status(status: ApprovalStatus) -> Decision {
        match status {
            ApprovalStatus::ApproveOnce => Decision::Allow,
            ApprovalStatus::ApproveForTask => Decision::AllowForRun,
            ApprovalStatus::Deny
            | ApprovalStatus::CancelTask
            | ApprovalStatus::Expired
            | ApprovalStatus::Pending => Decision::Deny,
        }
    }
}

#[async_trait]
impl Approver for ApprovalBridge {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        let category = category_for_tool(&request.tool);
        let action = ActionRequest {
            tool_name: request.tool.clone(),
            category: category.clone(),
            target_resource: request.summary.clone(),
            arguments: json!({
                "project_id": self.project_id.as_str(),
                "summary": request.summary,
                "approval_request_id": request.id,
            }),
            task_id: self.task_id.as_ref().map(|t| t.as_str().to_owned()),
        };

        let outcome = match self.service.authorize(action).await {
            Ok(o) => o,
            Err(_) => return Decision::Deny,
        };

        match outcome {
            AuthorizeOutcome::Allowed { .. } => Decision::Allow,
            AuthorizeOutcome::Denied { .. } => Decision::Deny,
            AuthorizeOutcome::NeedsApproval { approval } => {
                match self.wait_for_resolution(&approval.id).await {
                    Ok(status) => Self::map_status(status),
                    Err(_) => Decision::Deny,
                }
            }
        }
    }
}

/// Resolve a durable approval from host / CLI / IDE.
pub async fn resolve_approval(
    service: &ApprovalService,
    id: &ApprovalId,
    decision: DurableDecision,
    note: Option<String>,
) -> RuntimeResult<agent_approval::ApprovalRecord> {
    Ok(service.resolve(id, decision, note).await?)
}

/// Build a workspace-scoped policy engine.
pub fn default_policy(workspace_root: impl Into<std::path::PathBuf>) -> PolicyEngine {
    PolicyEngine::new(PolicyConfig {
        ask_every_desktop_action: true,
        ask_git_push: true,
        workspace_root: Some(workspace_root.into()),
        ..PolicyConfig::default()
    })
}

/// Shared handle used by host APIs.
pub type SharedApprovals = Arc<ApprovalService>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yepapi_tools_are_payment() {
        assert_eq!(
            category_for_tool("mcp__yepapi__seo_keywords"),
            ActionCategory::Payment
        );
        assert_eq!(
            category_for_tool("yepapi.seo.keywords"),
            ActionCategory::Payment
        );
        assert_ne!(category_for_tool("read_file"), ActionCategory::Payment);
    }
}
