//! Phase 9 approval / policy integration tests.

use agent_approval::{
    ActionCategory, ActionRequest, ApprovalDecision, ApprovalService, ApprovalStatus,
    AuthorizeOutcome, CreateApprovalRequest, PolicyConfig, PolicyEngine,
};
use agent_bus::EventBus;
use agent_storage::AgentStorage;
use serde_json::json;
use std::path::PathBuf;
use uuid::Uuid;

fn temp_ws(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p9-appr-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn setup() -> (ApprovalService, agent_storage::ProjectId, PathBuf) {
    let ws = temp_ws("setup");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let bus = EventBus::new(storage.clone());
    let policy = PolicyEngine::new(PolicyConfig::default()).with_workspace(&ws);
    let svc = ApprovalService::new(storage, Some(bus)).with_policy(policy);
    (svc, project_id, ws)
}

#[tokio::test]
async fn create_resolve_and_task_scope_grant() {
    let (svc, project_id, _ws) = setup().await;
    // Insert a real task row so the approvals.task_id FK succeeds.
    let task_id = agent_storage::TaskId::new();
    svc.storage()
        .with_write_tx(|tx| {
            let now = agent_storage::now_unix_ms();
            tx.execute(
                "INSERT INTO tasks (
                    id, project_id, title, description, priority, status,
                    fencing_token, delegation_depth, retry_count, max_retries, progress_pct,
                    execution_plan_json, created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, 'scope', '', 1, 'running', 0, 0, 0, 3, 0, '{}', ?3, ?3)",
                rusqlite::params![task_id.as_str(), project_id.as_str(), now],
            )?;
            Ok(())
        })
        .unwrap();

    let created = svc
        .create(CreateApprovalRequest {
            project_id: project_id.clone(),
            task_id: Some(task_id.clone()),
            workflow_execution_id: None,
            requesting_agent_id: None,
            requested_action: "git_write".into(),
            action_category: ActionCategory::Git,
            target_resource: "push origin main".into(),
            reason: "git push".into(),
            potential_impact: "remote update".into(),
        })
        .await
        .unwrap();
    assert_eq!(created.status, ApprovalStatus::Pending);

    let pending = svc.list_pending(&project_id, 10).await.unwrap();
    assert_eq!(pending.len(), 1);

    let resolved = svc
        .resolve(
            &created.id,
            ApprovalDecision::ApproveForTask,
            Some("ok for this task".into()),
        )
        .await
        .unwrap();
    assert_eq!(resolved.status, ApprovalStatus::ApproveForTask);

    assert!(svc.has_task_scope_grant(task_id.as_str(), "git").await.unwrap());
}

#[tokio::test]
async fn authorize_denies_workspace_escape() {
    let (svc, project_id, _ws) = setup().await;
    let outcome = svc
        .authorize(ActionRequest {
            tool_name: "delete_file".into(),
            category: ActionCategory::Filesystem,
            target_resource: "../secret".into(),
            arguments: json!({
                "project_id": project_id.as_str(),
                "path": "../../etc/passwd"
            }),
            task_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(outcome, AuthorizeOutcome::Denied { .. }));
}

#[tokio::test]
async fn authorize_payment_needs_approval() {
    let (svc, project_id, _ws) = setup().await;
    let outcome = svc
        .authorize(ActionRequest {
            tool_name: "browser.submit".into(),
            category: ActionCategory::Payment,
            target_resource: "checkout".into(),
            arguments: json!({ "project_id": project_id.as_str() }),
            task_id: None,
        })
        .await
        .unwrap();
    match outcome {
        AuthorizeOutcome::NeedsApproval { approval } => {
            assert_eq!(approval.status, ApprovalStatus::Pending);
            assert_eq!(approval.action_category, ActionCategory::Payment);
        }
        other => panic!("expected NeedsApproval, got {other:?}"),
    }
}

#[tokio::test]
async fn approvals_survive_restart() {
    let ws = temp_ws("restart");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let svc = ApprovalService::new(storage.clone(), None);
    let created = svc
        .create(CreateApprovalRequest {
            project_id: project_id.clone(),
            task_id: None,
            workflow_execution_id: None,
            requesting_agent_id: None,
            requested_action: "run_terminal_cmd".into(),
            action_category: ActionCategory::Terminal,
            target_resource: "npm install".into(),
            reason: "install".into(),
            potential_impact: "packages".into(),
        })
        .await
        .unwrap();

    let storage2 = AgentStorage::open_workspace(&ws).unwrap();
    let svc2 = ApprovalService::new(storage2, None);
    let loaded = svc2.get(&created.id).await.unwrap().unwrap();
    assert_eq!(loaded.status, ApprovalStatus::Pending);
    assert_eq!(loaded.requested_action, "run_terminal_cmd");
}
