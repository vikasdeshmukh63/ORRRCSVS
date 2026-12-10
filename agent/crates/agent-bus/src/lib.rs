//! ORRRCSVS Agent OS internal event-driven bus (`agent-bus`, Section 12).
//!
//! Separates fast internal pub/sub notifications from durable command queues while guaranteeing
//! zero lost events between SQLite state commits and subscriber fan-out via the **Transactional Outbox**
//! (`event_logs.outbox_published = 0` -> `OutboxRelay` -> `broadcast` -> `outbox_published = 1`).

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use agent_storage::{
    AgentStorage, NewOutboxEvent, OutboxRecord, StorageBackend, StorageError, StorageResult,
    insert_outbox_event_tx, now_unix_ms,
};
use rusqlite::Transaction;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast, watch};

pub const DEFAULT_CHANNEL_CAPACITY: usize = 2048;
pub const DEFAULT_OUTBOX_BATCH: usize = 256;

/// Canonical system event taxonomy (Section 12).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EventKind {
    AgentCreated,
    AgentStarted,
    AgentStopped,
    AgentFailed,
    TaskCreated,
    TaskAssigned,
    TaskCompleted,
    TaskFailed,
    MessageReceived,
    MessageDelivered,
    MessageCompleted,
    MessageDeadLettered,
    ToolStarted,
    ToolCompleted,
    ToolFailed,
    ApprovalRequested,
    ApprovalResolved,
    WorkflowStarted,
    WorkflowCompleted,
    WorkflowFailed,
    DesktopActionStarted,
    DesktopActionCompleted,
    Custom(String),
}

impl EventKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::AgentCreated => "agent.created",
            Self::AgentStarted => "agent.started",
            Self::AgentStopped => "agent.stopped",
            Self::AgentFailed => "agent.failed",
            Self::TaskCreated => "task.created",
            Self::TaskAssigned => "task.assigned",
            Self::TaskCompleted => "task.completed",
            Self::TaskFailed => "task.failed",
            Self::MessageReceived => "message.received",
            Self::MessageDelivered => "message.delivered",
            Self::MessageCompleted => "message.completed",
            Self::MessageDeadLettered => "message.dead_lettered",
            Self::ToolStarted => "tool.started",
            Self::ToolCompleted => "tool.completed",
            Self::ToolFailed => "tool.failed",
            Self::ApprovalRequested => "approval.requested",
            Self::ApprovalResolved => "approval.resolved",
            Self::WorkflowStarted => "workflow.started",
            Self::WorkflowCompleted => "workflow.completed",
            Self::WorkflowFailed => "workflow.failed",
            Self::DesktopActionStarted => "desktop.action.started",
            Self::DesktopActionCompleted => "desktop.action.completed",
            Self::Custom(s) => s.as_str(),
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "agent.created" => Self::AgentCreated,
            "agent.started" => Self::AgentStarted,
            "agent.stopped" => Self::AgentStopped,
            "agent.failed" => Self::AgentFailed,
            "task.created" => Self::TaskCreated,
            "task.assigned" => Self::TaskAssigned,
            "task.completed" => Self::TaskCompleted,
            "task.failed" => Self::TaskFailed,
            "message.received" => Self::MessageReceived,
            "message.delivered" => Self::MessageDelivered,
            "message.completed" => Self::MessageCompleted,
            "message.dead_lettered" => Self::MessageDeadLettered,
            "tool.started" => Self::ToolStarted,
            "tool.completed" => Self::ToolCompleted,
            "tool.failed" => Self::ToolFailed,
            "approval.requested" => Self::ApprovalRequested,
            "approval.resolved" => Self::ApprovalResolved,
            "workflow.started" => Self::WorkflowStarted,
            "workflow.completed" => Self::WorkflowCompleted,
            "workflow.failed" => Self::WorkflowFailed,
            "desktop.action.started" => Self::DesktopActionStarted,
            "desktop.action.completed" => Self::DesktopActionCompleted,
            other => Self::Custom(other.to_owned()),
        }
    }
}

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Immutable domain event delivered to internal subscribers in monotonic `seq` order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DomainEvent {
    pub seq: i64,
    pub event_id: String,
    pub project_id: Option<String>,
    pub kind: EventKind,
    pub aggregate_kind: String,
    pub aggregate_id: String,
    pub correlation_id: Option<String>,
    pub causation_id: Option<String>,
    pub payload: serde_json::Value,
    pub created_at_ms: i64,
}

impl From<OutboxRecord> for DomainEvent {
    fn from(record: OutboxRecord) -> Self {
        Self {
            seq: record.seq,
            event_id: record.event_id,
            project_id: record.project_id,
            kind: EventKind::parse(&record.event_type),
            aggregate_kind: record.aggregate_kind,
            aggregate_id: record.aggregate_id,
            correlation_id: record.correlation_id,
            causation_id: record.causation_id,
            payload: record.payload,
            created_at_ms: record.created_at_ms,
        }
    }
}

/// Declarative filter for reactive subscribers (Orchestrator, Workflow Engine, UI, Scheduler).
#[derive(Clone, Debug, Default)]
pub struct EventFilter {
    pub topic_prefix: Option<String>,
    pub exact_kinds: Vec<EventKind>,
    pub project_id: Option<String>,
    pub correlation_id: Option<String>,
}

impl EventFilter {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn prefix(prefix: impl Into<String>) -> Self {
        Self {
            topic_prefix: Some(prefix.into()),
            ..Self::default()
        }
    }

    pub fn kinds(kinds: impl Into<Vec<EventKind>>) -> Self {
        Self {
            exact_kinds: kinds.into(),
            ..Self::default()
        }
    }

    pub fn with_project(mut self, project_id: impl Into<String>) -> Self {
        self.project_id = Some(project_id.into());
        self
    }

    pub fn with_correlation(mut self, correlation_id: impl Into<String>) -> Self {
        self.correlation_id = Some(correlation_id.into());
        self
    }

    pub fn matches(&self, event: &DomainEvent) -> bool {
        if let Some(prefix) = &self.topic_prefix {
            if !event.kind.as_str().starts_with(prefix.as_str()) {
                return false;
            }
        }
        if !self.exact_kinds.is_empty() && !self.exact_kinds.contains(&event.kind) {
            return false;
        }
        if let Some(proj) = &self.project_id {
            if event.project_id.as_deref() != Some(proj.as_str()) {
                return false;
            }
        }
        if let Some(corr) = &self.correlation_id {
            if event.correlation_id.as_deref() != Some(corr.as_str()) {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SubscriberError {
    #[error("event bus closed")]
    Closed,
    #[error("subscriber lagged behind by {0} events; inspect event_logs to catch up")]
    Lagged(u64),
}

/// Filtered async subscriber handle.
pub struct EventSubscription {
    rx: broadcast::Receiver<DomainEvent>,
    filter: EventFilter,
}

impl EventSubscription {
    pub async fn recv(&mut self) -> Result<DomainEvent, SubscriberError> {
        loop {
            match self.rx.recv().await {
                Ok(ev) => {
                    if self.filter.matches(&ev) {
                        return Ok(ev);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    return Err(SubscriberError::Lagged(skipped));
                }
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(SubscriberError::Closed);
                }
            }
        }
    }

    pub fn try_recv(&mut self) -> Option<DomainEvent> {
        while let Ok(ev) = self.rx.try_recv() {
            if self.filter.matches(&ev) {
                return Some(ev);
            }
        }
        None
    }
}

struct InnerBus {
    storage: AgentStorage,
    tx: broadcast::Sender<DomainEvent>,
    notify: Notify,
    drain_gate: AsyncMutex<()>,
}

/// Transactional-outbox-backed internal Event Bus.
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<InnerBus>,
}

impl EventBus {
    pub fn new(storage: AgentStorage) -> Self {
        Self::with_capacity(storage, DEFAULT_CHANNEL_CAPACITY)
    }

    pub fn with_capacity(storage: AgentStorage, capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(16));
        Self {
            inner: Arc::new(InnerBus {
                storage,
                tx,
                notify: Notify::new(),
                drain_gate: AsyncMutex::new(()),
            }),
        }
    }

    pub fn storage(&self) -> &AgentStorage {
        &self.inner.storage
    }

    /// Appends an outbox event inside an existing SQLite write transaction.
    /// Call `notify_outbox()` right after `tx` commits so the background relay flushes immediately.
    pub fn record_in_tx(&self, tx: &Transaction<'_>, event: &NewOutboxEvent) -> StorageResult<i64> {
        insert_outbox_event_tx(tx, event)
    }

    /// Wakes the outbox relay immediately after committing a transaction that called `record_in_tx`.
    /// Uses `notify_one` so a wakeup arriving while the relay is mid-drain stores a permit and is never lost.
    pub fn notify_outbox(&self) {
        self.inner.notify.notify_one();
    }

    /// Commits a standalone domain event to `event_logs` and drains pending outbox rows immediately.
    pub async fn publish(&self, event: NewOutboxEvent) -> StorageResult<i64> {
        let seq = self
            .inner
            .storage
            .write_tx(move |tx| insert_outbox_event_tx(tx, &event))
            .await?;
        self.drain_once(DEFAULT_OUTBOX_BATCH).await?;
        Ok(seq)
    }

    /// Subscribes to domain events matching `filter`.
    pub fn subscribe(&self, filter: EventFilter) -> EventSubscription {
        EventSubscription {
            rx: self.inner.tx.subscribe(),
            filter,
        }
    }

    /// Drains up to `batch_size` unpublished outbox rows in strict `seq` order, broadcasts them
    /// to subscribers, and marks them `outbox_published = 1` in SQLite.
    ///
    /// Serialized by `drain_gate` so concurrent callers never emit duplicate broadcasts for the same `seq`.
    pub async fn drain_once(&self, batch_size: usize) -> StorageResult<usize> {
        let _guard = self.inner.drain_gate.lock().await;
        let pending = self
            .inner
            .storage
            .fetch_pending_outbox(batch_size.max(1))
            .await?;
        if pending.is_empty() {
            return Ok(0);
        }

        let mut seqs = Vec::with_capacity(pending.len());
        for row in pending {
            seqs.push(row.seq);
            let event = DomainEvent::from(row);
            let _ = self.inner.tx.send(event);
        }

        let now = now_unix_ms();
        self.inner
            .storage
            .mark_outbox_published(&seqs, now)
            .await
            .map_err(|e: StorageError| e)
    }

    /// Drains all backlog outbox events left unpublished by a prior crash/shutdown.
    pub async fn recover_backlog(&self) -> StorageResult<usize> {
        let mut total = 0usize;
        loop {
            let batch = self.drain_once(DEFAULT_OUTBOX_BATCH).await?;
            total += batch;
            if batch < DEFAULT_OUTBOX_BATCH {
                break;
            }
        }
        Ok(total)
    }

    /// Spawns the continuous background outbox relay task.
    pub fn spawn_relay(
        &self,
        poll_interval: Duration,
        mut cancel: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let bus = self.clone();
        tokio::spawn(async move {
            loop {
                if *cancel.borrow() {
                    break;
                }
                let _ = bus.recover_backlog().await;
                tokio::select! {
                    _ = bus.inner.notify.notified() => {}
                    _ = tokio::time::sleep(poll_interval) => {}
                    _ = cancel.changed() => {
                        if *cancel.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    }
}
