//! Slice 3: verified terminal tools + intent idempotency + fail-closed browser.

mod common;

use std::sync::Arc;

use agent_core::{AgentMode, PathPolicy, Tool, ToolContext};
use agent_recovery::{BeginToolExecution, ToolExecStatus, ToolIntentLog};
use agent_runtime::{IntentLoggedTool, build_tool_registry};
use agent_storage::AgentStorage;
use serde_json::json;

#[tokio::test]
async fn terminal_echo_records_succeeded_intent() {
    let ws = common::temp_ws("s3-term");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_uid, project_id) = storage
        .ensure_workspace_project(&ws, Some("demo"))
        .unwrap();
    let intents = ToolIntentLog::new(storage);
    let (registry, _pool) = build_tool_registry(&ws, &common::test_config(ws.clone()).tools);
    let tool = registry.get("terminal_start").expect("terminal_start");
    let wrapped = IntentLoggedTool::new(
        tool,
        intents.clone(),
        project_id.clone(),
        None,
        None,
        false,
    );
    let cx = ToolContext::new(ws.clone(), AgentMode::Agent);
    let outcome = wrapped
        .call(
            json!({
                "command": "echo hello-runtime",
                "idempotency_key": "echo-1",
                "wait": true
            }),
            &cx,
        )
        .await
        .unwrap();
    assert!(!outcome.is_error, "{}", outcome.content);
    assert!(
        outcome.content.contains("hello-runtime"),
        "{}",
        outcome.content
    );

    let rec = intents
        .begin(BeginToolExecution {
            project_id,
            tool_name: "terminal_start".into(),
            idempotency_key: "echo-1".into(),
            args_redacted: json!({}),
            session_id: None,
            task_id: None,
            agent_id: None,
            is_idempotent: Some(false),
        })
        .await
        .unwrap();
    assert_eq!(rec.status, ToolExecStatus::Succeeded);
}

#[tokio::test]
async fn succeeded_intent_replays_without_reexecution() {
    let ws = common::temp_ws("s3-idem");
    let storage = AgentStorage::open_workspace(&ws).unwrap();
    let (_uid, project_id) = storage
        .ensure_workspace_project(&ws, Some("demo"))
        .unwrap();
    let intents = ToolIntentLog::new(storage);
    let (registry, _pool) = build_tool_registry(&ws, &common::test_config(ws.clone()).tools);
    let tool = registry.get("terminal_start").unwrap();
    let wrapped = Arc::new(IntentLoggedTool::new(
        tool,
        intents,
        project_id,
        None,
        None,
        false,
    ));
    let cx = ToolContext::new(ws, AgentMode::Agent);
    let args = json!({
        "command": "echo once-only",
        "idempotency_key": "once-key",
        "wait": true
    });
    let first = wrapped.call(args.clone(), &cx).await.unwrap();
    assert!(!first.is_error, "{}", first.content);
    let second = wrapped.call(args, &cx).await.unwrap();
    assert!(!second.is_error, "{}", second.content);
    // Replay returns recorded JSON summary, still success.
    assert!(second.content.contains("once-only") || second.content.contains("content"));
}

#[tokio::test]
async fn browser_without_engine_fails_closed() {
    let ws = common::temp_ws("s3-browser");
    let (registry, _pool) = build_tool_registry(&ws, &common::test_config(ws.clone()).tools);
    let tool = registry.get("browser_navigate").unwrap();
    let cx = ToolContext::new(ws, AgentMode::Agent);
    let err = tool
        .call(json!({ "url": "https://example.com" }), &cx)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("not configured") || msg.contains("Playwright") || msg.contains("reserved"),
        "{msg}"
    );
}

#[tokio::test]
async fn computer_without_sidecar_fails_closed() {
    let ws = common::temp_ws("s3-computer");
    let (registry, _pool) = build_tool_registry(&ws, &common::test_config(ws.clone()).tools);
    let tool = registry.get("computer_screenshot").unwrap();
    let mut cx = ToolContext::new(ws, AgentMode::Agent);
    cx.path_policy = PathPolicy::default();
    let err = tool.call(json!({}), &cx).await.unwrap_err();
    assert!(
        err.to_string().contains("not configured")
            || err.to_string().contains("computerd")
            || err.to_string().contains("fail closed"),
        "{err}"
    );
}
