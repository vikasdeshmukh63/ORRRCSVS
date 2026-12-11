//! Live YepAPI E2E — ignored by default. Set `YEP_API_KEY` and run with `--ignored`.

use agent_provider::{ProviderConfig, ProviderRegistry};
use agent_provider_yepapi::{YEPAPI_ID, TOOL_SEO_KEYWORDS, ensure_manifest, install_into_registry};
use serde_json::json;

#[tokio::test]
#[ignore = "requires YEP_API_KEY and network; never commit keys"]
async fn live_balance_and_seo_keywords_health() {
    let key = std::env::var("YEP_API_KEY").expect("YEP_API_KEY for live test");
    assert!(!key.is_empty());

    let root = std::env::temp_dir().join(format!("orca-yep-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let _ = ensure_manifest(&root).unwrap();
    let mut manifest = agent_provider::load_manifest(&root, YEPAPI_ID);
    manifest.enabled = true;
    manifest.tools_enabled = vec![TOOL_SEO_KEYWORDS.to_owned(), "seo_keywords".into()];
    agent_provider::save_manifest(&root, &manifest).unwrap();

    let providers = ProviderRegistry::with_workspace(&root);
    install_into_registry(&providers, &root).unwrap();

    let mut values = serde_json::Map::new();
    values.insert("api_key".into(), json!(key));
    providers
        .configure(YEPAPI_ID, ProviderConfig { values })
        .await
        .expect("configure");

    let health = providers.health(YEPAPI_ID).await.expect("health");
    assert!(health.ok, "{:?}", health.message);
    assert!(health.balance_usd.is_some());

    let _ = std::fs::remove_dir_all(&root);
}
