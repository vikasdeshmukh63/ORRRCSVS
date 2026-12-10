//! Phase 9–10 Command Center snapshot + threat/perf gate tests.

use agent_approval::{ApprovalService, CreateApprovalRequest, ActionCategory};
use agent_bus::EventBus;
use agent_command_center::{CommandCenterContext, CommandCenterSection, CommandCenterService};
use agent_queue::SqliteBroker;
use agent_recovery::{BeginToolExecution, ToolIntentLog};
use agent_storage::AgentStorage;
use agent_tasks::{CreateTaskRequest, TaskManager};
use agent_workflow::{CreateWorkflowRequest, WorkflowEngine};
use serde_json::json;
use std::path::PathBuf;
use uuid::Uuid;

fn temp_ws(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p9-cc-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn setup() -> (
    CommandCenterService,
    agent_storage::ProjectId,
    AgentStorage,
    TaskManager,
    WorkflowEngine,
    ApprovalService,
) {
    let ws = temp_ws("setup");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let bus = EventBus::new(storage.clone());
    let broker = SqliteBroker::with_defaults(storage.clone(), Some(bus.clone()));
    let tasks = TaskManager::new(storage.clone(), Some(bus.clone()));
    let workflows = WorkflowEngine::new(storage.clone(), Some(bus.clone()));
    let approvals = ApprovalService::new(storage.clone(), Some(bus.clone()));
    let cc = CommandCenterService::new(
        CommandCenterContext::new(storage.clone())
            .with_broker(broker)
            .with_tasks(tasks.clone())
            .with_workflows(workflows.clone())
            .with_approvals(approvals.clone()),
    );
    (cc, project_id, storage, tasks, workflows, approvals)
}

#[test]
fn exposes_all_eight_sections() {
    assert_eq!(CommandCenterService::sections().len(), 8);
    assert_eq!(
        CommandCenterService::sections()[0],
        CommandCenterSection::Dashboard
    );
    assert_eq!(
        CommandCenterService::sections()[7],
        CommandCenterSection::ExecutionInspector
    );
}

#[tokio::test]
async fn snapshot_covers_eight_panels_and_passes_gates() {
    let (cc, project_id, storage, tasks, workflows, approvals) = setup().await;

    let _task = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "Ship feature"))
        .await
        .unwrap();

    let graph = json!({
        "nodes": [
            { "id": "t", "kind": "trigger" },
            { "id": "a", "kind": "action", "config": { "handler": "echo", "message": "hi" } }
        ],
        "edges": [{ "from": "t", "to": "a" }]
    });
    let (_wf, _) = workflows
        .create_workflow(CreateWorkflowRequest::new(
            project_id.clone(),
            "daily",
            graph,
        ))
        .await
        .unwrap();

    let _ = approvals
        .create(CreateApprovalRequest {
            project_id: project_id.clone(),
            task_id: None,
            workflow_execution_id: None,
            requesting_agent_id: None,
            requested_action: "http.post".into(),
            action_category: ActionCategory::Network,
            target_resource: "https://api.example/charge".into(),
            reason: "egress".into(),
            potential_impact: "payment".into(),
        })
        .await
        .unwrap();

    // Seed a message with a secret that must be scrubbed in Message Center.
    storage
        .with_write_tx(|tx| {
            let now = agent_storage::now_unix_ms();
            tx.execute(
                "INSERT INTO messages (
                    message_id, project_id, queue_name, original_queue, sender_id, receiver_id,
                    message_type, priority, payload_json, correlation_id, status,
                    available_at_ms, created_at_ms
                ) VALUES (
                    ?1, ?2, 'incoming_messages', 'incoming_messages', 'user:op', 'orchestrator',
                    'USER_MESSAGE', 1, ?3, ?4, 'QUEUED', ?5, ?5
                )",
                rusqlite::params![
                    Uuid::new_v4().to_string(),
                    project_id.as_str(),
                    json!({
                        "text": "use Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.aaa.bbb",
                        "cookie": "session=supersecret"
                    })
                    .to_string(),
                    Uuid::new_v4().to_string(),
                    now,
                ],
            )?;
            Ok(())
        })
        .unwrap();

    let tools = ToolIntentLog::new(storage);
    let _ = tools
        .begin(BeginToolExecution {
            project_id: project_id.clone(),
            tool_name: "read_file".into(),
            idempotency_key: "cc-read-1".into(),
            args_redacted: json!({ "path": "README.md" }),
            session_id: None,
            task_id: None,
            agent_id: None,
            is_idempotent: Some(true),
        })
        .await
        .unwrap();

    let snap = cc.snapshot(&project_id).await.unwrap();
    assert_eq!(snap.project_id, project_id.as_str());
    assert!(!snap.workflows.is_empty());
    assert!(snap.workflow_graph.is_some());
    assert_eq!(snap.task_board.len(), 7);
    assert!(!snap.executions.pending_approvals.is_empty());
    assert!(!snap.messages.is_empty());

    let payload = snap.messages[0].payload_scrubbed.to_string();
    assert!(!payload.contains("supersecret"));
    assert!(payload.contains("REDACTED") || payload.contains("[REDACTED]"));

    assert!(snap.threat_gates.ok);
    assert!(snap.threat_gates.secrets_scrubbed);
    assert!(snap.threat_gates.non_idempotent_guard_active);
    assert!(snap.perf_gates.within_budget);
    assert!(snap.perf_gates.rows_returned <= snap.perf_gates.snapshot_row_budget);

    // All 8 conceptual sections present on the DTO.
    let _ = (
        &snap.dashboard,
        &snap.agents,
        &snap.messages,
        &snap.queue_monitor,
        &snap.workflows,
        &snap.computer,
        &snap.task_board,
        &snap.executions,
    );
}

#[tokio::test]
async fn workflow_inspector_returns_node_statuses() {
    let (cc, project_id, _storage, _tasks, workflows, _approvals) = setup().await;
    let graph = json!({
        "nodes": [
            { "id": "t", "kind": "trigger" },
            { "id": "a", "kind": "action", "config": { "handler": "echo", "message": "x" } }
        ],
        "edges": [{ "from": "t", "to": "a" }]
    });
    let (wf, _) = workflows
        .create_workflow(CreateWorkflowRequest::new(project_id, "inspect", graph))
        .await
        .unwrap();
    let exec = workflows
        .start_and_run(agent_workflow::StartExecutionRequest::manual(
            wf.id.clone(),
            json!({}),
        ))
        .await
        .unwrap();

    let view = cc
        .workflow_inspector(wf.id.as_str(), Some(exec.id.as_str()))
        .await
        .unwrap();
    assert_eq!(view.nodes.len(), 2);
    assert!(view.nodes.iter().any(|n| n.id == "a" && n.status.as_deref() == Some("completed")));
}
