//! Phase 1 Integration Tests: `agent-storage` 21-table schema, WAL persistence,
//! migration checksum integrity, state transition rules, and concurrent access.

use std::path::PathBuf;

use agent_storage::{
    ActorId, AgentLifecycleState, AgentStorage, NewOutboxEvent, REQUIRED_TABLES, StorageError,
    StoragePaths, TaskLifecycleStatus, insert_outbox_event_tx, now_unix_ms, query_outbox_rows,
};
use rusqlite::params;
use serde_json::json;
use uuid::Uuid;

fn temp_workspace(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p1-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn creates_all_twenty_one_required_tables_and_hot_indexes_in_wal_mode() {
    let ws = temp_workspace("schema");
    let user_home = ws.join("home");
    let paths = StoragePaths::resolve(&ws, Some(&user_home));
    assert!(paths.workspace_db.ends_with(".orca\\agent-os.db") || paths.workspace_db.ends_with(".orca/agent-os.db"));
    assert!(paths.user_global_db.is_some());

    let storage = AgentStorage::open_workspace(&ws).expect("open workspace db");
    assert_eq!(storage.journal_mode().unwrap(), "wal");

    let tables = storage.list_tables().unwrap();
    for expected in REQUIRED_TABLES {
        assert!(
            tables.iter().any(|t| t == expected),
            "missing required table `{expected}`; found: {tables:?}"
        );
    }

    let indexes = storage.list_indexes().unwrap();
    for required_idx in [
        "idx_messages_dequeue",
        "idx_messages_receiver_inbox",
        "idx_messages_visibility_reap",
        "idx_tasks_status_priority",
        "idx_tasks_assigned_agent",
        "idx_agents_project_state",
        "idx_approvals_pending",
        "idx_event_logs_outbox",
    ] {
        assert!(
            indexes.iter().any(|idx| idx == required_idx),
            "missing hot-path index `{required_idx}`"
        );
    }

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn migrations_are_idempotent_across_reopen_and_detect_checksum_tampering() {
    let ws = temp_workspace("migrations");
    {
        let first = AgentStorage::open_workspace(&ws).unwrap();
        let applied = first.applied_migrations().unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].version, 1);
    }
    {
        let second = AgentStorage::open_workspace(&ws).unwrap();
        assert_eq!(second.applied_migrations().unwrap().len(), 1);

        // Simulate accidental or malicious schema drift by corrupting the stored checksum.
        second
            .with_write_tx(|tx| {
                tx.execute(
                    "UPDATE schema_migrations SET checksum = 'deadbeef00000000' WHERE version = 1",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
    }

    let reopened = AgentStorage::open_workspace(&ws);
    assert!(matches!(
        reopened,
        Err(StorageError::MigrationChecksumMismatch { version: 1, .. })
    ));

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn enforces_foreign_keys_and_check_constraints() {
    let storage = AgentStorage::open_in_memory().unwrap();
    let ws = temp_workspace("constraints");
    let (_user_id, project_id) = storage.ensure_workspace_project(&ws, Some("demo")).unwrap();
    let now = now_unix_ms();

    // Invalid agent lifecycle state is rejected by SQLite CHECK constraint.
    let bad_agent = storage.with_write_tx(|tx| {
        tx.execute(
            "INSERT INTO agents (id, project_id, name, role, lifecycle_state, created_at_ms, updated_at_ms)
             VALUES ('a1', ?1, 'Bad', 'coder', 'NOT_A_REAL_STATE', ?2, ?2)",
            params![project_id.as_str(), now],
        )?;
        Ok(())
    });
    assert!(bad_agent.is_err());

    // Self-dependency in task_dependencies is rejected by CHECK (task_id <> depends_on_task_id).
    storage
        .with_write_tx(|tx| {
            tx.execute(
                "INSERT INTO tasks (id, project_id, title, status, created_at_ms, updated_at_ms)
                 VALUES ('t1', ?1, 'Build auth', 'inbox', ?2, ?2)",
                params![project_id.as_str(), now],
            )?;
            Ok(())
        })
        .unwrap();

    let self_dep = storage.with_write_tx(|tx| {
        tx.execute(
            "INSERT INTO task_dependencies (task_id, depends_on_task_id, created_at_ms)
             VALUES ('t1', 't1', ?1)",
            params![now],
        )?;
        Ok(())
    });
    assert!(self_dep.is_err());

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn actor_wire_format_and_lifecycle_transitions_are_strictly_validated() {
    let agent = ActorId::Agent("backend-worker".into());
    assert_eq!(ActorId::parse_wire(&agent.to_wire()).unwrap(), agent);
    assert_eq!(ActorId::parse_wire("orchestrator").unwrap(), ActorId::Orchestrator);
    assert!(ActorId::parse_wire("unknown:xyz").is_err());

    assert!(AgentLifecycleState::Registered.ensure_transition(AgentLifecycleState::Initializing).is_ok());
    assert!(AgentLifecycleState::Initializing.ensure_transition(AgentLifecycleState::Idle).is_ok());
    assert!(AgentLifecycleState::Idle.ensure_transition(AgentLifecycleState::Assigned).is_ok());
    assert!(AgentLifecycleState::Assigned.ensure_transition(AgentLifecycleState::Running).is_ok());
    assert!(AgentLifecycleState::Registered.ensure_transition(AgentLifecycleState::Running).is_err());

    assert!(TaskLifecycleStatus::Inbox.ensure_transition(TaskLifecycleStatus::Planning).is_ok());
    assert!(TaskLifecycleStatus::Running.ensure_transition(TaskLifecycleStatus::WaitingForApproval).is_ok());
    assert!(TaskLifecycleStatus::Completed.ensure_transition(TaskLifecycleStatus::Running).is_err());
}

#[tokio::test]
async fn concurrent_wal_writers_and_readers_operate_without_contention_errors() {
    let ws = temp_workspace("concurrent");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_uid, project_id) = storage.ensure_workspace_project(&ws, Some("concurrency")).unwrap();

    let mut handles = Vec::new();
    for i in 0..12usize {
        let st = storage.clone();
        let pid = project_id.to_string();
        handles.push(tokio::spawn(async move {
            let task_id = format!("task-{i}");
            st.write_tx(move |tx| {
                let now = now_unix_ms();
                tx.execute(
                    "INSERT INTO tasks (id, project_id, title, priority, status, created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?5)",
                    params![task_id, pid, format!("Worker task {i}"), (i % 4) as i64, now],
                )?;
                let ev = NewOutboxEvent::new("task.created", "task", &task_id, json!({ "idx": i }))
                    .with_project(&pid);
                insert_outbox_event_tx(tx, &ev)?;
                Ok(())
            })
            .await
            .unwrap();

            let count: i64 = st
                .read(|conn| {
                    conn.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0))
                        .map_err(Into::into)
                })
                .await
                .unwrap();
            assert!(count >= 1);
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    let outbox = storage
        .read(|conn| query_outbox_rows(conn, true, None, 100))
        .await
        .unwrap();
    assert_eq!(outbox.len(), 12);

    let _ = std::fs::remove_dir_all(&ws);
}
