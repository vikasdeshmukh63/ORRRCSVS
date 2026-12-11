use std::sync::Arc;

use agent_core::{
    AgentLoop, ChangeTracker, CheckpointStore, ContextAssembler, LoopConfig, MockProvider, ToolRegistry, TurnHints,
    WorkspaceIndex,
};

#[test]
fn change_tracker_per_hunk_accept_and_revert_on_disk() {
    let dir = std::env::temp_dir().join(format!("orca-p4-hunks-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let original: String = (1..=25).map(|i| format!("fn f{i}() {{}}\n")).collect();
    let modified = original
        .replace("fn f2() {}\n", "fn f2_updated() {}\n")
        .replace("fn f23() {}\n", "fn f23_updated() {}\n");
    std::fs::write(dir.join("src/lib.rs"), &modified).unwrap();

    let tracker = ChangeTracker::new();
    tracker.record("src/lib.rs", Some(original), Some(modified));
    assert_eq!(tracker.hunks("src/lib.rs").len(), 2);

    // Revert ONLY hunk 0 (f2_updated -> f2) on disk while keeping hunk 1 (f23_updated)!
    let remaining = tracker.revert_hunk(&dir, "src/lib.rs", 0).unwrap();
    assert!(remaining.is_some());
    let on_disk = std::fs::read_to_string(dir.join("src/lib.rs")).unwrap();
    assert!(on_disk.contains("fn f2() {}\n"));
    assert!(on_disk.contains("fn f23_updated() {}\n"));
    assert_eq!(tracker.hunks("src/lib.rs").len(), 1);

    // Accept the remaining hunk 0 -> tracker becomes empty!
    let after_accept = tracker.accept_hunk("src/lib.rs", 0).unwrap();
    assert!(after_accept.is_none());
    assert!(tracker.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn wave_checkpoint_seals_and_protects_post_wave_manual_edits() {
    let dir = std::env::temp_dir().join(format!("orca-p4-wave-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/app.rs"), "pub const V: u32 = 1;\n").unwrap();

    let mut cfg = LoopConfig::new(&dir);
    cfg.auto_checkpoint = true;
    let agent = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), cfg);

    agent
        .run_once(r#"CALL write_file {"path":"src/app.rs","contents":"pub const V: u32 = 2;\n"}"#)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("src/app.rs")).unwrap(), "pub const V: u32 = 2;\n");

    let store = CheckpointStore::in_workspace(&dir);
    let list = store.list().await.unwrap();
    let wave = list.iter().find(|m| m.label.starts_with("Wave:")).expect("wave checkpoint created");
    assert!(wave.post_hashes.contains_key("src/app.rs"));

    // Simulate user editing the file manually after the agent wave finished.
    std::fs::write(dir.join("src/app.rs"), "pub const V: u32 = 999;\n").unwrap();

    // Non-forced restore refuses to clobber manual user edits!
    let refused = store.restore_checked(&wave.id, false).await;
    assert!(refused.is_err());
    assert_eq!(std::fs::read_to_string(dir.join("src/app.rs")).unwrap(), "pub const V: u32 = 999;\n");

    // Forced restore rewinds cleanly to pre-wave V = 1!
    store.restore_checked(&wave.id, true).await.unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("src/app.rs")).unwrap(), "pub const V: u32 = 1;\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn context_assembler_filters_glob_scoped_mdc_rules_and_injects_diagnostics() {
    let dir = std::env::temp_dir().join(format!("orca-p4-ctx-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join(".cursor/rules")).unwrap();
    std::fs::write(
        dir.join(".cursor/rules/react.mdc"),
        "---\nglobs: **/*.tsx\nalwaysApply: false\n---\nUse functional React hooks.",
    )
    .unwrap();
    std::fs::write(
        dir.join(".cursor/rules/core.mdc"),
        "---\nalwaysApply: true\n---\nNever commit API keys.",
    )
    .unwrap();

    let assembler = ContextAssembler::new(&dir, 4_000);
    let mut rust_hints = TurnHints::default();
    rust_hints.active_file = Some("src/main.rs".into());
    rust_hints.diagnostics_summary = Some("- [ERROR] src/main.rs:10: mismatched types".into());

    let rust_ctx = assembler.assemble_with_hints(&rust_hints).await.unwrap();
    assert!(rust_ctx.system.contains("Never commit API keys."));
    assert!(!rust_ctx.system.contains("Use functional React hooks."));
    assert!(rust_ctx.system.contains("Active IDE Diagnostics"));

    let mut tsx_hints = TurnHints::default();
    tsx_hints.active_file = Some("web/App.tsx".into());
    let tsx_ctx = assembler.assemble_with_hints(&tsx_hints).await.unwrap();
    assert!(tsx_ctx.system.contains("Use functional React hooks."));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn indexer_boosts_graphify_connected_neighbors() {
    let dir = std::env::temp_dir().join(format!("orca-p4-graph-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join("graphify-out")).unwrap();
    std::fs::write(dir.join("src/router.rs"), "pub fn dispatch_route() { handle_auth(); }\n").unwrap();
    std::fs::write(dir.join("src/unrelated.rs"), "pub fn dispatch_route() { log_event(); }\n").unwrap();
    std::fs::write(
        dir.join("graphify-out/graph.json"),
        r#"{
            "nodes": [
                {"id": "n1", "label": "AuthMiddleware", "source_file": "src/auth.rs"},
                {"id": "n2", "label": "Router", "source_file": "src/router.rs"}
            ],
            "links": [
                {"source": "n1", "target": "n2"}
            ]
        }"#,
    )
    .unwrap();

    let idx = WorkspaceIndex::load_or_update(&dir, std::slice::from_ref(&dir), false);
    let hits = idx.search(&dir, "dispatch route authmiddleware", &[], 5);
    assert!(!hits.is_empty());
    assert!(hits[0].starts_with("src/router.rs:"), "{hits:?}");

    let _ = std::fs::remove_dir_all(&dir);
}
