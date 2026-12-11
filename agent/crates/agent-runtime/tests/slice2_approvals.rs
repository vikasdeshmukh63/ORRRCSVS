//! Slice 2: ApprovalBridge durable HITL + restart while pending.

mod common;

use std::sync::Arc;
use std::time::Duration;

use agent_approval::{
    ActionCategory, ActionRequest, ApprovalDecision, ApprovalService, PolicyConfig, PolicyEngine,
};
use agent_bus::EventBus;
use agent_core::{ApprovalRequest, Approver};
use agent_runtime::{ApprovalBridge, category_for_tool};
use agent_storage::AgentStorage;
use serde_json::json;
use tokio::sync::watch;

#[tokio::test]
async fn bridge_allows_when_policy_allows() {
    let ws = common::temp_ws("s2-allow");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_uid, project_id) = storage
        .ensure_workspace_project(&ws, Some("demo"))
        .unwrap();
    let svc = ApprovalService::new(storage, None).with_policy(PolicyEngine::new(PolicyConfig {
        workspace_root: Some(ws.clone()),
        ..PolicyConfig::default()
    }));
    let (_tx, rx) = watch::channel(false);
    let bridge = ApprovalBridge::new(svc, project_id, None, Duration::from_millis(20), rx);
    let decision = bridge
        .approve(ApprovalRequest {
            id: "a1".into(),
            tool: "terminal_start".into(),
            summary: "echo hi".into(),
        })
        .await;
    assert_eq!(decision, agent_core::Decision::Allow);
    assert_eq!(category_for_tool("computer_click"), ActionCategory::Computer);
}

#[tokio::test]
async fn pending_approval_survives_restart_and_resolves() {
    let ws = common::temp_ws("s2-restart");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_uid, project_id) = storage
        .ensure_workspace_project(&ws, Some("demo"))
        .unwrap();
    let bus = EventBus::new(storage.clone());
    let svc = ApprovalService::new(storage, Some(bus)).with_policy(PolicyEngine::new(
        PolicyConfig {
            ask_every_desktop_action: true,
            workspace_root: Some(ws.clone()),
            ..PolicyConfig::default()
        },
    ));

    let outcome = svc
        .authorize(ActionRequest {
            tool_name: "computer_click".into(),
            category: ActionCategory::Computer,
            target_resource: "desktop".into(),
            arguments: json!({ "project_id": project_id.as_str() }),
            task_id: None,
        })
        .await
        .unwrap();
    let approval = match outcome {
        agent_approval::AuthorizeOutcome::NeedsApproval { approval } => approval,
        other => panic!("expected NeedsApproval, got {other:?}"),
    };

    // Restart: reopen storage/service.
    drop(svc);
    let storage2 = AgentStorage::open_workspace(&ws).unwrap();
    let svc2 = ApprovalService::new(storage2, None);
    let pending = svc2.list_pending(&project_id, 10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, approval.id);

    let (_tx, rx) = watch::channel(false);
    let bridge = Arc::new(ApprovalBridge::new(
        svc2.clone(),
        project_id.clone(),
        None,
        Duration::from_millis(20),
        rx,
    ));

    let wait = {
        let bridge = bridge.clone();
        let id = approval.id.clone();
        tokio::spawn(async move { bridge.wait_for_resolution(&id).await })
    };

    svc2.resolve(&approval.id, ApprovalDecision::Deny, Some("nope".into()))
        .await
        .unwrap();
    let status = wait.await.unwrap().unwrap();
    assert_eq!(status.as_str(), "deny");

    // Approve path via Approver trait with background resolver.
    let resolver = {
        let svc = svc2.clone();
        let project_id = project_id.clone();
        tokio::spawn(async move {
            for _ in 0..100 {
                let pending = svc.list_pending(&project_id, 10).await.unwrap();
                for p in pending {
                    let _ = svc
                        .resolve(&p.id, ApprovalDecision::ApproveOnce, None)
                        .await;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
    };
    let decision = bridge
        .approve(ApprovalRequest {
            id: "a2".into(),
            tool: "computer_click".into(),
            summary: "click".into(),
        })
        .await;
    assert_eq!(decision, agent_core::Decision::Allow);
    resolver.abort();
}
