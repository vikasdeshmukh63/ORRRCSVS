//! Disable / uninstall cleanup — provider registry must leave core OS intact.

use std::sync::Arc;

use agent_core::Tool;
use agent_provider::{
    ProviderConfig, ProviderLifecycle, ProviderManifest, ProviderRegistry, ToolCatalogEntry,
    ToolProvider, load_manifest, save_manifest,
};
use async_trait::async_trait;

struct FakeProvider {
    id: String,
}

#[async_trait]
impl ToolProvider for FakeProvider {
    fn id(&self) -> &str {
        &self.id
    }
    fn name(&self) -> &str {
        "Fake"
    }
    fn version(&self) -> &str {
        "0.0.1"
    }
    async fn initialize(&self, _config: ProviderConfig) -> agent_provider::ProviderResult<()> {
        Ok(())
    }
    async fn discover_tools(&self) -> agent_provider::ProviderResult<Vec<Arc<dyn Tool>>> {
        Ok(Vec::new())
    }
    async fn catalog(&self) -> agent_provider::ProviderResult<Vec<ToolCatalogEntry>> {
        Ok(Vec::new())
    }
    async fn health_check(&self) -> agent_provider::ProviderResult<agent_provider::ProviderHealth> {
        Ok(agent_provider::ProviderHealth {
            provider_id: self.id.clone(),
            ok: true,
            status: ProviderLifecycle::Connected,
            message: None,
            balance_usd: Some(1.0),
        })
    }
    async fn shutdown(&self) -> agent_provider::ProviderResult<()> {
        Ok(())
    }
}

#[tokio::test]
async fn disable_stops_contribution_uninstall_removes_entry() {
    let root = std::env::temp_dir().join(format!("orca-provider-life-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let mut manifest = ProviderManifest::disabled("fake");
    manifest.installed = true;
    manifest.enabled = true;
    manifest.lifecycle = ProviderLifecycle::Configured;
    manifest.tools_enabled = vec!["t1".into()];
    save_manifest(&root, &manifest).unwrap();

    let registry = ProviderRegistry::with_workspace(&root);
    registry
        .register(Arc::new(FakeProvider {
            id: "fake".into(),
        }))
        .unwrap();

    registry.enable("fake").unwrap();
    let entry = registry.get("fake").unwrap();
    assert!(entry.manifest.enabled);

    registry.disable("fake").unwrap();
    let entry = registry.get("fake").unwrap();
    assert!(!entry.manifest.enabled);
    assert_eq!(entry.lifecycle, ProviderLifecycle::Disabled);
    assert!(!entry.should_contribute_tools());

    let wipe = registry.uninstall("fake", true).unwrap();
    assert!(wipe);
    assert!(registry.get("fake").is_none());
    let disk = load_manifest(&root, "fake");
    assert!(!disk.installed);
    assert_eq!(disk.lifecycle, ProviderLifecycle::Uninstalled);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn coding_agent_deny_by_default() {
    let m = ProviderManifest::disabled("yepapi");
    assert!(!m.allows_agent_kind("coding"));
    assert!(m.allows_agent_kind("research"));
    assert!(m.allows_agent_kind("seo"));
}
