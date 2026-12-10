use std::sync::Arc;
use std::time::Duration;

use agent_core::{
    AgentEvent, AgentLoop, AgentMode, AgentResult, ChatRequest, ContentPart, LoopConfig, Message, MockProvider, Provider, ProviderStream, Role, Tool, ToolContext, ToolError,
    ToolOutcome, ToolRegistry,
};
use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use serde_json::{json, Value};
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
    config.set_mode(AgentMode::Ask);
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

/// Provider that parks before yielding any stream item — Stop must not wait forever.
struct SlowStreamProvider;

#[async_trait]
impl Provider for SlowStreamProvider {
    async fn complete(&self, _request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        Ok(Box::pin(stream::once(async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let message = Message {
                role: Role::Assistant,
                content: vec![ContentPart::Text { text: "late".into() }],
                tool_calls: None,
                tool_call_id: None,
                name: None,
            };
            Ok(ProviderStream::Finished(message))
        })))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_aborts_blocked_provider_stream() {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (events_tx, _events_rx) = broadcast::channel(16);
    let loop_ = AgentLoop::new(Arc::new(SlowStreamProvider), ToolRegistry::mvp(), LoopConfig::new(std::env::temp_dir()));
    let run = tokio::spawn(async move {
        loop_
            .run(vec![Message::text(Role::User, "hi")], cancel_rx, events_tx)
            .await
            .expect("cancelled")
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel_tx.send(true).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("cancel should finish promptly")
        .expect("join");
    assert!(outcome.cancelled);
}

/// Tool that sleeps until cancelled / timed out.
struct SleepTool;

#[async_trait]
impl Tool for SleepTool {
    fn name(&self) -> &str {
        "sleep_tool"
    }

    fn description(&self) -> &str {
        "sleeps"
    }

    fn parameters_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    async fn call(&self, _arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(ToolOutcome::ok("awake"))
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

struct CallThenTextProvider;

#[async_trait]
impl Provider for CallThenTextProvider {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        let after_tools = request.messages.iter().any(|m| m.role == Role::Tool);
        let message = if after_tools {
            Message {
                role: Role::Assistant,
                content: vec![ContentPart::Text { text: "done".into() }],
                tool_calls: None,
                tool_call_id: None,
                name: None,
            }
        } else {
            Message {
                role: Role::Assistant,
                content: vec![ContentPart::Text { text: "calling".into() }],
                tool_calls: Some(vec![agent_core::ToolCall {
                    id: "c1".into(),
                    name: "sleep_tool".into(),
                    arguments: json!({}),
                }]),
                tool_call_id: None,
                name: None,
            }
        };
        Ok(Box::pin(stream::iter(vec![Ok(ProviderStream::Finished(message))])))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_aborts_in_flight_tool() {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (events_tx, _events_rx) = broadcast::channel(16);
    let mut tools = ToolRegistry::mvp();
    tools.register(Arc::new(SleepTool));
    let loop_ = AgentLoop::new(Arc::new(CallThenTextProvider), tools, LoopConfig::new(std::env::temp_dir()));
    let run = tokio::spawn(async move {
        loop_
            .run(vec![Message::text(Role::User, "hi")], cancel_rx, events_tx)
            .await
            .expect("cancelled")
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    cancel_tx.send(true).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("tool cancel should finish promptly")
        .expect("join");
    assert!(outcome.cancelled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_cancel_sender_stops_blocked_stream() {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (events_tx, _events_rx) = broadcast::channel(16);
    let loop_ = AgentLoop::new(Arc::new(SlowStreamProvider), ToolRegistry::mvp(), LoopConfig::new(std::env::temp_dir()));
    let run = tokio::spawn(async move {
        loop_
            .run(vec![Message::text(Role::User, "hi")], cancel_rx, events_tx)
            .await
            .expect("cancelled")
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(cancel_tx);
    let outcome = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("sender drop should cancel")
        .expect("join");
    assert!(outcome.cancelled);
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

/// Keeps requesting tools so the step budget is the only exit.
struct EndlessToolProvider;

#[async_trait]
impl Provider for EndlessToolProvider {
    async fn complete(&self, _request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        let message = Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: "again".into() }],
            tool_calls: Some(vec![agent_core::ToolCall {
                id: "c1".into(),
                name: "echo".into(),
                arguments: json!({ "input": "x" }),
            }]),
            tool_call_id: None,
            name: None,
        };
        Ok(Box::pin(stream::iter(vec![Ok(ProviderStream::Finished(message))])))
    }
}

#[tokio::test]
async fn step_budget_soft_completes_instead_of_failing() {
    let dir = std::env::temp_dir().join(format!("agent-core-budget-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let mut config = LoopConfig::new(&dir);
    config.max_steps = 2;
    config.verify_edits = false;
    let (events_tx, mut events_rx) = broadcast::channel(32);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let loop_ = AgentLoop::new(Arc::new(EndlessToolProvider), ToolRegistry::mvp(), config);
    let outcome = loop_
        .run(vec![Message::text(Role::User, "keep going")], cancel_rx, events_tx)
        .await
        .expect("soft budget should return Ok");
    assert!(!outcome.cancelled);
    assert_eq!(outcome.steps, 2);
    let mut noticed = false;
    while let Ok(event) = events_rx.try_recv() {
        if let AgentEvent::Notice { text } = event {
            if text.contains("step budget") {
                noticed = true;
            }
        }
    }
    assert!(noticed, "expected a step-budget notice");
}
