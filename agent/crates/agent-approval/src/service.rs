//! Durable approval service backed by the `approvals` table.

use agent_bus::{EventBus, EventKind};
use agent_storage::{
    AgentStorage, ApprovalId, NewOutboxEvent, ProjectId, TaskId, now_unix_ms,
};
use rusqlite::{OptionalExtension, params};
use serde_json::json;

use crate::error::{ApprovalError, ApprovalResult};
use crate::model::{
    ActionCategory, ApprovalDecision, ApprovalRecord, ApprovalStatus, CreateApprovalRequest,
};
use crate::policy::{ActionRequest, PolicyEngine, PolicyVerdict};

/// Persists HITL approvals and evaluates action policy.
#[derive(Clone)]
pub struct ApprovalService {
    storage: AgentStorage,
    bus: Option<EventBus>,
    policy: PolicyEngine,
}

impl ApprovalService {
    pub fn new(storage: AgentStorage, bus: Option<EventBus>) -> Self {
        Self {
            storage,
            bus,
            policy: PolicyEngine::default(),
        }
    }

    pub fn with_policy(mut self, policy: PolicyEngine) -> Self {
        self.policy = policy;
        self
    }

    pub fn storage(&self) -> &AgentStorage {
        &self.storage
    }

    pub fn policy(&self) -> &PolicyEngine {
        &self.policy
    }

    /// Evaluate policy; create a pending approval when required.
    pub async fn authorize(
        &self,
        request: ActionRequest,
    ) -> ApprovalResult<AuthorizeOutcome> {
        let scope_ok = if let Some(task_id) = &request.task_id {
            self.has_task_scope_grant(task_id, request.category.as_str())
                .await?
        } else {
            false
        };

        match self.policy.evaluate(&request, scope_ok) {
            PolicyVerdict::Allow | PolicyVerdict::TrustedForTask => {
                Ok(AuthorizeOutcome::Allowed {
                    trusted_for_task: scope_ok,
                })
            }
            PolicyVerdict::Deny { reason } => Ok(AuthorizeOutcome::Denied { reason }),
            PolicyVerdict::RequireApproval { reason } => {
                let project = request
                    .arguments
                    .get("project_id")
                    .and_then(|v| v.as_str())
                    .map(|s| ProjectId::from_string(s))
                    .transpose()?
                    .ok_or_else(|| {
                        ApprovalError::Invalid(
                            "ActionRequest.arguments.project_id is required to create approvals"
                                .into(),
                        )
                    })?;
                let created = self
                    .create(CreateApprovalRequest {
                        project_id: project,
                        task_id: request
                            .task_id
                            .as_ref()
                            .map(|t| TaskId::from_string(t.clone()))
                            .transpose()?,
                        workflow_execution_id: None,
                        requesting_agent_id: None,
                        requested_action: request.tool_name.clone(),
                        action_category: request.category.clone(),
                        target_resource: request.target_resource.clone(),
                        reason,
                        potential_impact: format!("tool `{}`", request.tool_name),
                    })
                    .await?;
                Ok(AuthorizeOutcome::NeedsApproval { approval: created })
            }
        }
    }

    pub async fn create(&self, request: CreateApprovalRequest) -> ApprovalResult<ApprovalRecord> {
        let storage = self.storage.clone();
        let bus = self.bus.clone();
        storage
            .write_tx_err(move |tx| {
                let id = ApprovalId::new();
                let now = now_unix_ms();
                let choices = json!(["approve_once", "approve_for_task", "deny", "cancel_task"]);
                tx.execute(
                    "INSERT INTO approvals (
                        id, project_id, task_id, workflow_execution_id, requesting_agent_id,
                        requested_action, action_category, target_resource, reason,
                        potential_impact, choices_json, status, resolved_by_user_id,
                        resolution_note, created_at_ms, expires_at_ms, resolved_at_ms
                    ) VALUES (
                        ?1, ?2, ?3, ?4, ?5,
                        ?6, ?7, ?8, ?9,
                        ?10, ?11, 'pending', NULL,
                        NULL, ?12, NULL, NULL
                    )",
                    params![
                        id.as_str(),
                        request.project_id.as_str(),
                        request.task_id.as_ref().map(|t| t.as_str().to_owned()),
                        request
                            .workflow_execution_id
                            .as_ref()
                            .map(|w| w.as_str().to_owned()),
                        request
                            .requesting_agent_id
                            .as_ref()
                            .map(|a| a.as_str().to_owned()),
                        request.requested_action,
                        request.action_category.as_str(),
                        request.target_resource,
                        request.reason,
                        request.potential_impact,
                        choices.to_string(),
                        now,
                    ],
                )?;
                let rec = load_approval_tx(tx, &id)?.expect("just inserted");
                if let Some(bus) = &bus {
                    let ev = NewOutboxEvent::new(
                        EventKind::ApprovalRequested.as_str(),
                        "approval",
                        id.as_str(),
                        json!({
                            "status": "pending",
                            "action": rec.requested_action,
                            "category": rec.action_category.as_str(),
                        }),
                    )
                    .with_project(rec.project_id.as_str());
                    bus.record_in_tx(tx, &ev)?;
                }
                Ok(rec)
            })
            .await
    }

    pub async fn get(&self, id: &ApprovalId) -> ApprovalResult<Option<ApprovalRecord>> {
        let id = id.clone();
        self.storage
            .read_err(move |conn| load_approval_conn(conn, &id))
            .await
    }

    pub async fn list_pending(
        &self,
        project_id: &ProjectId,
        limit: usize,
    ) -> ApprovalResult<Vec<ApprovalRecord>> {
        let project = project_id.clone();
        let limit = limit.max(1).min(500) as i64;
        self.storage
            .read_err(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id FROM approvals
                     WHERE project_id = ?1 AND status = 'pending'
                     ORDER BY created_at_ms ASC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![project.as_str(), limit], |r| {
                    r.get::<_, String>(0)
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let id = ApprovalId::from_string(row?)?;
                    if let Some(rec) = load_approval_conn(conn, &id)? {
                        out.push(rec);
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn resolve(
        &self,
        id: &ApprovalId,
        decision: ApprovalDecision,
        note: Option<String>,
    ) -> ApprovalResult<ApprovalRecord> {
        let storage = self.storage.clone();
        let bus = self.bus.clone();
        let id = id.clone();
        storage
            .write_tx_err(move |tx| {
                let mut rec = load_approval_tx(tx, &id)?.ok_or_else(|| ApprovalError::NotFound {
                    approval_id: id.to_string(),
                })?;
                if rec.status != ApprovalStatus::Pending {
                    return Err(ApprovalError::NotPending {
                        approval_id: id.to_string(),
                        status: rec.status.as_str().into(),
                    });
                }
                let now = now_unix_ms();
                let status = decision.as_status();
                tx.execute(
                    "UPDATE approvals
                     SET status = ?1, resolution_note = ?2, resolved_at_ms = ?3
                     WHERE id = ?4",
                    params![status.as_str(), note, now, id.as_str()],
                )?;
                rec.status = status;
                rec.resolution_note = note;
                rec.resolved_at_ms = Some(now);
                if let Some(bus) = &bus {
                    let ev = NewOutboxEvent::new(
                        EventKind::ApprovalResolved.as_str(),
                        "approval",
                        id.as_str(),
                        json!({
                            "status": rec.status.as_str(),
                            "decision": decision_label(decision),
                        }),
                    )
                    .with_project(rec.project_id.as_str());
                    bus.record_in_tx(tx, &ev)?;
                }
                Ok(rec)
            })
            .await
    }

    pub async fn has_task_scope_grant(
        &self,
        task_id: &str,
        action_category: &str,
    ) -> ApprovalResult<bool> {
        let task_id = task_id.to_owned();
        let cat = action_category.to_owned();
        self.storage
            .read_err(move |conn| {
                let n: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM approvals
                     WHERE task_id = ?1
                       AND action_category = ?2
                       AND status = 'approve_for_task'",
                    params![task_id, cat],
                    |r| r.get(0),
                )?;
                Ok(n > 0)
            })
            .await
    }
}

#[derive(Clone, Debug)]
pub enum AuthorizeOutcome {
    Allowed { trusted_for_task: bool },
    Denied { reason: String },
    NeedsApproval { approval: ApprovalRecord },
}

fn decision_label(d: ApprovalDecision) -> &'static str {
    match d {
        ApprovalDecision::ApproveOnce => "approve_once",
        ApprovalDecision::ApproveForTask => "approve_for_task",
        ApprovalDecision::Deny => "deny",
        ApprovalDecision::CancelTask => "cancel_task",
    }
}

fn load_approval_tx(
    tx: &rusqlite::Transaction<'_>,
    id: &ApprovalId,
) -> ApprovalResult<Option<ApprovalRecord>> {
    load_approval_conn(tx, id)
}

fn load_approval_conn(
    conn: &rusqlite::Connection,
    id: &ApprovalId,
) -> ApprovalResult<Option<ApprovalRecord>> {
    let row = conn
        .query_row(
            "SELECT id, project_id, task_id, workflow_execution_id, requesting_agent_id,
                    requested_action, action_category, target_resource, reason, potential_impact,
                    choices_json, status, resolution_note, created_at_ms, resolved_at_ms
             FROM approvals WHERE id = ?1",
            params![id.as_str()],
            |r| {
                let status_s: String = r.get(11)?;
                Ok(ApprovalRecord {
                    id: ApprovalId::from_string(r.get::<_, String>(0)?).unwrap(),
                    project_id: ProjectId::from_string(r.get::<_, String>(1)?).unwrap(),
                    task_id: r
                        .get::<_, Option<String>>(2)?
                        .and_then(|s| TaskId::from_string(s).ok()),
                    workflow_execution_id: r
                        .get::<_, Option<String>>(3)?
                        .and_then(|s| {
                            agent_storage::WorkflowExecutionId::from_string(s).ok()
                        }),
                    requesting_agent_id: r
                        .get::<_, Option<String>>(4)?
                        .and_then(|s| agent_storage::AgentId::from_string(s).ok()),
                    requested_action: r.get(5)?,
                    action_category: ActionCategory::parse(&r.get::<_, String>(6)?),
                    target_resource: r.get(7)?,
                    reason: r.get(8)?,
                    potential_impact: r.get(9)?,
                    choices_json: serde_json::from_str(&r.get::<_, String>(10)?)
                        .unwrap_or(json!([])),
                    status: ApprovalStatus::parse(&status_s).unwrap_or(ApprovalStatus::Pending),
                    resolution_note: r.get(12)?,
                    created_at_ms: r.get(13)?,
                    resolved_at_ms: r.get(14)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}
