//! Phase 4 queue-driven OrchestratorService integration tests.

use std::path::PathBuf;
use std::time::Duration;

use agent_bus::EventBus;
use agent_orch::{
    ExecutionStrategy, OrchestratorConfig, OrchestratorService, demo_auth_plan,
};
use agent_queue::SqliteBroker;
use agent_registry::AgentRegistry;
use agent_storage::{AgentStorage, TaskLifecycleStatus};
use agent_tasks::TaskManager;
use tokio::sync::watch;
use uuid::Uuid;

fn temp_ws(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p4-orch-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn build(strategy: ExecutionStrategy) -> OrchestratorService {
    let ws = temp_ws(strategy.as_str());
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let bus = EventBus::new(storage.clone());
    let registry = AgentRegistry::new(storage.clone(), Some(bus.clone()));
    let tasks = TaskManager::new(storage.clone(), Some(bus.clone()));
    let broker = SqliteBroker::with_defaults(storage.clone(), Some(bus.clone()));
    let config = OrchestratorConfig::new(project_id)
        .with_strategy(strategy);
    OrchestratorService::new(storage, registry, tasks, broker, Some(bus), config)
}

#[tokio::test]
async fn parallel_auth_plan_completes_backend_and_frontend_before_testing() {
    let orch = build(ExecutionStrategy::Parallel).await;
    let plan = demo_auth_plan();
    let handler = OrchestratorService::completing_handler(orch.tasks().clone());
    let (tx, rx) = watch::channel(false);

    let run = tokio::spawn({
        let orch = orch.clone();
        async move {
            orch.run_plan_with_handler("Build auth module", plan, handler, rx)
                .await
        }
    });

    // Allow workers to drain the DAG.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let _ = tx.send(true);
    let report = run.await.unwrap().unwrap();

    assert!(report.succeeded, "report={report:?}");
    assert_eq!(report.tasks.len(), 5);
    assert!(
        report
            .tasks
            .iter()
            .all(|t| t.status == TaskLifecycleStatus::Completed)
    );

    let by_title: std::collections::HashMap<_, _> = report
        .tasks
        .iter()
        .map(|t| (t.title.clone(), t.clone()))
        .collect();
    assert!(by_title["Auth API"].updated_at_ms <= by_title["Test auth"].updated_at_ms);
    assert!(by_title["Auth UI"].updated_at_ms <= by_title["Test auth"].updated_at_ms);
}

#[tokio::test]
async fn sequential_strategy_assigns_one_ready_task_at_a_time() {
    let orch = build(ExecutionStrategy::Sequential).await;
    let plan = demo_auth_plan();
    let (root, correlation, id_map) = orch.submit_plan("seq auth", &plan).await.unwrap();
    let first = orch
        .dispatch_ready(&root, &id_map, &plan, &correlation)
        .await
        .unwrap();
    assert_eq!(first, 1, "sequential dispatches a single ready task");

    // Research should be the only ready/assigned work initially.
    let research_id = id_map.get("research").unwrap();
    let research = orch.tasks().get_task(research_id).await.unwrap().unwrap();
    assert!(research.assigned_agent_id.is_some());
}

#[tokio::test]
async fn recover_interrupted_reclaims_expired_leases() {
    let orch = build(ExecutionStrategy::Parallel).await;
    let agents = orch.ensure_role_agents().await.unwrap();
    let plan = demo_auth_plan();
    let (root, correlation, id_map) = orch.submit_plan("recover", &plan).await.unwrap();
    orch.dispatch_ready(&root, &id_map, &plan, &correlation)
        .await
        .unwrap();

    let research_id = id_map.get("research").unwrap().clone();
    let agent = agents.get(&agent_orch::AgentRole::Research).unwrap();
    let (_task, lease) = orch
        .tasks()
        .acquire_lease(&research_id, agent.as_str())
        .await
        .unwrap();
    assert!(!lease.token.is_empty());

    // Force reclaim as if the worker crashed past the lease TTL.
    let future = agent_storage::now_unix_ms() + 120_000;
    let reclaimed = orch
        .tasks()
        .reclaim_expired_leases(Some(future))
        .await
        .unwrap();
    assert_eq!(reclaimed.reclaimed_task_ids.len(), 1);

    let _recovered = orch.recover_interrupted().await.unwrap();
    let after = orch.tasks().get_task(&research_id).await.unwrap().unwrap();
    assert_eq!(after.status, TaskLifecycleStatus::Ready);
}

#[tokio::test]
async fn hitl_strategy_requests_approval_before_write_roles() {
    let orch = build(ExecutionStrategy::HumanInTheLoop).await;
    let plan = demo_auth_plan();
    let (root, correlation, id_map) = orch.submit_plan("hitl", &plan).await.unwrap();

    // Complete research first so backend/frontend become ready.
    let research_id = id_map.get("research").unwrap().clone();
    let agents = orch.ensure_role_agents().await.unwrap();
    let research_agent = agents.get(&agent_orch::AgentRole::Research).unwrap();
    orch.communicator()
        .assign_task_to_agent(
            research_agent,
            &orch.tasks().get_task(&research_id).await.unwrap().unwrap(),
            "research now",
            None,
            Some(correlation.clone()),
        )
        .await
        .unwrap();
    let (_t, lease) = orch
        .tasks()
        .acquire_lease(&research_id, research_agent.as_str())
        .await
        .unwrap();
    orch.tasks()
        .complete_task(&research_id, &lease.token, serde_json::json!({ "ok": true }))
        .await
        .unwrap();
    let project_id = orch.tasks().get_task(&root).await.unwrap().unwrap().project_id;
    orch.tasks().resolve_ready(&project_id).await.unwrap();

    let assigned = orch
        .dispatch_ready(&root, &id_map, &plan, &correlation)
        .await
        .unwrap();
    // Backend/frontend should be gated; testing/reviewer not ready yet.
    assert_eq!(assigned, 0);

    let backend = orch
        .tasks()
        .get_task(id_map.get("backend").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        backend.status,
        TaskLifecycleStatus::WaitingForApproval,
        "write roles require HITL approval"
    );
}
