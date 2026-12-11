use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agent_core::{
    AgentEvent, AgentLoop, AgentRunState, LoopConfig, Message, OpenAiCompatibleProvider, PauseController, Role,
    ToolRegistry, TraceStore,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};

#[tokio::test]
async fn sse_streaming_provider_and_self_healing_verification_gate() {
    let workspace = std::env::temp_dir().join(format!("orca-phase3-it-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&workspace).unwrap();

    // Local TCP HTTP SSE mock server:
    // Request 1: streams fragmented tool_call `write_file` writing broken JSON `config.json`
    // Request 2: receives tool result, replies "Done" -> triggers Verification Gate (Reviewing) which catches broken JSON!
    // Request 3: receives verification feedback prompt, streams `write_file` with valid JSON
    // Request 4: replies "Fixed and verified!" -> Verification Gate passes -> Completed!
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let req_counter = Arc::new(AtomicUsize::new(0));
    let server_counter = req_counter.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let step = server_counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16384];
                let _ = socket.read(&mut buf).await;
                let sse_body = match step {
                    0 => concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Writing \"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"config...\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"config.json\\\",\"}}]}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"contents\\\":\\\"{ broken \\\"}\"}}]}}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    1 => concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"All set.\"}}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    2 => concat!(
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c2\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"config.json\\\",\\\"contents\\\":\\\"{\\\\\\\"ok\\\\\\\":true}\\\"}\"}}]}}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    _ => concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Fixed and verified!\"}}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                };
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    sse_body.len()
                );
                let _ = socket.write_all(headers.as_bytes()).await;
                for chunk in sse_body.as_bytes().chunks(23) {
                    let _ = socket.write_all(chunk).await;
                    let _ = socket.flush().await;
                }
            });
        }
    });

    let provider = Arc::new(OpenAiCompatibleProvider::new(
        format!("http://{addr}/v1"),
        "gpt-4o-mini",
        Some("test-key".into()),
    ));
    let mut cfg = LoopConfig::new(&workspace);
    cfg.model = "gpt-4o-mini".into();
    cfg.record_traces = true;
    let exec_id = cfg.execution_id;

    let agent = AgentLoop::new(provider, ToolRegistry::mvp(), cfg);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (events_tx, mut events_rx) = broadcast::channel(128);

    let outcome = agent
        .run(vec![Message::text(Role::User, "Create config.json")], cancel_rx, events_tx)
        .await
        .unwrap();

    assert!(!outcome.cancelled);
    assert_eq!(req_counter.load(Ordering::SeqCst), 4);
    let final_json = std::fs::read_to_string(workspace.join("config.json")).unwrap();
    assert_eq!(final_json, "{\"ok\":true}");

    let mut states = Vec::new();
    let mut saw_metrics_cost = false;
    while let Ok(ev) = events_rx.try_recv() {
        match ev {
            AgentEvent::StateChanged { state, .. } => states.push(state),
            AgentEvent::Metrics { metrics } => {
                if metrics.estimated_cost_usd > 0.0 && metrics.tool_calls == 2 {
                    saw_metrics_cost = true;
                }
            }
            _ => {}
        }
    }
    assert!(states.contains(&AgentRunState::Thinking));
    assert!(states.contains(&AgentRunState::Executing));
    assert!(states.contains(&AgentRunState::RunningTools));
    assert!(states.contains(&AgentRunState::Reviewing));
    assert_eq!(states.last(), Some(&AgentRunState::Completed));
    assert!(saw_metrics_cost);

    let trace_records = TraceStore::in_workspace(&workspace).read(&exec_id).await.unwrap();
    assert!(!trace_records.is_empty());

    let _ = std::fs::remove_dir_all(&workspace);
}

#[tokio::test]
async fn pause_controller_pauses_and_resumes_execution() {
    let workspace = std::env::temp_dir().join(format!("orca-pause-it-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&workspace).unwrap();

    let (pause_ctrl, pause_rx) = PauseController::new();
    pause_ctrl.pause();

    let mut cfg = LoopConfig::new(&workspace);
    cfg.pause = Some(pause_rx);
    let agent = AgentLoop::new(Arc::new(agent_core::MockProvider::default()), ToolRegistry::mvp(), cfg);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (events_tx, mut events_rx) = broadcast::channel(64);

    let ctrl_clone = pause_ctrl.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        ctrl_clone.resume();
    });

    let outcome = agent
        .run(vec![Message::text(Role::User, "Hello")], cancel_rx, events_tx)
        .await
        .unwrap();
    assert!(!outcome.cancelled);

    let mut saw_paused = false;
    while let Ok(ev) = events_rx.try_recv() {
        if let AgentEvent::StateChanged { state: AgentRunState::Paused, .. } = ev {
            saw_paused = true;
        }
    }
    assert!(saw_paused);
    let _ = std::fs::remove_dir_all(&workspace);
}
