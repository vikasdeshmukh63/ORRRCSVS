//! Optional external tool providers for the Agent OS.
//!
//! Core AgentLoop never depends on a concrete provider (YepAPI, etc.). Providers
//! register `Arc<dyn Tool>` into the same [`ToolRegistry`] the loop already uses.
//!
//! Lifecycle: Uninstalled → Installed → Disabled → Configured → Connecting →
//! Connected → Error (+ Disconnecting).

#![forbid(unsafe_code)]

mod gated;
mod ledger;
mod manifest;
mod registry;
mod spend;
mod types;

pub use gated::SpendGatedTool;
pub use ledger::{SpendLedger, SpendRecord};
pub use manifest::{ProviderManifest, SpendingLimits, load_manifest, save_manifest};
pub use registry::{ProviderEntry, ProviderRegistry};
pub use spend::{SpendCheck, SpendDecision, check_spend};
pub use types::{
    ProviderConfig, ProviderError, ProviderHealth, ProviderId, ProviderLifecycle, ProviderResult,
    ToolCatalogEntry, ToolExecutionContext, ToolExecutionError, ToolExecutionResult, ToolProvider,
};

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_core::ToolRegistry;

/// Workspace-relative root for provider state (manifests, usage). Never stores secrets.
pub fn providers_root(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".orca").join("providers")
}

/// Register tools from every **enabled + connected** provider into `registry`.
///
/// Failures in one provider are reported and skipped; they never abort assembly.
/// Each tool is wrapped in [`SpendGatedTool`] so ResourceQuota / provider caps apply
/// before execution and successful/failed calls append to the provider usage ledger.
pub async fn register_active_provider_tools(
    registry: &mut ToolRegistry,
    providers: &ProviderRegistry,
) -> Vec<ProviderHealth> {
    register_active_provider_tools_for_agent(registry, providers, None).await
}

/// Same as [`register_active_provider_tools`], but filters by Agent OS kind allowlist
/// when `agent_kind` is `Some`. IDE chat passes `None` (user opt-in via Integrations).
pub async fn register_active_provider_tools_for_agent(
    registry: &mut ToolRegistry,
    providers: &ProviderRegistry,
    agent_kind: Option<&str>,
) -> Vec<ProviderHealth> {
    let mut reports = Vec::new();
    for entry in providers.entries() {
        if !entry.should_contribute_tools() {
            continue;
        }
        if let Some(kind) = agent_kind {
            if !entry.manifest.allows_agent_kind(kind) {
                reports.push(ProviderHealth {
                    provider_id: entry.id.clone(),
                    ok: true,
                    status: entry.lifecycle,
                    message: Some(format!("skipped for agent kind `{kind}` (allowlist)")),
                    balance_usd: entry.last_balance_usd,
                });
                continue;
            }
        }
        match entry.provider.discover_tools().await {
            Ok(tools) => {
                let catalog = entry.provider.catalog().await.unwrap_or_default();
                for tool in tools {
                    let tool_name = tool.name().to_owned();
                    let estimate = catalog
                        .iter()
                        .find(|c| tool_name.contains(&c.name) || c.tool_id == tool_name)
                        .and_then(|c| c.estimated_cost_usd)
                        .unwrap_or(0.05);
                    let gated = Arc::new(SpendGatedTool::new(
                        tool,
                        entry.id.clone(),
                        tool_name,
                        estimate,
                        entry.ledger.clone(),
                        entry.manifest.spending_limits.clone(),
                        entry.manifest.spending_limits.per_task.or(Some(10.0)),
                    ));
                    registry.register(gated);
                }
                reports.push(ProviderHealth {
                    provider_id: entry.id.clone(),
                    ok: true,
                    status: entry.lifecycle,
                    message: None,
                    balance_usd: entry.last_balance_usd,
                });
            }
            Err(error) => {
                reports.push(ProviderHealth {
                    provider_id: entry.id.clone(),
                    ok: false,
                    status: ProviderLifecycle::Error,
                    message: Some(error.to_string()),
                    balance_usd: entry.last_balance_usd,
                });
            }
        }
    }
    reports
}

/// Convenience: build a registry helper that only needs an Arc registry of providers.
pub fn empty_registry() -> Arc<ProviderRegistry> {
    Arc::new(ProviderRegistry::new())
}
