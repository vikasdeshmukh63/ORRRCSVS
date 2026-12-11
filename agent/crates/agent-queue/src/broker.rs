//! Broker-independent `MessageBroker` interface, `SqliteBroker` durable implementation,
//! visibility-timeout reaper, exponential backoff, consumer concurrency limits, and `QueueMonitor`.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_bus::EventBus;
use agent_storage::{
    ActorId, AgentStorage, ConversationId, CorrelationId, MessageId, NewOutboxEvent, ProjectId,
    StorageError, TaskId, WorkflowId, insert_outbox_event_tx, now_unix_ms,
};
use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params, types::Value as SqlValue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use uuid::Uuid;

use crate::error::{QueueError, QueueResult};
use crate::router::{MessageRouter, RoutingPolicy};
use crate::schema::{
    Envelope, MessagePriority, MessageStatus, MessageType, QueueName, validate_envelope,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicy {
    pub base_delay_ms: i64,
    pub max_delay_ms: i64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            base_delay_ms: 500,
            max_delay_ms: 60_000,
        }
    }
}

impl RetryPolicy {
    /// Deterministic bounded exponential backoff: `min(max_delay_ms, base_delay_ms * 2^(attempt - 1))`.
    pub fn backoff_delay_ms(&self, retry_count: u32) -> i64 {
        let shift = retry_count.saturating_sub(1).min(20);
        let factor = 1_i64.checked_shl(shift).unwrap_or(i64::MAX);
        self.base_delay_ms
            .saturating_mul(factor)
            .min(self.max_delay_ms)
            .max(1)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerConfig {
    pub max_queue_depth: usize,
    pub max_in_flight_per_consumer: usize,
    pub retry_policy: RetryPolicy,
    pub routing_policy: RoutingPolicy,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        Self {
            max_queue_depth: 10_000,
            max_in_flight_per_consumer: 16,
            retry_policy: RetryPolicy::default(),
            routing_policy: RoutingPolicy::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PublishOutcome {
    Enqueued {
        message_id: MessageId,
        queue: QueueName,
    },
    Duplicate {
        existing_message_id: MessageId,
        idempotency_key: String,
    },
}

impl PublishOutcome {
    pub fn message_id(&self) -> &MessageId {
        match self {
            Self::Enqueued { message_id, .. } => message_id,
            Self::Duplicate {
                existing_message_id,
                ..
            } => existing_message_id,
        }
    }

    pub fn is_duplicate(&self) -> bool {
        matches!(self, Self::Duplicate { .. })
    }
}

/// Claimed message delivery with an active visibility lease and RAII consumer concurrency permit.
#[derive(Debug)]
pub struct LeasedMessage {
    pub envelope: Envelope,
    pub consumer_id: String,
    pub lease_token: String,
    pub visibility_expires_ms: i64,
    _permit: OwnedSemaphorePermit,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceReport {
    pub expired_count: usize,
    pub promoted_scheduled_count: usize,
    pub promoted_retry_count: usize,
    pub reclaimed_to_retry_count: usize,
    pub moved_to_dead_letter_count: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueStats {
    pub queue_name: String,
    pub queued: usize,
    pub delivered: usize,
    pub processing: usize,
    pub acknowledged: usize,
    pub completed: usize,
    pub retry_pending: usize,
    pub failed: usize,
    pub dead_letter: usize,
    pub expired: usize,
    pub cancelled: usize,
    pub oldest_queued_age_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueMonitorSnapshot {
    pub captured_at_ms: i64,
    pub queues: Vec<QueueStats>,
    pub total_dead_letters: usize,
    pub total_in_flight: usize,
}

#[derive(Clone, Debug, Default)]
pub struct MessageFilter {
    pub queue_name: Option<QueueName>,
    pub status: Option<MessageStatus>,
    pub message_type: Option<MessageType>,
    pub receiver_id: Option<ActorId>,
    pub correlation_id: Option<String>,
    pub task_id: Option<String>,
    pub limit: usize,
}

impl MessageFilter {
    pub fn for_queue(queue: QueueName) -> Self {
        Self {
            queue_name: Some(queue),
            limit: 100,
            ..Self::default()
        }
    }

    pub fn for_correlation(correlation_id: impl Into<String>) -> Self {
        Self {
            correlation_id: Some(correlation_id.into()),
            limit: 250,
            ..Self::default()
        }
    }
}

/// Broker-independent messaging contract (swappable to Redis Streams, NATS JetStream, or RabbitMQ).
#[async_trait]
pub trait MessageBroker: Send + Sync {
    async fn publish(&self, envelope: Envelope) -> QueueResult<PublishOutcome>;
    async fn route_and_publish(&self, envelope: Envelope) -> QueueResult<PublishOutcome>;
    async fn poll(
        &self,
        queue: &QueueName,
        consumer_id: &str,
        visibility: Duration,
    ) -> QueueResult<Option<LeasedMessage>>;
    async fn begin_processing(&self, message_id: &MessageId, lease_token: &str) -> QueueResult<()>;
    async fn acknowledge(&self, message_id: &MessageId, lease_token: &str) -> QueueResult<()>;
    async fn complete(&self, message_id: &MessageId, lease_token: &str) -> QueueResult<()>;
    async fn ack_and_complete(&self, message_id: &MessageId, lease_token: &str) -> QueueResult<()>;
    async fn nack(
        &self,
        message_id: &MessageId,
        lease_token: &str,
        reason: &str,
        retryable: bool,
    ) -> QueueResult<MessageStatus>;
    async fn extend_visibility(
        &self,
        message_id: &MessageId,
        lease_token: &str,
        extra: Duration,
    ) -> QueueResult<i64>;
    async fn cancel_message(&self, message_id: &MessageId, reason: &str) -> QueueResult<bool>;
    async fn cancel_task_messages(&self, task_id: &TaskId, reason: &str) -> QueueResult<usize>;
    async fn maintenance_tick(&self, now_ms: i64) -> QueueResult<MaintenanceReport>;
    async fn replay_dead_letter(&self, message_id: &MessageId) -> QueueResult<Envelope>;
    async fn get_message(&self, message_id: &MessageId) -> QueueResult<Option<Envelope>>;
    async fn list_messages(&self, filter: MessageFilter) -> QueueResult<Vec<Envelope>>;
    async fn monitor_snapshot(&self) -> QueueResult<QueueMonitorSnapshot>;
}

struct InnerSqliteBroker {
    storage: AgentStorage,
    bus: Option<EventBus>,
    config: BrokerConfig,
    router: MessageRouter,
    consumer_semaphores: Mutex<HashMap<String, Arc<Semaphore>>>,
}

/// Production local-first `MessageBroker` backed by SQLite WAL transactions and `EventBus` outbox.
#[derive(Clone)]
pub struct SqliteBroker {
    inner: Arc<InnerSqliteBroker>,
}

impl SqliteBroker {
    pub fn new(storage: AgentStorage, bus: Option<EventBus>, config: BrokerConfig) -> Self {
        let router = MessageRouter::new(config.routing_policy.clone());
        Self {
            inner: Arc::new(InnerSqliteBroker {
                storage,
                bus,
                config,
                router,
                consumer_semaphores: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn with_defaults(storage: AgentStorage, bus: Option<EventBus>) -> Self {
        Self::new(storage, bus, BrokerConfig::default())
    }

    pub fn router(&self) -> &MessageRouter {
        &self.inner.router
    }

    pub fn config(&self) -> &BrokerConfig {
        &self.inner.config
    }

    fn acquire_consumer_permit(&self, consumer_id: &str) -> QueueResult<OwnedSemaphorePermit> {
        let limit = self.inner.config.max_in_flight_per_consumer.max(1);
        let sem = {
            let mut map = self
                .inner
                .consumer_semaphores
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.entry(consumer_id.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(limit)))
                .clone()
        };
        sem.try_acquire_owned()
            .map_err(|_| QueueError::ConsumerConcurrencyLimit {
                consumer: consumer_id.to_owned(),
                limit,
            })
    }

    fn notify_bus(&self) {
        if let Some(bus) = &self.inner.bus {
            bus.notify_outbox();
        }
    }

    /// Spawns a background maintenance loop promoting scheduled/retry messages and reclaiming expired leases.
    pub fn spawn_maintenance_worker(
        &self,
        interval: Duration,
        mut cancel: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let broker = self.clone();
        tokio::spawn(async move {
            loop {
                if *cancel.borrow() {
                    break;
                }
                let _ = broker.maintenance_tick(now_unix_ms()).await;
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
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

#[async_trait]
impl MessageBroker for SqliteBroker {
    async fn publish(&self, mut envelope: Envelope) -> QueueResult<PublishOutcome> {
        validate_envelope(&envelope)?;
        self.inner.router.enforce_communication_rules(&envelope)?;

        if envelope.available_at_ms > envelope.created_at_ms
            && envelope.queue_name != QueueName::Scheduled
        {
            envelope.original_queue = envelope.queue_name.clone();
            envelope.queue_name = QueueName::Scheduled;
        }
        envelope.status = MessageStatus::Queued;

        let max_depth = self.inner.config.max_queue_depth;
        let emit_outbox = self.inner.bus.is_some();

        let outcome = self
            .inner
            .storage
            .write_tx_err(move |tx| publish_in_tx(tx, &envelope, max_depth, emit_outbox))
            .await?;

        if !outcome.is_duplicate() {
            self.notify_bus();
        }
        Ok(outcome)
    }

    async fn route_and_publish(&self, mut envelope: Envelope) -> QueueResult<PublishOutcome> {
        let now = now_unix_ms();
        let resolved = self.inner.router.resolve_destination(&envelope, now)?;
        if resolved == QueueName::Scheduled {
            let post_delay = self
                .inner
                .router
                .resolve_destination(&envelope, envelope.available_at_ms)?;
            envelope.original_queue = post_delay;
            envelope.queue_name = QueueName::Scheduled;
        } else {
            envelope.original_queue = resolved.clone();
            envelope.queue_name = resolved;
        }
        self.publish(envelope).await
    }

    async fn poll(
        &self,
        queue: &QueueName,
        consumer_id: &str,
        visibility: Duration,
    ) -> QueueResult<Option<LeasedMessage>> {
        let permit = self.acquire_consumer_permit(consumer_id)?;
        let queue_wire = queue.as_str();
        let consumer = consumer_id.to_owned();
        let vis_ms = (visibility.as_millis() as i64).max(50);
        let emit_outbox = self.inner.bus.is_some();

        let claimed = self
            .inner
            .storage
            .write_tx_err(move |tx| {
                claim_next_message_tx(tx, &queue_wire, &consumer, vis_ms, emit_outbox)
            })
            .await?;

        match claimed {
            Some((envelope, lease_token, visibility_expires_ms)) => {
                self.notify_bus();
                Ok(Some(LeasedMessage {
                    envelope,
                    consumer_id: consumer_id.to_owned(),
                    lease_token,
                    visibility_expires_ms,
                    _permit: permit,
                }))
            }
            None => Ok(None),
        }
    }

    async fn begin_processing(&self, message_id: &MessageId, lease_token: &str) -> QueueResult<()> {
        let mid = message_id.to_string();
        let token = lease_token.to_owned();
        self.inner
            .storage
            .write_tx_err(move |tx| {
                let current = fetch_lease_state(tx, &mid)?;
                if current.lease_token.as_deref() != Some(token.as_str()) {
                    return Err(QueueError::LeaseMismatch { message_id: mid });
                }
                if current.status != MessageStatus::Delivered
                    && current.status != MessageStatus::Processing
                {
                    return Err(QueueError::InvalidMessageState {
                        message_id: mid,
                        status: current.status.as_str().to_owned(),
                        expected: "DELIVERED",
                    });
                }
                tx.execute(
                    "UPDATE messages SET status = 'PROCESSING' WHERE message_id = ?1",
                    params![mid],
                )
                .map_err(StorageError::from)?;
                Ok(())
            })
            .await
    }

    async fn acknowledge(&self, message_id: &MessageId, lease_token: &str) -> QueueResult<()> {
        let mid = message_id.to_string();
        let token = lease_token.to_owned();
        self.inner
            .storage
            .write_tx_err(move |tx| {
                let current = fetch_lease_state(tx, &mid)?;
                if current.lease_token.as_deref() != Some(token.as_str()) {
                    return Err(QueueError::LeaseMismatch { message_id: mid });
                }
                if !matches!(
                    current.status,
                    MessageStatus::Delivered
                        | MessageStatus::Processing
                        | MessageStatus::Acknowledged
                ) {
                    return Err(QueueError::InvalidMessageState {
                        message_id: mid,
                        status: current.status.as_str().to_owned(),
                        expected: "DELIVERED or PROCESSING",
                    });
                }
                let now = now_unix_ms();
                tx.execute(
                    "UPDATE messages
                     SET status = 'ACKNOWLEDGED', acknowledged_at_ms = COALESCE(acknowledged_at_ms, ?2)
                     WHERE message_id = ?1",
                    params![mid, now],
                )
                .map_err(StorageError::from)?;
                Ok(())
            })
            .await
    }

    async fn complete(&self, message_id: &MessageId, lease_token: &str) -> QueueResult<()> {
        let mid = message_id.to_string();
        let token = lease_token.to_owned();
        let emit_outbox = self.inner.bus.is_some();

        self.inner
            .storage
            .write_tx_err(move |tx| complete_in_tx(tx, &mid, &token, emit_outbox))
            .await?;
        self.notify_bus();
        Ok(())
    }

    async fn ack_and_complete(&self, message_id: &MessageId, lease_token: &str) -> QueueResult<()> {
        self.complete(message_id, lease_token).await
    }

    async fn nack(
        &self,
        message_id: &MessageId,
        lease_token: &str,
        reason: &str,
        retryable: bool,
    ) -> QueueResult<MessageStatus> {
        let mid = message_id.to_string();
        let token = lease_token.to_owned();
        let err_reason = reason.to_owned();
        let retry_policy = self.inner.config.retry_policy.clone();
        let emit_outbox = self.inner.bus.is_some();

        let next_status = self
            .inner
            .storage
            .write_tx_err(move |tx| {
                nack_in_tx(
                    tx,
                    &mid,
                    &token,
                    &err_reason,
                    retryable,
                    &retry_policy,
                    emit_outbox,
                )
            })
            .await?;
        self.notify_bus();
        Ok(next_status)
    }

    async fn extend_visibility(
        &self,
        message_id: &MessageId,
        lease_token: &str,
        extra: Duration,
    ) -> QueueResult<i64> {
        let mid = message_id.to_string();
        let token = lease_token.to_owned();
        let add_ms = (extra.as_millis() as i64).max(50);

        self.inner
            .storage
            .write_tx_err(move |tx| {
                let current = fetch_lease_state(tx, &mid)?;
                if current.lease_token.as_deref() != Some(token.as_str()) {
                    return Err(QueueError::LeaseMismatch { message_id: mid });
                }
                let base = current.visibility_expires_ms.unwrap_or_else(now_unix_ms);
                let new_exp = base.max(now_unix_ms()).saturating_add(add_ms);
                tx.execute(
                    "UPDATE messages SET visibility_expires_ms = ?2 WHERE message_id = ?1",
                    params![mid, new_exp],
                )
                .map_err(StorageError::from)?;
                Ok(new_exp)
            })
            .await
    }

    async fn cancel_message(&self, message_id: &MessageId, reason: &str) -> QueueResult<bool> {
        let mid = message_id.to_string();
        let why = reason.to_owned();
        self.inner
            .storage
            .write_tx_err(move |tx| {
                let updated = tx
                    .execute(
                        "UPDATE messages
                         SET status = 'CANCELLED',
                             lease_token = NULL,
                             visibility_expires_ms = NULL,
                             last_error = ?2
                         WHERE message_id = ?1
                           AND status NOT IN ('COMPLETED','DEAD_LETTER','EXPIRED','CANCELLED')",
                        params![mid, why],
                    )
                    .map_err(StorageError::from)?;
                Ok(updated > 0)
            })
            .await
    }

    async fn cancel_task_messages(&self, task_id: &TaskId, reason: &str) -> QueueResult<usize> {
        let tid = task_id.to_string();
        let why = reason.to_owned();
        self.inner
            .storage
            .write_tx_err(move |tx| {
                let updated = tx
                    .execute(
                        "UPDATE messages
                         SET status = 'CANCELLED',
                             lease_token = NULL,
                             visibility_expires_ms = NULL,
                             last_error = ?2
                         WHERE task_id = ?1
                           AND status NOT IN ('COMPLETED','DEAD_LETTER','EXPIRED','CANCELLED')",
                        params![tid, why],
                    )
                    .map_err(StorageError::from)?;
                Ok(updated)
            })
            .await
    }

    async fn maintenance_tick(&self, now_ms: i64) -> QueueResult<MaintenanceReport> {
        let retry_policy = self.inner.config.retry_policy.clone();
        let emit_outbox = self.inner.bus.is_some();

        let report = self
            .inner
            .storage
            .write_tx_err(move |tx| run_maintenance_tx(tx, now_ms, &retry_policy, emit_outbox))
            .await?;

        if report.moved_to_dead_letter_count > 0 {
            self.notify_bus();
        }
        Ok(report)
    }

    async fn replay_dead_letter(&self, message_id: &MessageId) -> QueueResult<Envelope> {
        let mid = message_id.to_string();
        self.inner
            .storage
            .write_tx_err(move |tx| {
                let current = fetch_envelope_conn(tx, &mid)?
                    .ok_or_else(|| QueueError::NotFound {
                        message_id: mid.clone(),
                    })?;
                if current.status != MessageStatus::DeadLetter {
                    return Err(QueueError::InvalidMessageState {
                        message_id: mid,
                        status: current.status.as_str().to_owned(),
                        expected: "DEAD_LETTER",
                    });
                }
                let now = now_unix_ms();
                let target_queue = current.original_queue.as_str();
                tx.execute(
                    "UPDATE messages
                     SET queue_name = ?2,
                         status = 'QUEUED',
                         retry_count = 0,
                         available_at_ms = ?3,
                         lease_token = NULL,
                         consumer_id = NULL,
                         visibility_expires_ms = NULL,
                         last_error = NULL
                     WHERE message_id = ?1",
                    params![mid, target_queue, now],
                )
                .map_err(StorageError::from)?;
                fetch_envelope_conn(tx, &mid)?.ok_or(QueueError::NotFound { message_id: mid })
            })
            .await
    }

    async fn get_message(&self, message_id: &MessageId) -> QueueResult<Option<Envelope>> {
        let mid = message_id.to_string();
        self.inner
            .storage
            .read_err(move |conn| fetch_envelope_conn(conn, &mid))
            .await
    }

    async fn list_messages(&self, filter: MessageFilter) -> QueueResult<Vec<Envelope>> {
        self.inner
            .storage
            .read_err(move |conn| list_messages_conn(conn, &filter))
            .await
    }

    async fn monitor_snapshot(&self) -> QueueResult<QueueMonitorSnapshot> {
        self.inner.storage.read_err(build_monitor_snapshot).await
    }
}

struct LeaseRow {
    status: MessageStatus,
    lease_token: Option<String>,
    visibility_expires_ms: Option<i64>,
    retry_count: u32,
    max_retries: u32,
    project_id: Option<String>,
    correlation_id: String,
    causation_id: Option<String>,
}

fn fetch_lease_state(conn: &Connection, message_id: &str) -> QueueResult<LeaseRow> {
    let row = conn
        .query_row(
            "SELECT status, lease_token, visibility_expires_ms, retry_count, max_retries,
                    project_id, correlation_id, causation_id
             FROM messages WHERE message_id = ?1",
            params![message_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, u32>(3)?,
                    r.get::<_, u32>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .optional()
        .map_err(StorageError::from)?
        .ok_or_else(|| QueueError::NotFound {
            message_id: message_id.to_owned(),
        })?;

    Ok(LeaseRow {
        status: MessageStatus::from_str(&row.0)?,
        lease_token: row.1,
        visibility_expires_ms: row.2,
        retry_count: row.3,
        max_retries: row.4,
        project_id: row.5,
        correlation_id: row.6,
        causation_id: row.7,
    })
}

fn publish_in_tx(
    tx: &Transaction<'_>,
    env: &Envelope,
    max_queue_depth: usize,
    emit_outbox: bool,
) -> QueueResult<PublishOutcome> {
    if let Some(idem_key) = &env.idempotency_key {
        if let Some(existing_id) = tx
            .query_row(
                "SELECT message_id FROM messages WHERE idempotency_key = ?1",
                params![idem_key],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(StorageError::from)?
        {
            return Ok(PublishOutcome::Duplicate {
                existing_message_id: MessageId::from_string(existing_id)?,
                idempotency_key: idem_key.clone(),
            });
        }
    }

    let queue_wire = env.queue_name.as_str();
    let orig_wire = env.original_queue.as_str();

    // PriorityExpress bypasses standard queue depth backpressure so stop/cancel signals never stall.
    if env.queue_name != QueueName::PriorityExpress {
        let active_depth: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM messages
                 WHERE queue_name = ?1 AND status IN ('QUEUED','RETRY_PENDING','DELIVERED','PROCESSING')",
                params![queue_wire],
                |r| r.get(0),
            )
            .map_err(StorageError::from)?;
        let current = active_depth as usize;
        if current >= max_queue_depth {
            return Err(QueueError::Backpressure {
                queue: queue_wire,
                current,
                limit: max_queue_depth,
            });
        }
    }

    let payload_json = serde_json::to_string(&env.payload)?;
    let ancestors_json = serde_json::to_string(&env.ancestor_agents)?;

    tx.execute(
        "INSERT INTO messages (
            message_id, project_id, queue_name, original_queue,
            conversation_id, task_id, workflow_id,
            sender_id, receiver_id, message_type, priority, payload_json,
            correlation_id, causation_id, idempotency_key,
            delegation_depth, hop_count, ancestor_agents_json,
            status, retry_count, max_retries,
            available_at_ms, created_at_ms, expires_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?4,
            ?5, ?6, ?7,
            ?8, ?9, ?10, ?11, ?12,
            ?13, ?14, ?15,
            ?16, ?17, ?18,
            'QUEUED', ?19, ?20,
            ?21, ?22, ?23
         )",
        params![
            env.message_id.as_str(),
            env.project_id.as_ref().map(ProjectId::as_str),
            queue_wire,
            orig_wire,
            env.conversation_id.as_ref().map(ConversationId::as_str),
            env.task_id.as_ref().map(TaskId::as_str),
            env.workflow_id.as_ref().map(WorkflowId::as_str),
            env.sender_id.to_wire(),
            env.receiver_id.to_wire(),
            env.message_type.as_str(),
            env.priority.as_i64(),
            payload_json,
            env.correlation_id.as_str(),
            env.causation_id.as_ref().map(MessageId::as_str),
            env.idempotency_key,
            i64::from(env.delegation_depth),
            i64::from(env.hop_count),
            ancestors_json,
            env.retry_count,
            env.max_retries,
            env.available_at_ms,
            env.created_at_ms,
            env.expires_at_ms,
        ],
    )
    .map_err(StorageError::from)?;

    if emit_outbox {
        let mut ev = NewOutboxEvent::new(
            "message.received",
            "message",
            env.message_id.as_str(),
            json!({
                "queue": queue_wire,
                "message_type": env.message_type.as_str(),
                "sender": env.sender_id.to_wire(),
                "receiver": env.receiver_id.to_wire(),
                "priority": env.priority.as_i64(),
            }),
        )
        .with_correlation(
            Some(env.correlation_id.to_string()),
            env.causation_id.as_ref().map(ToString::to_string),
        );
        if let Some(pid) = &env.project_id {
            ev = ev.with_project(pid.as_str());
        }
        insert_outbox_event_tx(tx, &ev)?;
    }

    Ok(PublishOutcome::Enqueued {
        message_id: env.message_id.clone(),
        queue: env.queue_name.clone(),
    })
}

fn claim_next_message_tx(
    tx: &Transaction<'_>,
    queue_wire: &str,
    consumer_id: &str,
    visibility_ms: i64,
    emit_outbox: bool,
) -> QueueResult<Option<(Envelope, String, i64)>> {
    let now = now_unix_ms();

    // Sweep expired messages in this queue before claiming so stale TTL items are never delivered.
    tx.execute(
        "UPDATE messages
         SET status = 'EXPIRED'
         WHERE queue_name = ?1
           AND status = 'QUEUED'
           AND expires_at_ms IS NOT NULL
           AND expires_at_ms <= ?2",
        params![queue_wire, now],
    )
    .map_err(StorageError::from)?;

    let next_id: Option<String> = tx
        .query_row(
            "SELECT message_id
             FROM messages
             WHERE queue_name = ?1
               AND status = 'QUEUED'
               AND available_at_ms <= ?2
               AND (expires_at_ms IS NULL OR expires_at_ms > ?2)
             ORDER BY priority DESC, created_at_ms ASC
             LIMIT 1",
            params![queue_wire, now],
            |r| r.get(0),
        )
        .optional()
        .map_err(StorageError::from)?;

    let Some(mid) = next_id else {
        return Ok(None);
    };

    let lease_token = Uuid::new_v4().to_string();
    let vis_exp = now.saturating_add(visibility_ms);

    tx.execute(
        "UPDATE messages
         SET status = 'DELIVERED',
             consumer_id = ?2,
             lease_token = ?3,
             visibility_expires_ms = ?4,
             delivered_at_ms = ?5
         WHERE message_id = ?1 AND status = 'QUEUED'",
        params![mid, consumer_id, lease_token, vis_exp, now],
    )
    .map_err(StorageError::from)?;

    let env = fetch_envelope_conn(tx, &mid)?.ok_or_else(|| QueueError::NotFound {
        message_id: mid.clone(),
    })?;

    if emit_outbox {
        let mut ev = NewOutboxEvent::new(
            "message.delivered",
            "message",
            &mid,
            json!({
                "queue": queue_wire,
                "consumer_id": consumer_id,
                "visibility_expires_ms": vis_exp,
            }),
        )
        .with_correlation(
            Some(env.correlation_id.to_string()),
            env.causation_id.as_ref().map(ToString::to_string),
        );
        if let Some(pid) = &env.project_id {
            ev = ev.with_project(pid.as_str());
        }
        insert_outbox_event_tx(tx, &ev)?;
    }

    Ok(Some((env, lease_token, vis_exp)))
}

fn complete_in_tx(
    tx: &Transaction<'_>,
    mid: &str,
    lease_token: &str,
    emit_outbox: bool,
) -> QueueResult<()> {
    let current = fetch_lease_state(tx, mid)?;
    if current.lease_token.as_deref() != Some(lease_token) {
        return Err(QueueError::LeaseMismatch {
            message_id: mid.to_owned(),
        });
    }
    if !matches!(
        current.status,
        MessageStatus::Delivered | MessageStatus::Processing | MessageStatus::Acknowledged
    ) {
        return Err(QueueError::InvalidMessageState {
            message_id: mid.to_owned(),
            status: current.status.as_str().to_owned(),
            expected: "DELIVERED, PROCESSING, or ACKNOWLEDGED",
        });
    }

    let now = now_unix_ms();
    tx.execute(
        "UPDATE messages
         SET status = 'COMPLETED',
             acknowledged_at_ms = COALESCE(acknowledged_at_ms, ?2),
             completed_at_ms = ?2,
             lease_token = NULL,
             visibility_expires_ms = NULL
         WHERE message_id = ?1",
        params![mid, now],
    )
    .map_err(StorageError::from)?;

    if emit_outbox {
        let mut ev = NewOutboxEvent::new(
            "message.completed",
            "message",
            mid,
            json!({ "completed_at_ms": now }),
        )
        .with_correlation(Some(current.correlation_id), current.causation_id);
        if let Some(pid) = current.project_id {
            ev = ev.with_project(pid);
        }
        insert_outbox_event_tx(tx, &ev)?;
    }

    Ok(())
}

fn nack_in_tx(
    tx: &Transaction<'_>,
    mid: &str,
    lease_token: &str,
    reason: &str,
    retryable: bool,
    retry_policy: &RetryPolicy,
    emit_outbox: bool,
) -> QueueResult<MessageStatus> {
    let current = fetch_lease_state(tx, mid)?;
    if current.lease_token.as_deref() != Some(lease_token) {
        return Err(QueueError::LeaseMismatch {
            message_id: mid.to_owned(),
        });
    }
    if !matches!(
        current.status,
        MessageStatus::Delivered | MessageStatus::Processing | MessageStatus::Acknowledged
    ) {
        return Err(QueueError::InvalidMessageState {
            message_id: mid.to_owned(),
            status: current.status.as_str().to_owned(),
            expected: "DELIVERED or PROCESSING",
        });
    }

    let now = now_unix_ms();
    let next_attempt = current.retry_count.saturating_add(1);

    if retryable && next_attempt <= current.max_retries {
        let delay = retry_policy.backoff_delay_ms(next_attempt);
        let next_available = now.saturating_add(delay);
        tx.execute(
            "UPDATE messages
             SET status = 'RETRY_PENDING',
                 retry_count = ?2,
                 available_at_ms = ?3,
                 lease_token = NULL,
                 consumer_id = NULL,
                 visibility_expires_ms = NULL,
                 last_error = ?4
             WHERE message_id = ?1",
            params![mid, next_attempt, next_available, reason],
        )
        .map_err(StorageError::from)?;
        Ok(MessageStatus::RetryPending)
    } else {
        // Transition FAILED -> DEAD_LETTER atomically and route into `dead_letter_queue`.
        tx.execute(
            "UPDATE messages
             SET status = 'DEAD_LETTER',
                 queue_name = 'dead_letter_queue',
                 retry_count = ?2,
                 lease_token = NULL,
                 consumer_id = NULL,
                 visibility_expires_ms = NULL,
                 last_error = ?3
             WHERE message_id = ?1",
            params![mid, next_attempt, reason],
        )
        .map_err(StorageError::from)?;

        if emit_outbox {
            let mut ev = NewOutboxEvent::new(
                "message.dead_lettered",
                "message",
                mid,
                json!({
                    "reason": reason,
                    "retry_count": next_attempt,
                }),
            )
            .with_correlation(Some(current.correlation_id), current.causation_id);
            if let Some(pid) = current.project_id {
                ev = ev.with_project(pid);
            }
            insert_outbox_event_tx(tx, &ev)?;
        }

        Ok(MessageStatus::DeadLetter)
    }
}

fn run_maintenance_tx(
    tx: &Transaction<'_>,
    now_ms: i64,
    retry_policy: &RetryPolicy,
    emit_outbox: bool,
) -> QueueResult<MaintenanceReport> {
    let mut report = MaintenanceReport::default();

    // 1. Expire TTL-elapsed messages.
    report.expired_count = tx
        .execute(
            "UPDATE messages
             SET status = 'EXPIRED', lease_token = NULL, visibility_expires_ms = NULL
             WHERE status IN ('QUEUED','RETRY_PENDING')
               AND expires_at_ms IS NOT NULL
               AND expires_at_ms <= ?1",
            params![now_ms],
        )
        .map_err(StorageError::from)?;

    // 2. Promote ready scheduled messages into their original destination queue.
    let real_now = now_unix_ms();
    report.promoted_scheduled_count = tx
        .execute(
            "UPDATE messages
             SET queue_name = original_queue,
                 status = 'QUEUED',
                 available_at_ms = MIN(available_at_ms, ?2)
             WHERE queue_name = 'scheduled_messages'
               AND status = 'QUEUED'
               AND available_at_ms <= ?1",
            params![now_ms, real_now],
        )
        .map_err(StorageError::from)?;

    // 3. Promote backoff-elapsed RETRY_PENDING messages back to QUEUED.
    report.promoted_retry_count = tx
        .execute(
            "UPDATE messages
             SET status = 'QUEUED',
                 available_at_ms = MIN(available_at_ms, ?2)
             WHERE status = 'RETRY_PENDING'
               AND available_at_ms <= ?1",
            params![now_ms, real_now],
        )
        .map_err(StorageError::from)?;

    // 4. Reclaim timed-out in-flight messages whose visibility lease has expired.
    let timed_out: Vec<(String, u32, u32, Option<String>, String, Option<String>)> = {
        let mut stmt = tx
            .prepare(
                "SELECT message_id, retry_count, max_retries, project_id, correlation_id, causation_id
                 FROM messages
                 WHERE status IN ('DELIVERED','PROCESSING','ACKNOWLEDGED')
                   AND visibility_expires_ms IS NOT NULL
                   AND visibility_expires_ms <= ?1",
            )
            .map_err(StorageError::from)?;
        let rows = stmt
            .query_map(params![now_ms], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .map_err(StorageError::from)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)?
    };

    for (mid, retry_count, max_retries, project_id, corr_id, caus_id) in timed_out {
        let next_attempt = retry_count.saturating_add(1);
        if next_attempt <= max_retries {
            let delay = retry_policy.backoff_delay_ms(next_attempt);
            tx.execute(
                "UPDATE messages
                 SET status = 'RETRY_PENDING',
                     retry_count = ?2,
                     available_at_ms = ?3,
                     lease_token = NULL,
                     consumer_id = NULL,
                     visibility_expires_ms = NULL,
                     last_error = 'visibility lease expired'
                 WHERE message_id = ?1",
                params![mid, next_attempt, now_ms.saturating_add(delay)],
            )
            .map_err(StorageError::from)?;
            report.reclaimed_to_retry_count += 1;
        } else {
            tx.execute(
                "UPDATE messages
                 SET status = 'DEAD_LETTER',
                     queue_name = 'dead_letter_queue',
                     retry_count = ?2,
                     lease_token = NULL,
                     consumer_id = NULL,
                     visibility_expires_ms = NULL,
                     last_error = 'visibility lease expired; max retries exhausted'
                 WHERE message_id = ?1",
                params![mid, next_attempt],
            )
            .map_err(StorageError::from)?;
            report.moved_to_dead_letter_count += 1;

            if emit_outbox {
                let mut ev = NewOutboxEvent::new(
                    "message.dead_lettered",
                    "message",
                    &mid,
                    json!({
                        "reason": "visibility lease expired; max retries exhausted",
                        "retry_count": next_attempt,
                    }),
                )
                .with_correlation(Some(corr_id), caus_id);
                if let Some(pid) = project_id {
                    ev = ev.with_project(pid);
                }
                insert_outbox_event_tx(tx, &ev)?;
            }
        }
    }

    Ok(report)
}

const SELECT_ENVELOPE_COLUMNS: &str = "
    message_id, project_id, queue_name, original_queue,
    conversation_id, task_id, workflow_id,
    sender_id, receiver_id, message_type, priority, payload_json,
    correlation_id, causation_id, idempotency_key,
    delegation_depth, hop_count, ancestor_agents_json,
    created_at_ms, available_at_ms, expires_at_ms,
    status, retry_count, max_retries, last_error
";

fn map_envelope_row(row: &Row<'_>) -> Result<Envelope, QueueError> {
    let message_id = MessageId::from_string(row.get::<_, String>(0).map_err(StorageError::from)?)?;
    let project_id = row
        .get::<_, Option<String>>(1)
        .map_err(StorageError::from)?
        .map(ProjectId::from_string)
        .transpose()?;
    let queue_name = QueueName::parse(&row.get::<_, String>(2).map_err(StorageError::from)?)?;
    let original_queue = QueueName::parse(&row.get::<_, String>(3).map_err(StorageError::from)?)?;
    let conversation_id = row
        .get::<_, Option<String>>(4)
        .map_err(StorageError::from)?
        .map(ConversationId::from_string)
        .transpose()?;
    let task_id = row
        .get::<_, Option<String>>(5)
        .map_err(StorageError::from)?
        .map(TaskId::from_string)
        .transpose()?;
    let workflow_id = row
        .get::<_, Option<String>>(6)
        .map_err(StorageError::from)?
        .map(WorkflowId::from_string)
        .transpose()?;
    let sender_id = ActorId::parse_wire(&row.get::<_, String>(7).map_err(StorageError::from)?)?;
    let receiver_id = ActorId::parse_wire(&row.get::<_, String>(8).map_err(StorageError::from)?)?;
    let message_type = MessageType::from_str(&row.get::<_, String>(9).map_err(StorageError::from)?)?;
    let priority = MessagePriority::from_i64(row.get::<_, i64>(10).map_err(StorageError::from)?);
    let payload_raw: String = row.get(11).map_err(StorageError::from)?;
    let payload = serde_json::from_str(&payload_raw)?;
    let correlation_id =
        CorrelationId::from_string(row.get::<_, String>(12).map_err(StorageError::from)?)?;
    let causation_id = row
        .get::<_, Option<String>>(13)
        .map_err(StorageError::from)?
        .map(MessageId::from_string)
        .transpose()?;
    let idempotency_key: Option<String> = row.get(14).map_err(StorageError::from)?;
    let delegation_depth = row.get::<_, i64>(15).map_err(StorageError::from)? as u8;
    let hop_count = row.get::<_, i64>(16).map_err(StorageError::from)? as u32;
    let ancestors_raw: String = row.get(17).map_err(StorageError::from)?;
    let ancestor_agents: Vec<String> = serde_json::from_str(&ancestors_raw)?;
    let created_at_ms: i64 = row.get(18).map_err(StorageError::from)?;
    let available_at_ms: i64 = row.get(19).map_err(StorageError::from)?;
    let expires_at_ms: Option<i64> = row.get(20).map_err(StorageError::from)?;
    let status = MessageStatus::from_str(&row.get::<_, String>(21).map_err(StorageError::from)?)?;
    let retry_count: u32 = row.get(22).map_err(StorageError::from)?;
    let max_retries: u32 = row.get(23).map_err(StorageError::from)?;
    let last_error: Option<String> = row.get(24).map_err(StorageError::from)?;

    Ok(Envelope {
        message_id,
        project_id,
        queue_name,
        original_queue,
        conversation_id,
        task_id,
        workflow_id,
        sender_id,
        receiver_id,
        message_type,
        priority,
        payload,
        correlation_id,
        causation_id,
        idempotency_key,
        delegation_depth,
        hop_count,
        ancestor_agents,
        created_at_ms,
        available_at_ms,
        expires_at_ms,
        status,
        retry_count,
        max_retries,
        last_error,
    })
}

fn fetch_envelope_conn(conn: &Connection, message_id: &str) -> QueueResult<Option<Envelope>> {
    let sql = format!("SELECT {SELECT_ENVELOPE_COLUMNS} FROM messages WHERE message_id = ?1");
    let mut stmt = conn.prepare(&sql).map_err(StorageError::from)?;
    let mut rows = stmt
        .query(params![message_id])
        .map_err(StorageError::from)?;
    if let Some(row) = rows.next().map_err(StorageError::from)? {
        Ok(Some(map_envelope_row(row)?))
    } else {
        Ok(None)
    }
}

fn list_messages_conn(conn: &Connection, filter: &MessageFilter) -> QueueResult<Vec<Envelope>> {
    let mut clauses = Vec::new();
    let mut values: Vec<SqlValue> = Vec::new();

    if let Some(q) = &filter.queue_name {
        clauses.push("queue_name = ?");
        values.push(SqlValue::Text(q.as_str()));
    }
    if let Some(st) = &filter.status {
        clauses.push("status = ?");
        values.push(SqlValue::Text(st.as_str().to_owned()));
    }
    if let Some(mt) = &filter.message_type {
        clauses.push("message_type = ?");
        values.push(SqlValue::Text(mt.as_str().to_owned()));
    }
    if let Some(rx) = &filter.receiver_id {
        clauses.push("receiver_id = ?");
        values.push(SqlValue::Text(rx.to_wire()));
    }
    if let Some(corr) = &filter.correlation_id {
        clauses.push("correlation_id = ?");
        values.push(SqlValue::Text(corr.clone()));
    }
    if let Some(tid) = &filter.task_id {
        clauses.push("task_id = ?");
        values.push(SqlValue::Text(tid.clone()));
    }

    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let limit = if filter.limit == 0 { 100 } else { filter.limit.min(2_000) };
    values.push(SqlValue::Integer(limit as i64));

    let sql = format!(
        "SELECT {SELECT_ENVELOPE_COLUMNS}
         FROM messages
         {where_sql}
         ORDER BY created_at_ms ASC
         LIMIT ?"
    );

    let mut stmt = conn.prepare(&sql).map_err(StorageError::from)?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(values.iter()))
        .map_err(StorageError::from)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(StorageError::from)? {
        out.push(map_envelope_row(row)?);
    }
    Ok(out)
}

fn build_monitor_snapshot(conn: &Connection) -> QueueResult<QueueMonitorSnapshot> {
    let now = now_unix_ms();
    let mut map: HashMap<String, QueueStats> = HashMap::new();

    let mut stmt = conn
        .prepare(
            "SELECT queue_name, status, COUNT(*), MIN(created_at_ms)
             FROM messages
             GROUP BY queue_name, status
             ORDER BY queue_name ASC",
        )
        .map_err(StorageError::from)?;

    let mut rows = stmt.query([]).map_err(StorageError::from)?;
    while let Some(row) = rows.next().map_err(StorageError::from)? {
        let qname: String = row.get(0).map_err(StorageError::from)?;
        let status_str: String = row.get(1).map_err(StorageError::from)?;
        let count = row.get::<_, i64>(2).map_err(StorageError::from)? as usize;
        let min_created: Option<i64> = row.get(3).map_err(StorageError::from)?;

        let entry = map
            .entry(qname.clone())
            .or_insert_with(|| QueueStats {
                queue_name: qname,
                ..QueueStats::default()
            });

        match status_str.as_str() {
            "QUEUED" => {
                entry.queued += count;
                if let Some(oldest) = min_created {
                    let age = now.saturating_sub(oldest).max(0);
                    entry.oldest_queued_age_ms = Some(
                        entry
                            .oldest_queued_age_ms
                            .map_or(age, |curr| curr.max(age)),
                    );
                }
            }
            "DELIVERED" => entry.delivered += count,
            "PROCESSING" => entry.processing += count,
            "ACKNOWLEDGED" => entry.acknowledged += count,
            "COMPLETED" => entry.completed += count,
            "RETRY_PENDING" => entry.retry_pending += count,
            "FAILED" => entry.failed += count,
            "DEAD_LETTER" => entry.dead_letter += count,
            "EXPIRED" => entry.expired += count,
            "CANCELLED" => entry.cancelled += count,
            _ => {}
        }
    }

    let mut queues: Vec<QueueStats> = map.into_values().collect();
    queues.sort_by(|a, b| a.queue_name.cmp(&b.queue_name));

    let total_dead_letters = queues.iter().map(|q| q.dead_letter).sum();
    let total_in_flight = queues
        .iter()
        .map(|q| q.delivered + q.processing + q.acknowledged)
        .sum();

    Ok(QueueMonitorSnapshot {
        captured_at_ms: now,
        queues,
        total_dead_letters,
        total_in_flight,
    })
}
