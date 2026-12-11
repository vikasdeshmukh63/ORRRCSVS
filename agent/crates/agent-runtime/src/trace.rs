//! Bridges durable EventBus domain events into JSONL `TraceStore` records.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_bus::{DomainEvent, EventBus, EventFilter};
use agent_core::{ExecutionId, TraceRecord, TraceStore};
use agent_storage::CorrelationId;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Correlated execution id used for Agent OS host traces.
#[derive(Clone, Debug)]
pub struct TraceBridge {
    store: TraceStore,
    execution_id: ExecutionId,
    correlation_id: Arc<Mutex<Option<CorrelationId>>>,
}

impl TraceBridge {
    pub fn new(workspace_root: impl Into<PathBuf>, execution_id: ExecutionId) -> Self {
        Self {
            store: TraceStore::in_workspace(workspace_root),
            execution_id,
            correlation_id: Arc::new(Mutex::new(None)),
        }
    }

    pub fn store(&self) -> &TraceStore {
        &self.store
    }

    pub fn execution_id(&self) -> &ExecutionId {
        &self.execution_id
    }

    pub async fn set_correlation(&self, id: CorrelationId) {
        *self.correlation_id.lock().await = Some(id);
    }

    pub fn append_event(&self, event: &str, detail: impl Into<String>) {
        let record = TraceRecord {
            execution_id: self.execution_id.to_string(),
            timestamp_ms: now_ms(),
            event: event.to_owned(),
            state: None,
            tool: None,
            duration_ms: None,
            is_error: false,
            detail: detail.into(),
        };
        self.store.append_sync(&self.execution_id, &record);
    }

    /// Subscribe to EventBus and mirror matching events into the JSONL store.
    pub fn spawn(
        &self,
        bus: EventBus,
        mut cancel: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        let bridge = self.clone();
        tokio::spawn(async move {
            let mut sub = bus.subscribe(EventFilter::all());
            loop {
                if *cancel.borrow() {
                    break;
                }
                tokio::select! {
                    _ = cancel.changed() => {
                        if *cancel.borrow() {
                            break;
                        }
                    }
                    ev = sub.recv() => {
                        match ev {
                            Ok(event) => bridge.mirror(&event).await,
                            Err(_) => break,
                        }
                    }
                }
            }
        })
    }

    async fn mirror(&self, event: &DomainEvent) {
        let detail = format!(
            "aggregate={}:{} corr={} payload={}",
            event.aggregate_kind,
            event.aggregate_id,
            event.correlation_id.as_deref().unwrap_or("-"),
            event.payload
        );
        self.append_event(event.kind.as_str(), detail);
    }

    pub async fn read(&self) -> agent_core::AgentResult<Vec<TraceRecord>> {
        self.store.read(&self.execution_id).await
    }
}

/// Check whether a trace contains expected runtime markers.
pub fn trace_contains(records: &[TraceRecord], needle: &str) -> bool {
    records.iter().any(|r| {
        r.event.contains(needle) || r.detail.contains(needle) || r.execution_id.contains(needle)
    })
}
