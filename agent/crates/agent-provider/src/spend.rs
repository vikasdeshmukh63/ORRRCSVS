use crate::ledger::SpendLedger;
use crate::manifest::SpendingLimits;

#[derive(Clone, Debug)]
pub struct SpendCheck {
    pub provider_id: String,
    pub tool_id: String,
    pub task_id: Option<String>,
    pub estimated_cost_usd: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SpendDecision {
    Allow,
    RequireApproval { reason: String },
    Block { reason: String },
}

/// Evaluate spending limits before a paid provider call.
///
/// Estimates are upper bounds only — volume-priced tools may bill more after results return.
pub fn check_spend(ledger: &SpendLedger, limits: &SpendingLimits, check: &SpendCheck) -> SpendDecision {
    let policy = limits.policy.to_ascii_lowercase();
    if policy == "strict" {
        return SpendDecision::RequireApproval {
            reason: format!(
                "STRICT policy: approve paid `{}` (~${:.4})",
                check.tool_id, check.estimated_cost_usd
            ),
        };
    }

    if let Some(max) = limits.per_call {
        if check.estimated_cost_usd > max {
            return SpendDecision::Block {
                reason: format!(
                    "Estimated ${:.4} exceeds per-call limit ${:.4} for `{}`",
                    check.estimated_cost_usd, max, check.tool_id
                ),
            };
        }
    }

    if let Some(max) = limits.daily {
        let used = ledger.spent_today(&check.provider_id);
        if used + check.estimated_cost_usd > max {
            return SpendDecision::Block {
                reason: format!(
                    "Daily provider spend ${used:.4} + estimate would exceed ${max:.4}"
                ),
            };
        }
    }

    if let Some(max) = limits.monthly {
        let used = ledger.spent_month(&check.provider_id);
        if used + check.estimated_cost_usd > max {
            return SpendDecision::Block {
                reason: format!(
                    "Monthly provider spend ${used:.4} + estimate would exceed ${max:.4}"
                ),
            };
        }
    }

    if let (Some(max), Some(task_id)) = (limits.per_task, check.task_id.as_deref()) {
        let used = ledger.spent_task(&check.provider_id, task_id);
        if used + check.estimated_cost_usd > max {
            return SpendDecision::Block {
                reason: format!("Task spend ${used:.4} + estimate would exceed ${max:.4}"),
            };
        }
    }

    if let Some(max) = limits.per_provider {
        let used = ledger.spent_total(&check.provider_id);
        if used + check.estimated_cost_usd > max {
            return SpendDecision::Block {
                reason: format!("Provider lifetime spend ${used:.4} + estimate would exceed ${max:.4}"),
            };
        }
    }

    if policy == "low" && check.estimated_cost_usd > limits.per_call.unwrap_or(0.05) {
        return SpendDecision::RequireApproval {
            reason: format!(
                "LOW policy: `{}` estimate ${:.4} needs approval",
                check.tool_id, check.estimated_cost_usd
            ),
        };
    }

    SpendDecision::Allow
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::SpendLedger;

    #[test]
    fn strict_always_asks() {
        let dir = std::env::temp_dir().join(format!("orca-spend-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let ledger = SpendLedger::open(dir.join("usage.jsonl")).unwrap();
        let limits = SpendingLimits {
            policy: "strict".into(),
            ..Default::default()
        };
        let decision = check_spend(
            &ledger,
            &limits,
            &SpendCheck {
                provider_id: "yepapi".into(),
                tool_id: "yepapi.seo.keywords".into(),
                task_id: None,
                estimated_cost_usd: 0.01,
            },
        );
        assert!(matches!(decision, SpendDecision::RequireApproval { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daily_cap_blocks() {
        let dir = std::env::temp_dir().join(format!("orca-spend-daily-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let ledger = SpendLedger::open(dir.join("usage.jsonl")).unwrap();
        ledger
            .append(&crate::ledger::SpendRecord {
                provider: "yepapi".into(),
                tool_id: "yepapi.seo.keywords".into(),
                timestamp_unix_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0),
                success: true,
                estimated_cost_usd: Some(0.5),
                actual_cost_usd: Some(0.5),
                task_id: None,
                execution_id: None,
                error_code: None,
            })
            .unwrap();
        let limits = SpendingLimits {
            policy: "medium".into(),
            daily: Some(0.4),
            ..Default::default()
        };
        let decision = check_spend(
            &ledger,
            &limits,
            &SpendCheck {
                provider_id: "yepapi".into(),
                tool_id: "yepapi.seo.keywords".into(),
                task_id: None,
                estimated_cost_usd: 0.15,
            },
        );
        assert!(matches!(decision, SpendDecision::Block { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
