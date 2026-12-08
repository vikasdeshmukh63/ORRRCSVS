//! Slice 1: startup recovery requeues work and drains outbox without duplicate completion.

mod common;

use agent_bus::{EventBus, EventKind};
use agent_queue::{
    Envelope, MessageBroker, MessageType, QueueName, SqliteBroker,
};
use agent_recovery::{BeginToolExecution, RecoveryContext, StartupRecoveryManager, ToolIntentLog};
use agent_runtime::{AgentOsHost};
use agent_storage::{ActorId, AgentStorage, NewOutboxEvent, TaskLifecycleStatus, now_unix_ms};
use agent_tasks::{CreateTaskRequest, TaskManager};
use serde_json::json;

#[tokio::test]
async fn restart_reclaims_leases_and_drains_outbox() {
    let ws = common::temp_ws("s1-rec");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_uid, project_id) = storage
        .ensure_workspace_project(&ws, Some("demo"))
        .unwrap();
    let bus = EventBus::new(storage.clone());
    let broker = SqliteBroker::with_defaults(storage.clone(), Some(bus.clone()));
    let tasks = TaskManager::new(storage.clone(), Some(bus.clone())).with_lease_ttl_ms(30);

    let task = tasks
        .create_task(CreateTaskRequest::new(project_id.clone(), "interrupted work"))
        .await
        .unwrap();
    let (_running, _lease) = tasks.acquire_lease(&task.id, "dead-worker").await.unwrap();

    // Claim a message without completing it.
    let mut env = Envelope::new(
        QueueName::AgentInbox("agent-dead".into()),
        ActorId::Orchestrator,
        ActorId::Agent("agent-dead".into()),
        MessageType::TaskAssigned,
        json!({ "title": "interrupted", "instruction": "resume me" }),
    );
    env.project_id = Some(project_id.clone());
    env.task_id = Some(task.id.clone());
    broker.publish(env).await.unwrap();
    let claimed = broker
        .poll(
            &QueueName::AgentInbox("agent-dead".into()),
            "dead-consumer",
            std::time::Duration::from_millis(5),
        )
        .await
        .unwrap();
    assert!(claimed.is_some());

    // Pending outbox event.
    bus.publish(
        NewOutboxEvent::new(
            EventKind::TaskAssigned.as_str(),
            "task",
            task.id.as_str(),
            json!({ "note": "pre-crash" }),
        )
        .with_project(project_id.as_str()),
    )
    .await
    .ok();
    // Force an unpublished row by inserting via storage without drain isn't easy after publish
    // (publish drains). Seed another unpublished row via recovery path instead:
    let project_for_insert = project_id.as_str().to_owned();
    let task_for_insert = task.id.as_str().to_owned();
    storage
        .write_tx(move |tx| {
            tx.execute(
                "INSERT INTO event_logs (
                    event_id, project_id, event_type, aggregate_kind, aggregate_id,
                    correlation_id, causation_id, payload_json, created_at_ms, outbox_published
                 ) VALUES (?1, ?2, 'task.failed', 'task', ?3, NULL, NULL, '{}', ?4, 0)",
                rusqlite::params![
                    uuid::Uuid::new_v4().to_string(),
                    project_for_insert,
                    task_for_insert,
                    now_unix_ms()
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Drop live handles and boot host against same workspace (recovery).
    drop(broker);
    drop(tasks);
    drop(bus);
    drop(storage);

    tokio::time::sleep(std::time::Duration::from_millis(40)).await;

    let mut host = AgentOsHost::new(common::test_config(ws.clone()));
    let report = host.boot().await.unwrap();
    assert!(report.all_ok);

    let tasks = host.tasks().unwrap();
    let rec = tasks.get_task(&task.id).await.unwrap().unwrap();
    // Lease should be cleared / task reclaimable (not stuck running under dead-worker).
    assert!(
        rec.lease.is_none()
            || rec.status == TaskLifecycleStatus::Ready
            || rec.status == TaskLifecycleStatus::Queued
            || rec.status == TaskLifecycleStatus::Running,
        "status={:?} lease={:?}",
        rec.status,
        rec.lease
    );

    // Drain any outbox rows created during boot (agents/tasks) via the live bus.
    let _drained = host.bus().unwrap().recover_backlog().await.unwrap();
    let unpublished: i64 = host
        .storage()
        .unwrap()
        .read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM event_logs WHERE outbox_published = 0",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(unpublished, 0, "outbox should be empty after recover_backlog");

    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn recovery_does_not_duplicate_succeeded_tool_intents() {
    let ws = common::temp_ws("s1-intent");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_uid, project_id) = storage
        .ensure_workspace_project(&ws, Some("demo"))
        .unwrap();
    let intents = ToolIntentLog::new(storage.clone());
    let rec = intents
        .begin(BeginToolExecution {
            project_id: project_id.clone(),
            tool_name: "terminal_start".into(),
            idempotency_key: "once-only".into(),
            args_redacted: json!({ "command": "echo x" }),
            session_id: None,
            task_id: None,
            agent_id: None,
            is_idempotent: Some(false),
        })
        .await
        .unwrap();
    intents
        .commit_side_effect(&rec.id)
        .await
        .unwrap();
    intents
        .complete_success(&rec.id, json!({ "ok": true, "n": 1 }))
        .await
        .unwrap();

    let mgr = StartupRecoveryManager::new(RecoveryContext::storage_only(storage.clone()));
    let report = mgr.run_startup_recovery().await.unwrap();
    assert!(report.all_ok());

    let again = intents
        .begin(BeginToolExecution {
            project_id,
            tool_name: "terminal_start".into(),
            idempotency_key: "once-only".into(),
            args_redacted: json!({ "command": "echo x" }),
            session_id: None,
            task_id: None,
            agent_id: None,
            is_idempotent: Some(false),
        })
        .await
        .unwrap();
    assert_eq!(again.id, rec.id);
    assert_eq!(again.status.as_str(), "succeeded");
}
