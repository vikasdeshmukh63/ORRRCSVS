//! Turn/runtime bootstrap — registers YepAPI tools when the provider is enabled.

use std::path::Path;
use std::sync::Arc;

use agent_core::ToolRegistry;
use agent_provider::{
    ProviderConfig, ProviderRegistry, load_manifest, register_active_provider_tools_for_agent,
};
use serde_json::json;

use crate::{YEPAPI_ID, ensure_manifest, install_into_registry};

/// Ensure YepAPI is registered and, when enabled + keyed, contribute tools into `registry`.
///
/// `api_key_override` comes from the OS secret store (workbench); otherwise `YEP_API_KEY` env is used.
/// `agent_kind` filters Agent OS allowlists (`None` = IDE chat / user Integrations opt-in).
/// Never panics; provider failures are skipped so the IDE keeps working.
pub async fn register_yepapi_into(
    registry: &mut ToolRegistry,
    workspace_root: &Path,
    api_key_override: Option<String>,
) -> Arc<ProviderRegistry> {
    register_yepapi_into_for_agent(registry, workspace_root, api_key_override, None).await
}

/// Agent OS variant — Coding agents are deny-by-default; Research/SEO opt in via manifest.
pub async fn register_yepapi_into_for_agent(
    registry: &mut ToolRegistry,
    workspace_root: &Path,
    api_key_override: Option<String>,
    agent_kind: Option<&str>,
) -> Arc<ProviderRegistry> {
    let providers = Arc::new(ProviderRegistry::with_workspace(workspace_root));
    let _ = ensure_manifest(workspace_root);
    if let Err(error) = install_into_registry(&providers, workspace_root) {
        eprintln!("[orca-yepapi] install skipped: {error}");
        return providers;
    }

    if let Some(key) = api_key_override.filter(|k| !k.is_empty()).or_else(crate::resolve_api_key) {
        let mut values = serde_json::Map::new();
        values.insert("api_key".into(), json!(key));
        if let Err(error) = providers.configure(YEPAPI_ID, ProviderConfig { values }).await {
            eprintln!("[orca-yepapi] configure skipped: {error}");
        }
    }

    let manifest = load_manifest(workspace_root, YEPAPI_ID);
    if !manifest.enabled {
        return providers;
    }

    match providers.connect(YEPAPI_ID).await {
        Ok(health) if health.ok => {
            let _ = providers.enable(YEPAPI_ID);
            let _ = register_active_provider_tools_for_agent(registry, &providers, agent_kind).await;
        }
        Ok(health) => {
            eprintln!(
                "[orca-yepapi] health not ok: {}",
                health.message.unwrap_or_default()
            );
        }
        Err(error) => eprintln!("[orca-yepapi] connect skipped: {error}"),
    }
    providers
}
