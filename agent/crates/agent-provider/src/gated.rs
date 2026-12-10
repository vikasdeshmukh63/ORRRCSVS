//! Spend-gated tool wrapper — checks limits before execute and appends ledger rows after.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_core::{Tool, ToolContext, ToolError, ToolOutcome};
use async_trait::async_trait;
use serde_json::Value;

use crate::ledger::{SpendLedger, SpendRecord};
use crate::manifest::SpendingLimits;
use crate::spend::{SpendCheck, SpendDecision, check_spend};

/// Wraps any `Tool` so paid provider calls respect spending limits and leave a ledger trail.
pub struct SpendGatedTool {
    inner: Arc<dyn Tool>,
    provider_id: String,
    tool_id: String,
    estimated_cost_usd: f64,
    ledger: Arc<SpendLedger>,
    limits: SpendingLimits,
    /// Optional ResourceQuota.max_cost_usd_per_task override (defaults to limits.per_task).
    max_cost_usd_per_task: Option<f64>,
    task_id: Option<String>,
}

impl SpendGatedTool {
    pub fn new(
        inner: Arc<dyn Tool>,
        provider_id: impl Into<String>,
        tool_id: impl Into<String>,
        estimated_cost_usd: f64,
        ledger: Arc<SpendLedger>,
        limits: SpendingLimits,
        max_cost_usd_per_task: Option<f64>,
    ) -> Self {
        Self {
            inner,
            provider_id: provider_id.into(),
            tool_id: tool_id.into(),
            estimated_cost_usd,
            ledger,
            limits,
            max_cost_usd_per_task,
            task_id: None,
        }
    }

    pub fn with_task_id(mut self, task_id: Option<String>) -> Self {
        self.task_id = task_id;
        self
    }
}

#[async_trait]
impl Tool for SpendGatedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters_schema(&self) -> Value {
        self.inner.parameters_schema()
    }

    fn timeout(&self) -> Duration {
        self.inner.timeout()
    }

    fn hidden(&self) -> bool {
        self.inner.hidden()
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let mut limits = self.limits.clone();
        if let Some(max) = self.max_cost_usd_per_task {
            limits.per_task = Some(max);
        }
        // Align with ResourceQuota.max_cost_usd_per_task default (10.0) when unset.
        if limits.per_task.is_none() {
            limits.per_task = Some(10.0);
        }
        let decision = check_spend(
            &self.ledger,
            &limits,
            &SpendCheck {
                provider_id: self.provider_id.clone(),
                tool_id: self.tool_id.clone(),
                task_id: self.task_id.clone(),
                estimated_cost_usd: self.estimated_cost_usd,
            },
        );
        match decision {
            SpendDecision::Block { reason } => {
                return Ok(ToolOutcome::err(format!("Spend limit: {reason}")));
            }
            SpendDecision::RequireApproval { reason } => {
                // PolicyEngine maps paid YepAPI tools to Payment (always ask in STRICT).
                // Still allow the tool path: Approver / needs_approval handles consent.
                let _ = reason;
            }
            SpendDecision::Allow => {}
        }

        let outcome = self.inner.call(arguments, cx).await?;
        let success = !outcome.is_error;
        let error_code = if success {
            None
        } else {
            Some("PROVIDER_TOOL_ERROR".into())
        };
        let _ = self.ledger.append(&SpendRecord {
            provider: self.provider_id.clone(),
            tool_id: self.tool_id.clone(),
            timestamp_unix_ms: now_ms(),
            success,
            estimated_cost_usd: Some(self.estimated_cost_usd),
            actual_cost_usd: if success {
                Some(self.estimated_cost_usd)
            } else {
                None
            },
            task_id: self.task_id.clone(),
            execution_id: None,
            error_code,
        });
        Ok(outcome)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
