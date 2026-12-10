//! Isolated YepAPI provider. AgentLoop / agent-core never import this crate.
//!
//! Transport: MCP-first (`npx -y @yepapi/mcp@PINNED`) with HTTP REST fallback.
//! Never expose both transports' tools at once.

#![forbid(unsafe_code)]

mod bootstrap;
mod catalog;
mod cost;
mod http;
mod mcp;
mod provider;

pub use bootstrap::{register_yepapi_into, register_yepapi_into_for_agent};
pub use catalog::{TOOL_SEO_KEYWORDS, category_for};
pub use cost::{estimate_tool_cost_usd, map_yepapi_error};
pub use provider::{YEPAPI_ID, YEPAPI_PINNED_MCP, YepApiProvider, resolve_api_key};

use std::path::Path;
use std::sync::Arc;

use agent_provider::{ProviderManifest, ProviderRegistry, load_manifest, save_manifest};

/// Install (register) YepAPI into a workspace registry if the manifest allows, or always register
/// the implementation so UI can configure it. Tools are contributed only when enabled+connected.
pub fn install_into_registry(
    registry: &ProviderRegistry,
    workspace_root: &Path,
) -> agent_provider::ProviderResult<Arc<YepApiProvider>> {
    let mut manifest = load_manifest(workspace_root, YEPAPI_ID);
    if !manifest.installed {
        manifest.installed = true;
        manifest.lifecycle = agent_provider::ProviderLifecycle::Installed;
        // Default: disabled until key configured — never auto-run paid tools.
        manifest.enabled = false;
        if manifest.tools_enabled.is_empty() {
            manifest.tools_enabled = vec![TOOL_SEO_KEYWORDS.to_owned()];
        }
        save_manifest(workspace_root, &manifest)?;
    }
    let provider = Arc::new(YepApiProvider::new(workspace_root, manifest.clone()));
    registry.register(provider.clone())?;
    Ok(provider)
}

/// Ensure a default disabled manifest exists on disk (idempotent).
pub fn ensure_manifest(workspace_root: &Path) -> agent_provider::ProviderResult<ProviderManifest> {
    let path = ProviderManifest::path_for(workspace_root, YEPAPI_ID);
    if path.is_file() {
        return Ok(load_manifest(workspace_root, YEPAPI_ID));
    }
    let mut manifest = ProviderManifest::disabled(YEPAPI_ID);
    manifest.installed = true;
    manifest.lifecycle = agent_provider::ProviderLifecycle::Installed;
    manifest.tools_enabled = vec![TOOL_SEO_KEYWORDS.to_owned()];
    save_manifest(workspace_root, &manifest)?;
    Ok(manifest)
}
