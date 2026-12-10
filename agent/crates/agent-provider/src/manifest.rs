use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::types::{ProviderId, ProviderLifecycle, ProviderResult};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpendingLimits {
    #[serde(default)]
    pub per_call: Option<f64>,
    #[serde(default)]
    pub per_task: Option<f64>,
    #[serde(default)]
    pub daily: Option<f64>,
    #[serde(default)]
    pub monthly: Option<f64>,
    #[serde(default)]
    pub per_provider: Option<f64>,
    /// LOW | MEDIUM | STRICT | CUSTOM
    #[serde(default = "default_policy")]
    pub policy: String,
}

fn default_policy() -> String {
    "strict".into()
}

impl Default for SpendingLimits {
    fn default() -> Self {
        Self {
            per_call: Some(1.0),
            per_task: Some(10.0),
            daily: Some(25.0),
            monthly: Some(100.0),
            per_provider: Some(100.0),
            policy: default_policy(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderManifest {
    pub provider_id: ProviderId,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub enabled: bool,
    /// `mcp` | `http`
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default)]
    pub tools_enabled: Vec<String>,
    /// deny | allow — default deny until tools are opted in
    #[serde(default = "default_perm")]
    pub default_permission: String,
    /// Agent OS kinds allowed to receive tools when provider is enabled.
    /// Empty = IDE chat only (no Agent OS contribution). Coding is deny-by-default.
    /// Research/SEO presets opt in via `["research", "seo"]`.
    #[serde(default = "default_agent_kinds")]
    pub allowed_agent_kinds: Vec<String>,
    #[serde(default)]
    pub spending_limits: SpendingLimits,
    #[serde(default)]
    pub lifecycle: ProviderLifecycle,
    #[serde(default)]
    pub config: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub delete_credentials_on_uninstall: bool,
}

fn default_transport() -> String {
    "mcp".into()
}

fn default_perm() -> String {
    "deny".into()
}

fn default_agent_kinds() -> Vec<String> {
    vec!["research".into(), "seo".into()]
}

impl ProviderManifest {
    pub fn disabled(provider_id: impl Into<ProviderId>) -> Self {
        Self {
            provider_id: provider_id.into(),
            installed: false,
            enabled: false,
            transport: default_transport(),
            tools_enabled: Vec::new(),
            default_permission: default_perm(),
            allowed_agent_kinds: default_agent_kinds(),
            spending_limits: SpendingLimits::default(),
            lifecycle: ProviderLifecycle::Uninstalled,
            config: BTreeMap::new(),
            delete_credentials_on_uninstall: false,
        }
    }

    /// Whether an Agent OS agent kind may receive this provider's tools.
    pub fn allows_agent_kind(&self, kind: &str) -> bool {
        let kind = kind.to_ascii_lowercase();
        if kind == "coding" || kind == "code" {
            return self
                .allowed_agent_kinds
                .iter()
                .any(|k| k.eq_ignore_ascii_case("coding") || k.eq_ignore_ascii_case("code"));
        }
        self.allowed_agent_kinds
            .iter()
            .any(|k| k.eq_ignore_ascii_case(&kind) || k == "*")
    }

    pub fn path_for(workspace_root: &Path, provider_id: &str) -> PathBuf {
        workspace_root
            .join(".orca")
            .join("providers")
            .join(provider_id)
            .join("manifest.json")
    }
}

pub fn load_manifest(workspace_root: &Path, provider_id: &str) -> ProviderManifest {
    let path = ProviderManifest::path_for(workspace_root, provider_id);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| ProviderManifest::disabled(provider_id)),
        Err(_) => ProviderManifest::disabled(provider_id),
    }
}

pub fn save_manifest(workspace_root: &Path, manifest: &ProviderManifest) -> ProviderResult<()> {
    let path = ProviderManifest::path_for(workspace_root, &manifest.provider_id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(manifest)?;
    std::fs::write(path, text)?;
    Ok(())
}
