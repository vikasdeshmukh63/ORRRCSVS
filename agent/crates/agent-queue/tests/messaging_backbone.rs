//! Phase 2 End-to-End Integration Tests: Persistent Message Queue (`agent-queue`) +
//! Transactional Outbox (`agent-bus`) + SQLite WAL (`agent-storage`).

use std::path::PathBuf;
use std::time::Duration;

use agent_bus::{EventBus, EventFilter, EventKind};
use agent_queue::{
    BrokerConfig, Envelope, MessageBroker, MessageFilter, MessagePriority, MessageStatus,
    MessageType, PublishOutcome, QueueError, QueueName, RetryPolicy, RoutingPolicy, SqliteBroker,
};
use agent_storage::{ActorId, AgentStorage, TaskId, now_unix_ms};
use serde_json::json;
use uuid::Uuid;

fn temp_workspace(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orca-p2-queue-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn validates_all_seventeen_message_types_and_rejects_invalid_payloads() {
    let storage = AgentStorage::open_in_memory().unwrap();
    let broker = SqliteBroker::with_defaults(storage, None);

    let valid_payloads = [
        (MessageType::UserMessage, json!({ "text": "Build auth module" })),
        (MessageType::AgentMessage, json!({ "content": "API schema ready" })),
        (
            MessageType::TaskRequest,
            json!({ "title": "Auth API", "instruction": "Create JWT endpoints" }),
        ),
        (
            MessageType::TaskAssigned,
            json!({ "title": "Auth UI", "instruction": "Build login form" }),
        ),
        (MessageType::TaskStarted, json!({ "worker": "agent-1" })),
        (MessageType::TaskCompleted, json!({ "summary": "All tests pass" })),
        (MessageType::TaskFailed, json!({ "error": "compile failed" })),
        (MessageType::TaskCancelled, json!({ "reason": "operator stopped" })),
        (
            MessageType::ToolRequest,
            json!({ "tool_name": "read_file", "arguments": { "target_file": "Cargo.toml" } }),
        ),
        (
            MessageType::ToolResponse,
            json!({ "tool_name": "read_file", "is_error": false, "output": "[workspace]" }),
        ),
        (
            MessageType::ApprovalRequest,
            json!({
                "approval_id": "ap-1",
                "requested_action": "git push",
                "target_resource": "origin/main",
                "reason": "Deploy release"
            }),
        ),
        (
            MessageType::ApprovalResponse,
            json!({ "approval_id": "ap-1", "decision": "approve_once" }),
        ),
        (
            MessageType::AgentHandoff,
            json!({ "reason": "Needs frontend specialist", "context_summary": "REST spec done" }),
        ),
        (MessageType::AgentStatus, json!({ "state": "RUNNING" })),
        (MessageType::WorkflowTrigger, json!({ "workflow_id": "wf-daily" })),
        (MessageType::SystemEvent, json!({ "event": "workspace.opened" })),
        (MessageType::Heartbeat, json!({ "worker_id": "worker-pid-42" })),
    ];

    assert_eq!(valid_payloads.len(), MessageType::ALL.len());

    for (mt, payload) in valid_payloads {
        let env = Envelope::new(
            QueueName::Incoming,
            ActorId::User("op".into()),
            ActorId::Orchestrator,
            mt,
            payload,
        );
        let res = broker.publish(env).await.unwrap();
        assert!(!res.is_duplicate());
    }

    // Missing `text` on USER_MESSAGE must fail schema validation before SQLite write.
    let bad = Envelope::new(
        QueueName::Incoming,
        ActorId::User("op".into()),
        ActorId::Orchestrator,
        MessageType::UserMessage,
        json!({ "wrong_field": 123 }),
    );
    assert!(matches!(
        broker.publish(bad).await,
        Err(QueueError::Validation { .. })
    ));
}

#[tokio::test]
async fn full_six_stage_delivery_lifecycle_and_outbox_events_work_end_to_end() {
    let storage = AgentStorage::open_in_memory().unwrap();
    let bus = EventBus::new(storage.clone());
    let mut msg_events = bus.subscribe(EventFilter::prefix("message."));
    let broker = SqliteBroker::with_defaults(storage, Some(bus.clone()));

    let inbox = QueueName::AgentInbox("coder-1".into());
    let env = Envelope::new(
        inbox.clone(),
        ActorId::Orchestrator,
        ActorId::Agent("coder-1".into()),
        MessageType::TaskAssigned,
        json!({ "title": "Implement login", "instruction": "Write src/auth.rs" }),
    );
    assert_eq!(env.status, MessageStatus::Created);

    // 1. CREATED -> QUEUED
    let mid = broker.publish(env).await.unwrap().message_id().clone();
    assert_eq!(
        broker.get_message(&mid).await.unwrap().unwrap().status,
        MessageStatus::Queued
    );

    // 2. QUEUED -> DELIVERED
    let leased = broker
        .poll(&inbox, "worker-coder-1", Duration::from_secs(30))
        .await
        .unwrap()
        .expect("claimed message");
    assert_eq!(leased.envelope.status, MessageStatus::Delivered);

    // 3. DELIVERED -> PROCESSING
    broker
        .begin_processing(&mid, &leased.lease_token)
        .await
        .unwrap();
    assert_eq!(
        broker.get_message(&mid).await.unwrap().unwrap().status,
        MessageStatus::Processing
    );

    // Wrong lease token is rejected.
    assert!(matches!(
        broker.acknowledge(&mid, "forged-token").await,
        Err(QueueError::LeaseMismatch { .. })
    ));

    // 4. PROCESSING -> ACKNOWLEDGED
    broker
        .acknowledge(&mid, &leased.lease_token)
        .await
        .unwrap();
    assert_eq!(
        broker.get_message(&mid).await.unwrap().unwrap().status,
        MessageStatus::Acknowledged
    );

    // 5. ACKNOWLEDGED -> COMPLETED
    broker.complete(&mid, &leased.lease_token).await.unwrap();
    assert_eq!(
        broker.get_message(&mid).await.unwrap().unwrap().status,
        MessageStatus::Completed
    );

    // Drain transactional outbox and verify exact lifecycle event order.
    bus.recover_backlog().await.unwrap();
    assert_eq!(msg_events.recv().await.unwrap().kind, EventKind::MessageReceived);
    assert_eq!(msg_events.recv().await.unwrap().kind, EventKind::MessageDelivered);
    assert_eq!(msg_events.recv().await.unwrap().kind, EventKind::MessageCompleted);
}

#[tokio::test]
async fn survives_application_restart_with_priority_ordering_and_idempotency_dedup() {
    let ws = temp_workspace("restart-priority");

    let low_id;
    let urgent_id;
    let normal_id;

    // Session 1: enqueue Low, Normal (with idempotency key), duplicate Normal, and Urgent; then close DB.
    {
        let storage = AgentStorage::open_workspace(&ws).unwrap();
        let (_uid, pid) = storage.ensure_workspace_project(&ws, Some("proj")).unwrap();
        let broker = SqliteBroker::with_defaults(storage, None);

        let low = Envelope::new(
            QueueName::TaskExecution,
            ActorId::Orchestrator,
            ActorId::Orchestrator,
            MessageType::TaskRequest,
            json!({ "title": "Docs cleanup", "instruction": "Update comments" }),
        )
        .with_project(pid.clone())
        .with_priority(MessagePriority::Low);
        low_id = broker.publish(low).await.unwrap().message_id().clone();

        let normal = Envelope::new(
            QueueName::TaskExecution,
            ActorId::Orchestrator,
            ActorId::Orchestrator,
            MessageType::TaskRequest,
            json!({ "title": "API build", "instruction": "Create handlers" }),
        )
        .with_project(pid.clone())
        .with_priority(MessagePriority::Normal)
        .with_idempotency_key("idem-api-build-v1");
        let out1 = broker.publish(normal).await.unwrap();
        normal_id = out1.message_id().clone();

        // Duplicate submission with same idempotency_key must be detected without inserting a second row.
        let dup = Envelope::new(
            QueueName::TaskExecution,
            ActorId::Orchestrator,
            ActorId::Orchestrator,
            MessageType::TaskRequest,
            json!({ "title": "API build duplicate", "instruction": "Create handlers" }),
        )
        .with_project(pid.clone())
        .with_idempotency_key("idem-api-build-v1");
        let out2 = broker.publish(dup).await.unwrap();
        assert_eq!(
            out2,
            PublishOutcome::Duplicate {
                existing_message_id: normal_id.clone(),
                idempotency_key: "idem-api-build-v1".into(),
            }
        );

        let urgent = Envelope::new(
            QueueName::TaskExecution,
            ActorId::Orchestrator,
            ActorId::Orchestrator,
            MessageType::TaskRequest,
            json!({ "title": "Security hotfix", "instruction": "Patch auth token check" }),
        )
        .with_project(pid)
        .with_priority(MessagePriority::Urgent);
        urgent_id = broker.publish(urgent).await.unwrap().message_id().clone();
    }

    // Session 2: reopen `.orca/agent-os.db` and assert Urgent -> Normal -> Low dequeue order.
    {
        let storage = AgentStorage::open_workspace(&ws).unwrap();
        let broker = SqliteBroker::with_defaults(storage, None);

        let c1 = broker
            .poll(&QueueName::TaskExecution, "disp", Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        let c2 = broker
            .poll(&QueueName::TaskExecution, "disp", Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        let c3 = broker
            .poll(&QueueName::TaskExecution, "disp", Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        let c4 = broker
            .poll(&QueueName::TaskExecution, "disp", Duration::from_secs(30))
            .await
            .unwrap();

        assert_eq!(c1.envelope.message_id, urgent_id);
        assert_eq!(c2.envelope.message_id, normal_id);
        assert_eq!(c3.envelope.message_id, low_id);
        assert!(c4.is_none());
    }

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn visibility_reaper_exponential_backoff_dead_letter_and_manual_replay_work() {
    let storage = AgentStorage::open_in_memory().unwrap();
    let bus = EventBus::new(storage.clone());
    let mut dlq_sub = bus.subscribe(EventFilter::kinds(vec![EventKind::MessageDeadLettered]));

    let cfg = BrokerConfig {
        retry_policy: RetryPolicy {
            base_delay_ms: 100,
            max_delay_ms: 1_000,
        },
        ..BrokerConfig::default()
    };
    let broker = SqliteBroker::new(storage, Some(bus.clone()), cfg);

    let inbox = QueueName::AgentInbox("backend".into());
    let env = Envelope::new(
        inbox.clone(),
        ActorId::Orchestrator,
        ActorId::Agent("backend".into()),
        MessageType::TaskAssigned,
        json!({ "title": "DB migration", "instruction": "Run migration" }),
    )
    .with_max_retries(2);
    let mid = broker.publish(env).await.unwrap().message_id().clone();

    // Attempt 1: worker claims with short 60ms visibility lease and crashes (never acks).
    let lease1 = broker
        .poll(&inbox, "worker-1", Duration::from_millis(60))
        .await
        .unwrap()
        .unwrap();
    let exp1 = lease1.visibility_expires_ms;
    drop(lease1);

    // Maintenance reaper reclaims expired lease -> RETRY_PENDING (retry_count = 1, delay = 100ms).
    let rep1 = broker.maintenance_tick(exp1 + 1).await.unwrap();
    assert_eq!(rep1.reclaimed_to_retry_count, 1);
    assert_eq!(
        broker.get_message(&mid).await.unwrap().unwrap().status,
        MessageStatus::RetryPending
    );

    // Advance virtual maintenance time past 100ms backoff -> promoted back to QUEUED.
    let rep2 = broker.maintenance_tick(exp1 + 200).await.unwrap();
    assert_eq!(rep2.promoted_retry_count, 1);

    // Attempt 2: worker explicitly nacks as retryable -> RETRY_PENDING (retry_count = 2, delay = 200ms).
    let lease2 = broker
        .poll(&inbox, "worker-2", Duration::from_secs(10))
        .await
        .unwrap()
        .unwrap();
    let st2 = broker
        .nack(&mid, &lease2.lease_token, "rate limited", true)
        .await
        .unwrap();
    assert_eq!(st2, MessageStatus::RetryPending);
    drop(lease2);

    let after_second = broker.get_message(&mid).await.unwrap().unwrap();
    assert_eq!(after_second.retry_count, 2);
    broker
        .maintenance_tick(after_second.available_at_ms + 1)
        .await
        .unwrap();

    // Attempt 3: worker nacks again -> exceeds max_retries (2) -> routed to DEAD_LETTER!
    let lease3 = broker
        .poll(&inbox, "worker-3", Duration::from_secs(10))
        .await
        .unwrap()
        .unwrap();
    let st3 = broker
        .nack(&mid, &lease3.lease_token, "provider down", true)
        .await
        .unwrap();
    assert_eq!(st3, MessageStatus::DeadLetter);
    drop(lease3);

    bus.recover_backlog().await.unwrap();
    let dlq_event = dlq_sub.recv().await.unwrap();
    assert_eq!(dlq_event.aggregate_id, mid.as_str());

    let snap = broker.monitor_snapshot().await.unwrap();
    assert_eq!(snap.total_dead_letters, 1);

    let dlq_items = broker
        .list_messages(MessageFilter::for_queue(QueueName::DeadLetter))
        .await
        .unwrap();
    assert_eq!(dlq_items.len(), 1);
    assert_eq!(dlq_items[0].original_queue, inbox);

    // Operator replays from DLQ -> returns to `agent_inbox:backend` with retry_count reset to 0!
    let replayed = broker.replay_dead_letter(&mid).await.unwrap();
    assert_eq!(replayed.queue_name, inbox);
    assert_eq!(replayed.status, MessageStatus::Queued);
    assert_eq!(replayed.retry_count, 0);

    let lease4 = broker
        .poll(&inbox, "worker-4", Duration::from_secs(10))
        .await
        .unwrap()
        .unwrap();
    broker
        .ack_and_complete(&mid, &lease4.lease_token)
        .await
        .unwrap();
    assert_eq!(
        broker.get_message(&mid).await.unwrap().unwrap().status,
        MessageStatus::Completed
    );
}

#[tokio::test]
async fn scheduled_delay_ttl_expiration_and_task_cancellation_work() {
    let ws = temp_workspace("sched-ttl-cancel");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_uid, project_id) = storage.ensure_workspace_project(&ws, Some("sched")).unwrap();
    let broker = SqliteBroker::with_defaults(storage.clone(), None);

    let target_inbox = QueueName::AgentInbox("research".into());

    // 1. Delayed message goes into `scheduled_messages` until `available_at_ms`.
    let delayed = Envelope::new(
        target_inbox.clone(),
        ActorId::Scheduler,
        ActorId::Agent("research".into()),
        MessageType::TaskAssigned,
        json!({ "title": "Morning digest", "instruction": "Summarize updates" }),
    )
    .with_project(project_id.clone())
    .with_delay_ms(5_000);
    let ready_at = delayed.available_at_ms;
    let delayed_id = broker.publish(delayed).await.unwrap().message_id().clone();
    assert_eq!(
        broker.get_message(&delayed_id).await.unwrap().unwrap().queue_name,
        QueueName::Scheduled
    );
    assert!(
        broker
            .poll(&target_inbox, "r1", Duration::from_secs(5))
            .await
            .unwrap()
            .is_none()
    );

    let rep = broker.maintenance_tick(ready_at + 1).await.unwrap();
    assert_eq!(rep.promoted_scheduled_count, 1);
    let claimed = broker
        .poll(&target_inbox, "r1", Duration::from_secs(5))
        .await
        .unwrap()
        .expect("promoted scheduled message");
    assert_eq!(claimed.envelope.message_id, delayed_id);

    // 2. TTL-expired message is marked EXPIRED and never delivered.
    let short_ttl = Envelope::new(
        target_inbox.clone(),
        ActorId::Orchestrator,
        ActorId::Agent("research".into()),
        MessageType::AgentMessage,
        json!({ "content": "ephemeral ping" }),
    )
    .with_project(project_id.clone())
    .with_ttl_ms(10);
    let exp_at = short_ttl.expires_at_ms.unwrap();
    let ttl_id = broker.publish(short_ttl).await.unwrap().message_id().clone();

    let rep_exp = broker.maintenance_tick(exp_at + 5).await.unwrap();
    assert_eq!(rep_exp.expired_count, 1);
    assert_eq!(
        broker.get_message(&ttl_id).await.unwrap().unwrap().status,
        MessageStatus::Expired
    );

    // 3. Task cancellation cancels all active/queued messages linked to that task FK.
    let tid = TaskId::new();
    let tid_str = tid.to_string();
    let pid_str = project_id.to_string();
    storage
        .write_tx(move |tx| {
            let now = now_unix_ms();
            tx.execute(
                "INSERT INTO tasks (id, project_id, title, status, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 'Run cargo test', 'running', ?3, ?3)",
                rusqlite::params![tid_str, pid_str, now],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let to_cancel = Envelope::new(
        QueueName::ToolExecution,
        ActorId::Agent("backend".into()),
        ActorId::Tool("run_terminal_cmd".into()),
        MessageType::ToolRequest,
        json!({ "tool_name": "run_terminal_cmd", "arguments": { "command": "cargo test" } }),
    )
    .with_project(project_id)
    .with_task(tid.clone());
    let cancel_mid = broker.publish(to_cancel).await.unwrap().message_id().clone();

    let cancelled = broker
        .cancel_task_messages(&tid, "operator cancelled task")
        .await
        .unwrap();
    assert_eq!(cancelled, 1);
    assert_eq!(
        broker.get_message(&cancel_mid).await.unwrap().unwrap().status,
        MessageStatus::Cancelled
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn router_enforces_delegation_depth_cycle_prevention_backpressure_and_concurrency() {
    let storage = AgentStorage::open_in_memory().unwrap();
    let cfg = BrokerConfig {
        max_queue_depth: 2,
        max_in_flight_per_consumer: 1,
        retry_policy: RetryPolicy::default(),
        routing_policy: RoutingPolicy {
            max_delegation_depth: 2,
            max_conversation_hops: 10,
        },
    };
    let broker = SqliteBroker::new(storage, None, cfg);

    // 1. User message -> Orchestrator -> Planner -> Backend -> Frontend (depth 2 OK) -> Planner (cycle!).
    let root = Envelope::new(
        QueueName::Incoming,
        ActorId::User("vikas".into()),
        ActorId::Orchestrator,
        MessageType::UserMessage,
        json!({ "text": "Build full-stack feature" }),
    );
    broker.route_and_publish(root.clone()).await.unwrap();

    let d1 = root.derive_followup(
        QueueName::AgentOutbox,
        ActorId::Agent("planner".into()),
        ActorId::Agent("backend".into()),
        MessageType::TaskRequest,
        json!({ "title": "API", "instruction": "Build REST API" }),
    );
    let out_d1 = broker.route_and_publish(d1.clone()).await.unwrap();
    assert_eq!(
        out_d1,
        PublishOutcome::Enqueued {
            message_id: d1.message_id.clone(),
            queue: QueueName::AgentInbox("backend".into()),
        }
    );

    // Self-delegation is rejected.
    let self_del = d1.derive_followup(
        QueueName::AgentOutbox,
        ActorId::Agent("backend".into()),
        ActorId::Agent("backend".into()),
        MessageType::TaskRequest,
        json!({ "title": "Self", "instruction": "Loop" }),
    );
    assert!(matches!(
        broker.route_and_publish(self_del).await,
        Err(QueueError::SelfDelegation { .. })
    ));

    // Depth 2: backend -> frontend succeeds.
    let d2 = d1.derive_followup(
        QueueName::AgentOutbox,
        ActorId::Agent("backend".into()),
        ActorId::Agent("frontend".into()),
        MessageType::AgentHandoff,
        json!({ "reason": "Wire UI", "context_summary": "POST /login ready" }),
    );
    broker.route_and_publish(d2.clone()).await.unwrap();

    // Circular delegation back to `planner` (or exceeding depth 2) is rejected!
    let mut cycle = d2.derive_followup(
        QueueName::AgentOutbox,
        ActorId::Agent("frontend".into()),
        ActorId::Agent("planner".into()),
        MessageType::TaskRequest,
        json!({ "title": "Replan", "instruction": "Ping-pong" }),
    );
    cycle.delegation_depth = 2; // test cycle check directly within depth limit
    assert!(matches!(
        broker.route_and_publish(cycle).await,
        Err(QueueError::CircularDelegation { .. })
    ));

    // Exceeding max_delegation_depth (3 > 2) is rejected!
    let too_deep = d2.derive_followup(
        QueueName::AgentOutbox,
        ActorId::Agent("frontend".into()),
        ActorId::Agent("reviewer".into()),
        MessageType::TaskRequest,
        json!({ "title": "Deep", "instruction": "Too deep" }),
    );
    assert!(matches!(
        broker.route_and_publish(too_deep).await,
        Err(QueueError::MaxDelegationDepthExceeded { depth: 3, max_depth: 2 })
    ));

    // 2. Backpressure & PriorityExpress preemption.
    let q = QueueName::ToolExecution;
    for i in 0..2 {
        let req = Envelope::new(
            q.clone(),
            ActorId::Agent("backend".into()),
            ActorId::Tool("git".into()),
            MessageType::ToolRequest,
            json!({ "tool_name": "git", "arguments": { "idx": i } }),
        );
        broker.publish(req).await.unwrap();
    }
    let overflow = Envelope::new(
        q.clone(),
        ActorId::Agent("backend".into()),
        ActorId::Tool("git".into()),
        MessageType::ToolRequest,
        json!({ "tool_name": "git", "arguments": { "idx": 3 } }),
    );
    assert!(matches!(
        broker.publish(overflow).await,
        Err(QueueError::Backpressure { limit: 2, .. })
    ));

    // PriorityExpress cancel still succeeds under backpressure!
    let urgent_cancel = Envelope::new(
        QueueName::Incoming,
        ActorId::User("vikas".into()),
        ActorId::Orchestrator,
        MessageType::TaskCancelled,
        json!({ "reason": "Emergency Stop" }),
    )
    .with_priority(MessagePriority::Urgent);
    let cancel_out = broker.route_and_publish(urgent_cancel).await.unwrap();
    assert!(matches!(
        cancel_out,
        PublishOutcome::Enqueued {
            queue: QueueName::PriorityExpress,
            ..
        }
    ));

    // 3. Consumer concurrency limit (`max_in_flight_per_consumer = 1`).
    let held = broker
        .poll(&q, "tool-worker-1", Duration::from_secs(30))
        .await
        .unwrap()
        .expect("first in-flight permit");
    assert!(matches!(
        broker.poll(&q, "tool-worker-1", Duration::from_secs(30)).await,
        Err(QueueError::ConsumerConcurrencyLimit { limit: 1, .. })
    ));
    // Dropping `held` releases the RAII permit immediately.
    drop(held);
    let second = broker
        .poll(&q, "tool-worker-1", Duration::from_secs(30))
        .await
        .unwrap();
    assert!(second.is_some());
}
