//! Phase 3 Task Engine integration tests.

use agent_bus::{EventBus, EventFilter, EventKind};
use agent_storage::{AgentStorage, TaskLifecycleStatus};
use agent_tasks::{CreateTaskRequest, TaskError, TaskManager, TaskPriority};
use serde_json::json;
use std::path::PathBuf;
use uuid::Uuid;

fn temp_ws(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p3-tasks-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn setup() -> (AgentStorage, EventBus, TaskManager, agent_storage::ProjectId) {
    let ws = temp_ws("setup");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let bus = EventBus::new(storage.clone());
    let tasks = TaskManager::new(storage.clone(), Some(bus.clone())).with_lease_ttl_ms(2_000);
    (storage, bus, tasks, project_id)
}

#[tokio::test]
async fn creates_ready_and_blocked_tasks_with_outbox_events() {
    let (_storage, bus, tasks, project_id) = setup().await;
    let mut events = bus.subscribe(EventFilter::kinds(vec![EventKind::TaskCreated]));

    let root = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "Root goal"))
        .await
        .unwrap();
    assert_eq!(root.status, TaskLifecycleStatus::Ready);

    let child = tasks
        .create_task(
            CreateTaskRequest::new(project_id.clone(), "Child")
                .with_parent(root.id.clone())
                .with_depends_on(vec![root.id.clone()])
                .with_priority(TaskPriority::High),
        )
        .await
        .unwrap();
    assert_eq!(child.status, TaskLifecycleStatus::Blocked);

    bus.drain_once(64).await.unwrap();
    let first = events.try_recv().expect("task.created");
    assert_eq!(first.aggregate_id, root.id.as_str());
}

#[tokio::test]
async fn dependency_dag_promotes_blocked_tasks_and_rejects_cycles() {
    let (_storage, _bus, tasks, project_id) = setup().await;

    let a = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "A"))
        .await
        .unwrap();
    let b = tasks
        .create_task(
            CreateTaskRequest::new(project_id.clone(), "B").with_depends_on(vec![a.id.clone()]),
        )
        .await
        .unwrap();
    let c = tasks
        .create_task(
            CreateTaskRequest::new(project_id.clone(), "C").with_depends_on(vec![b.id.clone()]),
        )
        .await
        .unwrap();

    // Cycle C -> A would close A <- B <- C <- A
    let err = tasks.add_dependency(&a.id, &c.id).await.unwrap_err();
    assert!(matches!(err, TaskError::DependencyCycle { .. }));

    let (a_run, lease) = tasks.acquire_lease(&a.id, "worker-1").await.unwrap();
    assert_eq!(a_run.status, TaskLifecycleStatus::Running);
    tasks
        .complete_task(&a.id, &lease.token, json!({ "summary": "A done" }))
        .await
        .unwrap();

    let b_after = tasks.get_task(&b.id).await.unwrap().unwrap();
    assert_eq!(b_after.status, TaskLifecycleStatus::Ready);

    let (b_run, b_lease) = tasks.acquire_lease(&b.id, "worker-2").await.unwrap();
    assert_eq!(b_run.status, TaskLifecycleStatus::Running);
    tasks
        .complete_task(&b.id, &b_lease.token, json!({ "summary": "B done" }))
        .await
        .unwrap();

    let c_after = tasks.get_task(&c.id).await.unwrap().unwrap();
    assert_eq!(c_after.status, TaskLifecycleStatus::Ready);
}

#[tokio::test]
async fn lease_fencing_blocks_stale_workers_and_reclaim_restores_ready() {
    let (_storage, _bus, tasks, project_id) = setup().await;
    let task = tasks
        .create_task(CreateTaskRequest::new(project_id, "Lease me"))
        .await
        .unwrap();

    let (_rec, lease) = tasks.acquire_lease(&task.id, "worker-a").await.unwrap();
    let renewed = tasks
        .renew_lease(&task.id, &lease.token, lease.fencing_token)
        .await
        .unwrap();
    assert_eq!(renewed.fencing_token, lease.fencing_token);

    let stale = tasks
        .renew_lease(&task.id, &lease.token, lease.fencing_token - 1)
        .await
        .unwrap_err();
    assert!(matches!(stale, TaskError::FencingMismatch { .. }));

    // Force expiry and reclaim.
    let now = agent_storage::now_unix_ms() + 60_000;
    let report = tasks.reclaim_expired_leases(Some(now)).await.unwrap();
    assert_eq!(report.reclaimed_task_ids.len(), 1);

    let again = tasks.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(again.status, TaskLifecycleStatus::Ready);
    assert!(again.lease.is_none());
}

#[tokio::test]
async fn reconstruct_context_includes_dependency_results() {
    let (_storage, _bus, tasks, project_id) = setup().await;
    let parent = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "Parent"))
        .await
        .unwrap();
    let child = tasks
        .create_task(
            CreateTaskRequest::new(project_id, "Child").with_depends_on(vec![parent.id.clone()]),
        )
        .await
        .unwrap();

    let (_p, lease) = tasks.acquire_lease(&parent.id, "w").await.unwrap();
    tasks
        .complete_task(&parent.id, &lease.token, json!({ "answer": 42 }))
        .await
        .unwrap();

    let ctx = tasks.reconstruct_context(&child.id).await.unwrap();
    assert_eq!(ctx["task"]["title"], "Child");
    assert_eq!(ctx["dependencies"][0]["result"]["answer"], 42);
}
