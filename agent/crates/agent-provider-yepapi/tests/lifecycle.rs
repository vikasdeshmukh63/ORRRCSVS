//! YepAPI provider lifecycle: disable removes tools; uninstall cleans runtime; core stays free.

use agent_provider::{ProviderLifecycle, load_manifest, save_manifest};
use agent_provider_yepapi::{YEPAPI_ID, ensure_manifest, install_into_registry};

#[test]
fn ensure_manifest_defaults_disabled() {
    let root = std::env::temp_dir().join(format!("orca-yep-manifest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let m = ensure_manifest(&root).unwrap();
    assert!(m.installed);
    assert!(!m.enabled);
    assert_eq!(m.provider_id, YEPAPI_ID);
    assert!(m.tools_enabled.iter().any(|t| t.contains("seo") || t.contains("keywords")));

    // Idempotent
    let m2 = ensure_manifest(&root).unwrap();
    assert_eq!(m2.enabled, m.enabled);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn disable_and_uninstall_leave_usage_path() {
    let root = std::env::temp_dir().join(format!("orca-yep-life-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let providers = agent_provider::ProviderRegistry::with_workspace(&root);
    let _ = install_into_registry(&providers, &root).unwrap();

    let mut manifest = load_manifest(&root, YEPAPI_ID);
    manifest.enabled = true;
    manifest.lifecycle = ProviderLifecycle::Configured;
    save_manifest(&root, &manifest).unwrap();
    providers.enable(YEPAPI_ID).unwrap();

    providers.disable(YEPAPI_ID).unwrap();
    let after = providers.get(YEPAPI_ID).unwrap();
    assert!(!after.should_contribute_tools());

    // Usage ledger path retained under .orca/providers/yepapi/
    let usage = root
        .join(".orca")
        .join("providers")
        .join(YEPAPI_ID)
        .join("usage.jsonl");
    assert!(usage.is_file() || usage.parent().is_some_and(|p| p.is_dir()));

    let _ = providers.uninstall(YEPAPI_ID, false).unwrap();
    assert!(providers.get(YEPAPI_ID).is_none());
    let disk = load_manifest(&root, YEPAPI_ID);
    assert!(!disk.installed);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn estimate_seo_keywords_known() {
    let cost = agent_provider_yepapi::estimate_tool_cost_usd("seo_keywords");
    assert!(cost > 0.0);
}
