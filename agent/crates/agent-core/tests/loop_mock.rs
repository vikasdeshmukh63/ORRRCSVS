use std::sync::Arc;

use agent_core::{AgentEvent, AgentLoop, AgentMode, LoopConfig, MockProvider, ToolRegistry};
use tokio::sync::{broadcast, watch};

#[tokio::test]
async fn mock_provider_replies_without_tools() {
    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), LoopConfig::new(std::env::temp_dir()));
    let outcome = loop_.run_once("hello").await.expect("loop");
    assert!(!outcome.cancelled);
    assert_eq!(outcome.steps, 1);
    let last = outcome.messages.last().expect("assistant");
    assert!(last.plain_text().contains("hello"));
    assert!(last.tool_calls.as_ref().map_or(true, |calls| calls.is_empty()));
}

#[tokio::test]
async fn mock_provider_runs_echo_tool() {
    let dir = std::env::temp_dir().join(format!("agent-core-echo-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), LoopConfig::new(&dir));
    let outcome = loop_.run_once(r#"CALL echo {"input":"ping"}"#).await.expect("loop");
    assert!(outcome.steps >= 2, "tool call then final reply");
    let tool = outcome.messages.iter().find(|message| message.role == agent_core::Role::Tool).expect("tool result");
    assert_eq!(tool.plain_text(), "ping");
}

#[tokio::test]
async fn ask_mode_blocks_apply_patch() {
    let dir = std::env::temp_dir().join(format!("agent-core-ask-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let mut config = LoopConfig::new(&dir);
    config.mode = AgentMode::Ask;
    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), config);
    let outcome = loop_.run_once(r#"CALL apply_patch {"path":"x.txt","contents":"no"}"#).await.expect("loop");
    let tool = outcome.messages.iter().find(|message| message.role == agent_core::Role::Tool).expect("tool result");
    assert!(tool.plain_text().contains("not allowed"));
}

#[tokio::test]
async fn read_file_and_apply_patch_round_trip() {
    let dir = std::env::temp_dir().join(format!("agent-core-io-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "one").unwrap();

    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), LoopConfig::new(&dir));
    let write = loop_.run_once(r#"CALL apply_patch {"path":"a.txt","contents":"two"}"#).await.expect("write");
    assert!(write.messages.iter().any(|message| message.role == agent_core::Role::Tool && !message.plain_text().contains("error")));

    let read = loop_.run_once(r#"CALL read_file {"path":"a.txt"}"#).await.expect("read");
    let tool = read.messages.iter().find(|message| message.role == agent_core::Role::Tool).expect("tool");
    // File text reaches the model inside an untrusted-content envelope.
    assert_eq!(tool.plain_text(), "<untrusted_content source=\"read_file\">\ntwo\n</untrusted_content>");
}

#[tokio::test]
async fn cancel_stops_the_loop() {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (events_tx, mut events_rx) = broadcast::channel(16);
    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), LoopConfig::new(std::env::temp_dir()));
    cancel_tx.send(true).unwrap();
    let outcome = loop_
        .run(vec![agent_core::Message::text(agent_core::Role::User, "hi")], cancel_rx, events_tx)
        .await
        .expect("cancelled");
    assert!(outcome.cancelled);
    let _ = events_rx.try_recv();
    let _ = AgentEvent::Done { outcome };
}

#[tokio::test]
async fn terminal_requires_approval() {
    let dir = std::env::temp_dir().join(format!("agent-core-term-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = LoopConfig::new(&dir);
    config.terminal_approved = false;
    let loop_ = AgentLoop::new(Arc::new(MockProvider::default()), ToolRegistry::mvp(), config);
    let outcome = loop_.run_once(r#"CALL run_terminal {"command":"echo hi"}"#).await.expect("loop");
    let tool = outcome.messages.iter().find(|message| message.role == agent_core::Role::Tool).expect("tool");
    assert!(tool.plain_text().contains("approval"));
}
