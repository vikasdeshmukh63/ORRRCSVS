//! Phase 7 automation scheduler integration tests.

use agent_bus::EventBus;
use agent_scheduler::{
    ConcurrencyPolicy, CreateScheduleRequest, MissedRunPolicy, ScheduleKind, SchedulerService,
};
use agent_storage::AgentStorage;
use agent_workflow::{CreateWorkflowRequest, ExecutionStatus, WorkflowEngine};
use serde_json::json;
use std::path::PathBuf;
use uuid::Uuid;

fn temp_ws(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p7-sched-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn setup() -> (
    SchedulerService,
    WorkflowEngine,
    agent_storage::ProjectId,
) {
    let ws = temp_ws("setup");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let bus = EventBus::new(storage.clone());
    let workflows = WorkflowEngine::new(storage.clone(), Some(bus));
    let scheduler = SchedulerService::new(storage, workflows.clone());
    (scheduler, workflows, project_id)
}

fn echo_graph() -> serde_json::Value {
    json!({
        "nodes": [
            { "id": "t", "kind": "trigger" },
            { "id": "a", "kind": "action", "config": { "handler": "echo", "message": "scheduled" } }
        ],
        "edges": [{ "from": "t", "to": "a" }]
    })
}

#[tokio::test]
async fn once_schedule_fires_workflow() {
    let (scheduler, workflows, project_id) = setup().await;
    let (wf, _) = workflows
        .create_workflow(CreateWorkflowRequest::new(
            project_id.clone(),
            "once-flow",
            echo_graph(),
        ))
        .await
        .unwrap();

    let fire_at = 1_000_i64;
    let schedule = scheduler
        .create_schedule(CreateScheduleRequest::once(
            project_id,
            "once",
            wf.id.clone(),
            fire_at,
        ))
        .await
        .unwrap();
    assert_eq!(schedule.next_fire_ms, Some(fire_at));

    let reports = scheduler.tick(fire_at).await.unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].fired_count, 1);
    assert!(!reports[0].execution_ids.is_empty());

    let after = scheduler.get_schedule(&schedule.id).await.unwrap().unwrap();
    assert!(after.next_fire_ms.is_none());
    assert_eq!(after.last_status.as_deref(), Some("fired"));
}

#[tokio::test]
async fn interval_catch_up_fires_multiple() {
    let (scheduler, workflows, project_id) = setup().await;
    let (wf, _) = workflows
        .create_workflow(CreateWorkflowRequest::new(
            project_id.clone(),
            "interval-flow",
            echo_graph(),
        ))
        .await
        .unwrap();

    let mut req = CreateScheduleRequest::interval(
        project_id,
        "every-100ms",
        wf.id,
        100,
        1_000,
    );
    req.missed_run_policy = MissedRunPolicy::CatchUp;
    req.concurrency_policy = ConcurrencyPolicy::Allow;
    let schedule = scheduler.create_schedule(req).await.unwrap();

    let reports = scheduler.tick(1_250).await.unwrap();
    assert_eq!(reports.len(), 1);
    // due 1000, 1100, 1200 → 3 fires
    assert_eq!(reports[0].fired_count, 3);

    let after = scheduler.get_schedule(&schedule.id).await.unwrap().unwrap();
    assert!(after.next_fire_ms.unwrap() > 1_250);
}

#[tokio::test]
async fn forbid_concurrency_skips_overlapping_run() {
    let (scheduler, workflows, project_id) = setup().await;
    let graph = json!({
        "nodes": [
            { "id": "t", "kind": "trigger" },
            { "id": "gate", "kind": "human_approval", "config": {} }
        ],
        "edges": [{ "from": "t", "to": "gate" }]
    });
    let (wf, _) = workflows
        .create_workflow(CreateWorkflowRequest::new(
            project_id.clone(),
            "hold",
            graph,
        ))
        .await
        .unwrap();

    let mut req = CreateScheduleRequest::interval(project_id, "overlap", wf.id, 50, 100);
    req.concurrency_policy = ConcurrencyPolicy::Forbid;
    let schedule = scheduler.create_schedule(req).await.unwrap();

    let first = scheduler.tick(100).await.unwrap();
    assert_eq!(first[0].fired_count, 1);
    // Execution is waiting for approval → still active under correlation_id = schedule.id
    let exec_id = &first[0].execution_ids[0];
    let exec = workflows
        .get_execution(&agent_storage::WorkflowExecutionId::from_string(exec_id.clone()).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(exec.status, ExecutionStatus::WaitingForApproval);

    let second = scheduler.tick(200).await.unwrap();
    assert_eq!(second[0].fired_count, 0);
    assert!(second[0].skipped);

    let after = scheduler.get_schedule(&schedule.id).await.unwrap().unwrap();
    assert_eq!(after.last_status.as_deref(), Some("skipped_concurrency"));
    assert_eq!(after.schedule_kind, ScheduleKind::Interval);
}
