//! Phase 8 startup crash recovery integration tests.

use agent_bus::EventBus;
use agent_queue::SqliteBroker;
use agent_recovery::{
    AmbiguousResolution, BeginToolExecution, RecoveryContext, RecoveryStep, StartupRecoveryManager,
    is_forced_non_idempotent,
};
use agent_storage::{AgentStorage, TaskLifecycleStatus, now_unix_ms};
use agent_tasks::{CreateTaskRequest, TaskManager};
use agent_workflow::{CreateWorkflowRequest, ExecutionStatus, StartExecutionRequest, WorkflowEngine};
use serde_json::json;
use std::path::PathBuf;
use uuid::Uuid;

fn temp_ws(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p8-rec-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn full_stack() -> (
    StartupRecoveryManager,
    TaskManager,
    agent_storage::ProjectId,
    AgentStorage,
) {
    let ws = temp_ws("full");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let bus = EventBus::new(storage.clone());
    let broker = SqliteBroker::with_defaults(storage.clone(), Some(bus.clone()));
    let tasks = TaskManager::new(storage.clone(), Some(bus.clone())).with_lease_ttl_ms(50);
    let workflows = WorkflowEngine::new(storage.clone(), Some(bus.clone()));
    let mgr = StartupRecoveryManager::new(
        RecoveryContext::storage_only(storage.clone())
            .with_bus(bus)
            .with_broker(broker)
            .with_tasks(tasks.clone())
            .with_workflows(workflows),
    );
    (mgr, tasks, project_id, storage)
}

#[test]
fn forced_non_idempotent_classifier() {
    assert!(is_forced_non_idempotent("git_write"));
    assert!(is_forced_non_idempotent("computer.click"));
    assert!(is_forced_non_idempotent("browser.submit"));
    assert!(is_forced_non_idempotent("http.post"));
    assert!(is_forced_non_idempotent("run_terminal_cmd"));
    assert!(!is_forced_non_idempotent("read_file"));
    assert!(!is_forced_non_idempotent("memory_search"));
}

#[tokio::test]
async fn seven_steps_run_on_clean_database() {
    let (mgr, _tasks, _project, _storage) = full_stack().await;
    let report = mgr.run_startup_recovery().await.unwrap();
    assert!(report.all_ok());
    assert_eq!(report.steps.len(), 7);
    for (i, step) in RecoveryStep::ALL.iter().enumerate() {
        assert_eq!(report.steps[i].step_number, step.number());
        assert!(report.steps[i].ok);
    }
    assert_eq!(report.steps[0].step, "verify_storage");
    assert_eq!(report.steps[5].step, "classify_tool_executions");
    assert_eq!(report.steps[6].step, "resume_workflows");
}

#[tokio::test]
async fn non_idempotent_running_tool_becomes_ambiguous_and_parks_task() {
    let (mgr, tasks, project_id, _storage) = full_stack().await;

    let task = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "pay invoice"))
        .await
        .unwrap();
    let (_running, lease) = tasks.acquire_lease(&task.id, "worker-1").await.unwrap();
    assert_eq!(lease.owner, "worker-1");

    let intent = mgr
        .tools()
        .begin(BeginToolExecution {
            project_id: project_id.clone(),
            tool_name: "http.post".into(),
            idempotency_key: format!("pay-{}", task.id),
            args_redacted: json!({ "url": "https://pay.example/charge" }),
            session_id: None,
            task_id: Some(task.id.clone()),
            agent_id: None,
            is_idempotent: Some(false),
        })
        .await
        .unwrap();
    assert!(!intent.is_idempotent);
    assert_eq!(intent.status, agent_recovery::ToolExecStatus::Running);

    // Simulate crash: never commit_side_effect / complete.
    let report = mgr.run_startup_recovery().await.unwrap();
    assert!(report.all_ok());
    assert_eq!(report.ambiguous_tool_execution_ids.len(), 1);
    assert_eq!(report.ambiguous_tool_execution_ids[0], intent.id);
    assert!(!report.approval_ids.is_empty());

    let after = tasks.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(after.status, TaskLifecycleStatus::WaitingForApproval);

    let tool = mgr.tools().get(&intent.id).await.unwrap().unwrap();
    assert_eq!(tool.status, agent_recovery::ToolExecStatus::AmbiguousCrash);

    // Operator chooses skip → task returns to ready.
    mgr.resolve_ambiguous(&intent.id, AmbiguousResolution::Skip)
        .await
        .unwrap();
    let resolved = tasks.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(resolved.status, TaskLifecycleStatus::Ready);
    let tool2 = mgr.tools().get(&intent.id).await.unwrap().unwrap();
    assert_eq!(tool2.status, agent_recovery::ToolExecStatus::Cancelled);
}

#[tokio::test]
async fn idempotent_running_tool_fails_safe_without_approval() {
    let (mgr, tasks, project_id, _storage) = full_stack().await;
    let task = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "read docs"))
        .await
        .unwrap();
    let _ = tasks.acquire_lease(&task.id, "w").await.unwrap();

    let intent = mgr
        .tools()
        .begin(BeginToolExecution {
            project_id,
            tool_name: "read_file".into(),
            idempotency_key: "read-1".into(),
            args_redacted: json!({ "path": "README.md" }),
            session_id: None,
            task_id: Some(task.id.clone()),
            agent_id: None,
            is_idempotent: Some(true),
        })
        .await
        .unwrap();

    let report = mgr.run_startup_recovery().await.unwrap();
    assert!(report.ambiguous_tool_execution_ids.is_empty());
    let tool = mgr.tools().get(&intent.id).await.unwrap().unwrap();
    assert_eq!(tool.status, agent_recovery::ToolExecStatus::Failed);
    assert_eq!(tool.error_text.as_deref(), Some("interrupted_safe_retry"));

    // Parent task is not forced into WaitingForApproval for idempotent tools.
    let after = tasks.get_task(&task.id).await.unwrap().unwrap();
    assert_ne!(after.status, TaskLifecycleStatus::WaitingForApproval);
}

#[tokio::test]
async fn committed_side_effect_closes_as_succeeded() {
    let (mgr, _tasks, project_id, _storage) = full_stack().await;
    let intent = mgr
        .tools()
        .begin(BeginToolExecution {
            project_id,
            tool_name: "git_write".into(),
            idempotency_key: "commit-1".into(),
            args_redacted: json!({ "files": ["a.rs"] }),
            session_id: None,
            task_id: None,
            agent_id: None,
            is_idempotent: Some(false),
        })
        .await
        .unwrap();
    mgr.tools().commit_side_effect(&intent.id).await.unwrap();

    let report = mgr.run_startup_recovery().await.unwrap();
    assert!(report.ambiguous_tool_execution_ids.is_empty());
    let tool = mgr.tools().get(&intent.id).await.unwrap().unwrap();
    assert_eq!(tool.status, agent_recovery::ToolExecStatus::Succeeded);
    assert!(tool.side_effect_committed);
}

#[tokio::test]
async fn expires_zombie_sessions_and_reclaims_task_leases() {
    let (mgr, tasks, project_id, storage) = full_stack().await;
    let task = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "long job"))
        .await
        .unwrap();
    let _ = tasks.acquire_lease(&task.id, "dead-worker").await.unwrap();

    let session = mgr
        .tools()
        .open_session(&project_id, 42, Some(&task.id), 1)
        .await
        .unwrap();

    // Force both leases into the past (TaskManager clamps TTL to >=1s).
    let past = now_unix_ms() - 5_000;
    storage
        .with_write_tx(|tx| {
            tx.execute(
                "UPDATE tasks SET lease_expires_ms = ?1 WHERE id = ?2",
                rusqlite::params![past, task.id.as_str()],
            )?;
            tx.execute(
                "UPDATE execution_sessions SET lease_expires_ms = ?1 WHERE id = ?2",
                rusqlite::params![past, session.as_str()],
            )?;
            Ok(())
        })
        .unwrap();

    let report = mgr.run_startup_recovery().await.unwrap();
    assert!(report.all_ok());

    let expired = report.steps[3].counts["expired_sessions"].as_u64().unwrap_or(0);
    assert!(expired >= 1, "session {session} should expire");

    let reclaimed = report.steps[4].counts["reclaimed"].as_u64().unwrap_or(0);
    assert!(reclaimed >= 1, "task lease should be reclaimed");

    let after = tasks.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(after.status, TaskLifecycleStatus::Ready);
}

#[tokio::test]
async fn resumes_interrupted_workflows() {
    let (mgr, _tasks, project_id, storage) = full_stack().await;
    let bus = EventBus::new(storage.clone());
    let workflows = WorkflowEngine::new(storage, Some(bus));
    let graph = json!({
        "nodes": [
            { "id": "t", "kind": "trigger" },
            { "id": "a", "kind": "action", "config": { "handler": "echo", "message": "ok" } }
        ],
        "edges": [{ "from": "t", "to": "a" }]
    });
    let (wf, _) = workflows
        .create_workflow(CreateWorkflowRequest::new(project_id, "rec-wf", graph))
        .await
        .unwrap();
    let started = workflows
        .start_execution(StartExecutionRequest::manual(wf.id, json!({})))
        .await
        .unwrap();
    assert_eq!(started.status, ExecutionStatus::Running);

    let report = mgr.run_startup_recovery().await.unwrap();
    assert!(report
        .recovered_workflow_execution_ids
        .iter()
        .any(|id| id == started.id.as_str()));
    let final_exec = workflows.get_execution(&started.id).await.unwrap().unwrap();
    assert_eq!(final_exec.status, ExecutionStatus::Completed);
}

#[tokio::test]
async fn two_phase_intent_log_round_trip() {
    let (mgr, _tasks, project_id, _storage) = full_stack().await;
    let now = now_unix_ms();
    let intent = mgr
        .tools()
        .begin(BeginToolExecution {
            project_id,
            tool_name: "read_file".into(),
            idempotency_key: format!("rt-{now}"),
            args_redacted: json!({ "path": "x" }),
            session_id: None,
            task_id: None,
            agent_id: None,
            is_idempotent: Some(true),
        })
        .await
        .unwrap();
    let done = mgr
        .tools()
        .complete_success(&intent.id, json!({ "bytes": 12 }))
        .await
        .unwrap();
    assert_eq!(done.status, agent_recovery::ToolExecStatus::Succeeded);
    assert!(done.side_effect_committed);
}
