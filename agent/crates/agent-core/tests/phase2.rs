use std::sync::Arc;

use agent_core::{
    AgentLoop, AgentMode, ContextAssembler, LoopConfig, MockProvider, PathPolicy, ProtectedAction, Session, ThreadStore, ToolRegistry,
};

#[tokio::test]
async fn search_finds_workspace_text() {
    let dir = std::env::temp_dir().join(format!("agent-core-search-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("note.md"), "unique_token_xyz hello").unwrap();

    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), LoopConfig::new(&dir));
    let outcome = loop_
        .run_once(r#"CALL search {"pattern":"unique_token_xyz","glob":".md"}"#)
        .await
        .expect("loop");
    let tool = outcome.messages.iter().find(|message| message.role == agent_core::Role::Tool).expect("tool");
    assert!(tool.plain_text().contains("unique_token_xyz"), "{}", tool.plain_text());
    assert!(tool.plain_text().contains("note.md"), "{}", tool.plain_text());
}

#[tokio::test]
async fn protected_path_warns_on_write() {
    let dir = std::env::temp_dir().join(format!("agent-core-policy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("native")).unwrap();

    let mut config = LoopConfig::new(&dir);
    config.path_policy = PathPolicy::default();
    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), config);
    let outcome = loop_
        .run_once(r#"CALL apply_patch {"path":"native/x.rs","contents":"fn main(){}"}"#)
        .await
        .expect("loop");
    let tool = outcome.messages.iter().find(|message| message.role == agent_core::Role::Tool).expect("tool");
    assert!(tool.plain_text().contains("warning"), "{}", tool.plain_text());
    assert!(dir.join("native/x.rs").is_file());
}

#[tokio::test]
async fn protected_path_can_block() {
    let dir = std::env::temp_dir().join(format!("agent-core-block-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("port")).unwrap();

    let mut config = LoopConfig::new(&dir);
    config.path_policy = PathPolicy { on_write: ProtectedAction::Block, ..PathPolicy::default() };
    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), config);
    let outcome = loop_
        .run_once(r#"CALL apply_patch {"path":"port/ledger.md","contents":"nope"}"#)
        .await
        .expect("loop");
    let tool = outcome.messages.iter().find(|message| message.role == agent_core::Role::Tool).expect("tool");
    assert!(tool.plain_text().contains("protected") || tool.plain_text().contains("soft-fork"), "{}", tool.plain_text());
    assert!(!dir.join("port/ledger.md").is_file());
}

#[tokio::test]
async fn session_persists_to_disk() {
    let dir = std::env::temp_dir().join(format!("agent-core-sess-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let store = ThreadStore::with_disk(&dir);
    let mut session = Session::new(AgentMode::Ask, "mock");
    session.push(agent_core::Message::text(agent_core::Role::User, "hi"));
    let id = store.insert(session).await.expect("insert");

    let reloaded = ThreadStore::with_disk(&dir);
    let got = reloaded.get(&id).await.expect("load");
    assert_eq!(got.messages.len(), 1);
    assert_eq!(got.plain_user(), "hi");
}

trait SessionExt {
    fn plain_user(&self) -> String;
}

impl SessionExt for Session {
    fn plain_user(&self) -> String {
        self.messages.first().map(|message| message.plain_text()).unwrap_or_default()
    }
}

#[tokio::test]
async fn context_assembler_loads_agents_md() {
    let dir = std::env::temp_dir().join(format!("agent-core-ctx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("AGENTS.md"), "prefer agent/ overlay").unwrap();

    let assembled = ContextAssembler::new(&dir, 2_000).assemble().await.expect("assemble");
    assert!(assembled.system.contains("prefer agent/ overlay"));
    assert!(!assembled.sources.is_empty());
}

#[tokio::test]
async fn graphify_query_errors_without_graph() {
    let dir = std::env::temp_dir().join(format!("agent-core-gf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), LoopConfig::new(&dir));
    let outcome = loop_
        .run_once(r#"CALL graphify_query {"question":"what is AgentLoop?"}"#)
        .await
        .expect("loop");
    let tool = outcome.messages.iter().find(|message| message.role == agent_core::Role::Tool).expect("tool");
    assert!(tool.plain_text().contains("graphify-out"), "{}", tool.plain_text());
}
