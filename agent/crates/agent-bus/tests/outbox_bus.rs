//! Phase 1 Integration Tests: `agent-bus` transactional outbox atomicity,
//! filtered pub/sub routing, and crash-before-relay backlog recovery.

use std::path::PathBuf;
use std::time::Duration;

use agent_bus::{EventBus, EventFilter, EventKind};
use agent_storage::{AgentStorage, NewOutboxEvent, StorageError, now_unix_ms, query_outbox_rows};
use rusqlite::params;
use serde_json::json;
use tokio::sync::watch;
use uuid::Uuid;

fn temp_workspace(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p1-bus-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn rolled_back_transactions_never_leak_events_to_subscribers_or_outbox() {
    let storage = AgentStorage::open_in_memory().unwrap();
    let bus = EventBus::new(storage.clone());
    let mut sub = bus.subscribe(EventFilter::all());

    let bus_for_tx = bus.clone();
    let aborted: Result<(), StorageError> = storage
        .write_tx(move |tx| {
            let ev = NewOutboxEvent::new("task.created", "task", "ghost-task", json!({}));
            bus_for_tx.record_in_tx(tx, &ev)?;
            Err(StorageError::NotFound {
                entity: "simulated_failure",
                id: "abort".into(),
            })
        })
        .await;
    assert!(aborted.is_err());

    let drained = bus.drain_once(50).await.unwrap();
    assert_eq!(drained, 0);
    assert!(sub.try_recv().is_none());
}

#[tokio::test]
async fn recovers_committed_outbox_events_in_strict_sequence_after_restart() {
    let ws = temp_workspace("crash-recovery");
    let corr = "corr-auth-build".to_owned();

    // Process Run 1: commits task + 3 domain events inside SQLite, then "crashes" before relay runs.
    {
        let storage = AgentStorage::open_workspace(&ws).unwrap();
        let (_uid, project_id) = storage.ensure_workspace_project(&ws, Some("auth-app")).unwrap();
        let bus = EventBus::new(storage.clone());
        let pid = project_id.to_string();
        let corr_clone = corr.clone();

        storage
            .write_tx(move |tx| {
                let now = now_unix_ms();
                tx.execute(
                    "INSERT INTO tasks (id, project_id, title, status, created_at_ms, updated_at_ms)
                     VALUES ('t-auth', ?1, 'Build auth', 'running', ?2, ?2)",
                    params![pid, now],
                )?;
                for kind in ["task.created", "task.assigned", "tool.started"] {
                    let ev = NewOutboxEvent::new(kind, "task", "t-auth", json!({ "step": kind }))
                        .with_project(&pid)
                        .with_correlation(Some(corr_clone.clone()), None);
                    bus.record_in_tx(tx, &ev)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        // Drop `bus` and `storage` without calling `drain_once` — simulates abrupt crash right after COMMIT.
    }

    // Process Run 2: restarts against `.orca/agent-os.db`, attaches subscriber, and runs `recover_backlog`.
    {
        let storage = AgentStorage::open_workspace(&ws).unwrap();
        let bus = EventBus::new(storage.clone());
        let mut task_only = bus.subscribe(EventFilter::prefix("task.").with_correlation(&corr));
        let mut all_events = bus.subscribe(EventFilter::all());

        let recovered = bus.recover_backlog().await.unwrap();
        assert_eq!(recovered, 3);

        let e1 = all_events.recv().await.unwrap();
        let e2 = all_events.recv().await.unwrap();
        let e3 = all_events.recv().await.unwrap();
        assert!(e1.seq < e2.seq && e2.seq < e3.seq);
        assert_eq!(e1.kind, EventKind::TaskCreated);
        assert_eq!(e2.kind, EventKind::TaskAssigned);
        assert_eq!(e3.kind, EventKind::ToolStarted);

        // Filtered subscriber receives only the two `task.*` events.
        assert_eq!(task_only.recv().await.unwrap().kind, EventKind::TaskCreated);
        assert_eq!(task_only.recv().await.unwrap().kind, EventKind::TaskAssigned);
        assert!(task_only.try_recv().is_none());

        // Second drain is a no-op because `outbox_published` was marked 1.
        assert_eq!(bus.recover_backlog().await.unwrap(), 0);
        let unpublished = storage
            .read(|conn| query_outbox_rows(conn, true, None, 10))
            .await
            .unwrap();
        assert!(unpublished.is_empty());
    }

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn background_relay_delivers_live_events_on_notify() {
    let storage = AgentStorage::open_in_memory().unwrap();
    let bus = EventBus::new(storage.clone());
    let mut sub = bus.subscribe(EventFilter::kinds(vec![EventKind::DesktopActionCompleted]));

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let relay = bus.spawn_relay(Duration::from_secs(5), cancel_rx);

    let bus_tx = bus.clone();
    storage
        .write_tx(move |tx| {
            let ev = NewOutboxEvent::new(
                "desktop.action.completed",
                "desktop_session",
                "sess-1",
                json!({ "verified": true }),
            );
            bus_tx.record_in_tx(tx, &ev)?;
            Ok(())
        })
        .await
        .unwrap();
    bus.notify_outbox();

    let received = tokio::time::timeout(Duration::from_secs(2), sub.recv())
        .await
        .expect("relay delivered within timeout")
        .unwrap();
    assert_eq!(received.kind, EventKind::DesktopActionCompleted);
    assert_eq!(received.payload["verified"], json!(true));

    let _ = cancel_tx.send(true);
    bus.notify_outbox();
    let _ = relay.await;
}
