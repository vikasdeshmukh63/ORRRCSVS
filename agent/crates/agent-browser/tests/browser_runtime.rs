//! Phase 6 browser runtime integration tests.

use std::sync::Arc;

use agent_browser::{
    BrowserAction, BrowserError, BrowserService, BrowserSessionConfig, MockBrowserEngine,
    ProfileKind, browser_tool_contracts, scrub_text,
};

#[tokio::test]
async fn multi_tab_navigate_snapshot_and_type() {
    let service = BrowserService::new(Arc::new(MockBrowserEngine::new()));
    let config = BrowserSessionConfig::default();
    let session = service.start_session(config.clone()).await.unwrap();

    let nav = service
        .run_action(
            &session.session_id,
            &config,
            BrowserAction::Navigate {
                url: "https://docs.example.test/guide".into(),
            },
            false,
        )
        .await
        .unwrap();
    assert!(nav.ok);
    let snap = nav.snapshot.unwrap();
    assert!(snap.url.contains("docs.example.test"));
    assert!(!snap.nodes.is_empty());

    let typed = service
        .run_action(
            &session.session_id,
            &config,
            BrowserAction::Type {
                ref_id: "e2".into(),
                text: "playwright refs".into(),
                submit: false,
            },
            false,
        )
        .await
        .unwrap();
    assert!(typed.ok);

    service
        .run_action(
            &session.session_id,
            &config,
            BrowserAction::NewTab {
                url: Some("https://example.test/other".into()),
            },
            false,
        )
        .await
        .unwrap();
    let tabs = service.list_tabs(&session.session_id).await.unwrap();
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs.iter().filter(|t| t.active).count(), 1);
}

#[tokio::test]
async fn sensitive_checkout_click_requires_confirmation() {
    let service = BrowserService::new(Arc::new(MockBrowserEngine::new()));
    let config = BrowserSessionConfig::default().with_sensitive_confirmation(true);
    let session = service.start_session(config.clone()).await.unwrap();

    service
        .run_action(
            &session.session_id,
            &config,
            BrowserAction::Navigate {
                url: "https://shop.example.test/checkout".into(),
            },
            false,
        )
        .await
        .unwrap();

    let err = service
        .run_action(
            &session.session_id,
            &config,
            BrowserAction::Click {
                ref_id: "e3".into(),
            },
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, BrowserError::NeedsConfirmation { .. }));

    let ok = service
        .run_action(
            &session.session_id,
            &config,
            BrowserAction::Click {
                ref_id: "e3".into(),
            },
            true,
        )
        .await
        .unwrap();
    assert!(ok.ok);
}

#[tokio::test]
async fn console_and_tool_output_never_leak_cookies() {
    let service = BrowserService::new(Arc::new(MockBrowserEngine::new()));
    let config = BrowserSessionConfig {
        profile: ProfileKind::Isolated,
        scrub_secrets: true,
        ..BrowserSessionConfig::default()
    };
    let session = service.start_session(config.clone()).await.unwrap();
    let snap = service.snapshot(&session.session_id).await.unwrap();
    let joined = snap
        .console
        .iter()
        .map(|c| c.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!joined.contains("secret-value"));
    assert!(joined.contains("REDACTED") || scrub_text("cookie=session=secret-value").contains("REDACTED"));
}

#[test]
fn browser_tool_contracts_are_registered() {
    let contracts = browser_tool_contracts();
    assert!(contracts.iter().any(|c| c.tool_id == "browser.navigate"));
    assert!(contracts.iter().any(|c| c.tool_id == "browser.click"));
    assert!(
        contracts
            .iter()
            .any(|c| c.tool_id == "browser.click" && c.retry.max_retries == 0)
    );
}
