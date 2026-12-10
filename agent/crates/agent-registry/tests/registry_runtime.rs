//! Phase 3 Agent Registry + A2A inbox worker integration tests.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_bus::EventBus;
use agent_queue::{MessageBroker, MessageType, QueueName, SqliteBroker};
use agent_registry::{
    AgentCommunicator, AgentDefinition, AgentExportDocument, AgentInboxWorker, AgentRegistry,
    HandleOutcome, ScriptedInboxHandler,
};
use agent_storage::{ActorId, AgentLifecycleState, AgentStorage};
use agent_tasks::{CreateTaskRequest, TaskManager};
use serde_json::json;
use tokio::sync::watch;
use uuid::Uuid;

fn temp_ws(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p3-reg-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn harness() -> (
    AgentStorage,
    EventBus,
    AgentRegistry,
    TaskManager,
    SqliteBroker,
    AgentCommunicator,
    agent_storage::ProjectId,
) {
    let ws = temp_ws("harness");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let bus = EventBus::new(storage.clone());
    let registry = AgentRegistry::new(storage.clone(), Some(bus.clone()));
    let tasks = TaskManager::new(storage.clone(), Some(bus.clone()));
    let broker = SqliteBroker::with_defaults(storage.clone(), Some(bus.clone()));
    let communicator = AgentCommunicator::new(broker.clone(), tasks.clone(), registry.clone());
    (storage, bus, registry, tasks, broker, communicator, project_id)
}

#[tokio::test]
async fn lifecycle_clone_export_import_and_heartbeat_timeout() {
    let (_storage, _bus, registry, _tasks, _broker, _comm, project_id) = harness().await;

    let def = AgentDefinition::new("Backend Agent", "backend")
        .with_project(project_id.clone())
        .with_instructions("Implement APIs")
        .with_tools(vec!["read_file".into(), "edit_file".into()]);
    let agent = registry.create_agent(def).await.unwrap();
    assert_eq!(agent.lifecycle_state, AgentLifecycleState::Registered);

    let started = registry.start_agent(&agent.id).await.unwrap();
    assert_eq!(started.lifecycle_state, AgentLifecycleState::Idle);

    let clone = registry
        .clone_agent(&agent.id, "Backend Agent Copy")
        .await
        .unwrap();
    assert_eq!(clone.name, "Backend Agent Copy");
    assert_ne!(clone.id, agent.id);

    let export = registry.export_agent(&agent.id).await.unwrap();
    assert_eq!(export.schema_version, AgentExportDocument::SCHEMA_VERSION);
    let imported = registry
        .import_agent(export, Some(project_id.clone()))
        .await
        .unwrap();
    assert_eq!(imported.role, "backend");

    registry.heartbeat(&agent.id).await.unwrap();
    registry
        .transition(&agent.id, AgentLifecycleState::Assigned)
        .await
        .unwrap();
    registry
        .transition(&agent.id, AgentLifecycleState::Running)
        .await
        .unwrap();

    // Simulate missed heartbeats.
    let now = agent_storage::now_unix_ms() + 60_000;
    let stale = registry.scan_stale_heartbeats(Some(now)).await.unwrap();
    assert!(stale.iter().any(|id| id == &agent.id));
    let after = registry.get_agent(&agent.id).await.unwrap().unwrap();
    assert_eq!(after.lifecycle_state, AgentLifecycleState::Failed);
}

#[tokio::test]
async fn a2a_send_message_and_inbox_worker_complete_task_assigned() {
    let (_storage, _bus, registry, tasks, _broker, communicator, project_id) = harness().await;

    let planner = registry
        .create_agent(
            AgentDefinition::new("Planner", "planner").with_project(project_id.clone()),
        )
        .await
        .unwrap();
    let backend = registry
        .create_agent(
            AgentDefinition::new("Backend", "backend").with_project(project_id.clone()),
        )
        .await
        .unwrap();
    registry.start_agent(&planner.id).await.unwrap();
    registry.start_agent(&backend.id).await.unwrap();

    let root = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "Auth module"))
        .await
        .unwrap();

    let msg = communicator
        .send_message(
            &planner.id,
            &backend.id,
            "Please prepare JWT endpoints",
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(msg.message_type, MessageType::AgentMessage);

    let (child, assigned) = communicator
        .delegate_task(
            &planner.id,
            &backend.id,
            &project_id,
            &root.id,
            "Auth API",
            "Create /login and /register",
            Some(&msg),
        )
        .await
        .unwrap();
    assert_eq!(assigned.message_type, MessageType::TaskAssigned);
    assert_eq!(assigned.task_id.as_ref().unwrap().as_str(), child.id.as_str());
    assert!(assigned.delegation_depth >= 1);

    let handler = Arc::new(ScriptedInboxHandler::new(|_agent, envelope| {
        if envelope.message_type == MessageType::TaskAssigned {
            HandleOutcome::Completed {
                result: json!({ "summary": "API ready" }),
            }
        } else if envelope.message_type == MessageType::AgentMessage {
            HandleOutcome::Completed {
                result: json!({ "acked": true }),
            }
        } else {
            HandleOutcome::Ignored
        }
    }));

    let worker = AgentInboxWorker::new(backend.id.clone(), communicator.clone(), handler)
        .with_visibility(Duration::from_secs(5));
    let (tx, rx) = watch::channel(false);

    let join = tokio::spawn(async move { worker.run_until_cancelled(rx).await });

    // Give the worker time to drain both messages.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = tx.send(true);
    let completed = join.await.unwrap().unwrap();
    assert!(completed >= 2);

    let agent = registry.get_agent(&backend.id).await.unwrap().unwrap();
    assert_eq!(agent.lifecycle_state, AgentLifecycleState::Idle);
}

#[tokio::test]
async fn circular_delegation_is_rejected_by_router() {
    let (_storage, _bus, registry, tasks, broker, communicator, project_id) = harness().await;

    let a = registry
        .create_agent(AgentDefinition::new("A", "backend").with_project(project_id.clone()))
        .await
        .unwrap();
    let b = registry
        .create_agent(AgentDefinition::new("B", "frontend").with_project(project_id.clone()))
        .await
        .unwrap();
    registry.start_agent(&a.id).await.unwrap();
    registry.start_agent(&b.id).await.unwrap();

    let root = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "Root"))
        .await
        .unwrap();

    let (_child, first) = communicator
        .delegate_task(
            &a.id,
            &b.id,
            &project_id,
            &root.id,
            "UI",
            "Build form",
            None,
        )
        .await
        .unwrap();

    // Attempt circular handoff B -> A with ancestor chain containing A.
    let mut circular = first.derive_followup(
        QueueName::AgentInbox(a.id.as_str().to_owned()),
        ActorId::Agent(b.id.as_str().to_owned()),
        ActorId::Agent(a.id.as_str().to_owned()),
        MessageType::AgentHandoff,
        json!({
            "reason": "need backend again",
            "context_summary": "UI blocked on API"
        }),
    );
    circular.ancestor_agents = vec![a.id.as_str().to_owned(), b.id.as_str().to_owned()];
    circular.delegation_depth = 2;

    let err = broker.route_and_publish(circular).await.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("circular") || msg.contains("delegation") || msg.contains("ancestor"),
        "unexpected error: {msg}"
    );
}

#[tokio::test]
async fn request_approval_persists_row_and_enqueues_approval_queue() {
    let (_storage, _bus, registry, tasks, broker, communicator, project_id) = harness().await;
    let agent = registry
        .create_agent(AgentDefinition::new("Coder", "backend").with_project(project_id.clone()))
        .await
        .unwrap();
    registry.start_agent(&agent.id).await.unwrap();
    let task = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "Push release"))
        .await
        .unwrap();

    let (approval_id, env) = communicator
        .request_approval(
            &agent.id,
            &project_id,
            Some(&task.id),
            "git push",
            "origin/main",
            "Ship release",
            "Remote branch will update",
            None,
        )
        .await
        .unwrap();

    assert_eq!(env.message_type, MessageType::ApprovalRequest);
    assert_eq!(env.queue_name, QueueName::Approval);

    let approval_key = approval_id.as_str().to_owned();
    let stored: i64 = _storage
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM approvals WHERE id = ?1 AND status = 'pending'",
                rusqlite::params![approval_key],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(stored, 1);

    let leased = broker
        .poll(
            &QueueName::Approval,
            "operator",
            Duration::from_secs(5),
        )
        .await
        .unwrap()
        .expect("approval message");
    assert_eq!(
        leased.envelope.payload["approval_id"],
        json!(approval_id.as_str())
    );
}
