//! Phase 5: the agent writes, edits and tracks changes (A3, A6, A7, A8).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use agent_core::{
    approval_channel, AgentEvent, AgentLoop, AgentMode, AgentResult, ApprovalRequest, Approver, ChangeKind, ChangeTracker, ChatRequest, ContentPart, Decision, LoopConfig, Message,
    Provider, ProviderStream, Role, ToolCall, ToolRegistry,
};
use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use serde_json::json;
use tokio::sync::{broadcast, watch};

enum Reply {
    Text(String),
    Calls(Vec<ToolCall>),
    ToolsUnsupported,
}

/// Plays a fixed script and records every request it receives.
struct Scripted {
    replies: Mutex<VecDeque<Reply>>,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    tools_supported: bool,
}

impl Scripted {
    fn new(replies: Vec<Reply>) -> (Arc<Self>, Arc<Mutex<Vec<ChatRequest>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        (Arc::new(Self { replies: Mutex::new(replies.into()), requests: requests.clone(), tools_supported: true }), requests)
    }

    fn without_tools(replies: Vec<Reply>) -> (Arc<Self>, Arc<Mutex<Vec<ChatRequest>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        (Arc::new(Self { replies: Mutex::new(replies.into()), requests: requests.clone(), tools_supported: false }), requests)
    }
}

#[async_trait]
impl Provider for Scripted {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        self.requests.lock().unwrap().push(request);
        let reply = self.replies.lock().unwrap().pop_front().unwrap_or(Reply::Text("(script ended)".into()));
        let items = match reply {
            Reply::ToolsUnsupported => vec![Ok(ProviderStream::ToolsUnsupported)],
            Reply::Text(text) => vec![Ok(ProviderStream::Delta(text.clone())), Ok(ProviderStream::Finished(assistant(text, None)))],
            Reply::Calls(calls) => vec![Ok(ProviderStream::Finished(assistant(String::new(), Some(calls))))],
        };
        Ok(Box::pin(stream::iter(items)))
    }

    fn supports_tools(&self, _model: &str) -> bool {
        self.tools_supported
    }
}

fn assistant(text: String, tool_calls: Option<Vec<ToolCall>>) -> Message {
    Message { role: Role::Assistant, content: vec![ContentPart::Text { text }], tool_calls, tool_call_id: None, name: None }
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall { id: id.into(), name: name.into(), arguments }
}

fn workspace(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("agent-p5-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    dir
}

struct Run {
    events: Vec<AgentEvent>,
    messages: Vec<Message>,
}

async fn run(provider: Arc<dyn Provider>, config: LoopConfig, system: Option<&str>, prompt: &str) -> Run {
    let agent = AgentLoop::new(provider, ToolRegistry::mvp(), config);
    let (_cancel, cancel_rx) = watch::channel(false);
    let (events_tx, mut events_rx) = broadcast::channel(256);
    let mut messages = Vec::new();
    if let Some(system) = system {
        messages.push(Message::text(Role::System, system));
    }
    messages.push(Message::text(Role::User, prompt));
    let outcome = agent.run(messages, cancel_rx, events_tx).await.expect("loop");
    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    Run { events, messages: outcome.messages }
}

fn tool_text(run: &Run) -> Vec<String> {
    run.messages.iter().filter(|message| message.role == Role::Tool).map(Message::plain_text).collect()
}

#[tokio::test]
async fn edit_file_changes_the_file_and_is_tracked() {
    let dir = workspace("edit");
    std::fs::write(dir.join("src/a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    let changes = ChangeTracker::new();
    let mut config = LoopConfig::new(&dir);
    config.changes = changes.clone();
    let (provider, _) = Scripted::new(vec![
        Reply::Calls(vec![call("1", "edit_file", json!({"path": "src/a.rs", "old_string": "fn b() {}", "new_string": "fn b() { 1 }"}))]),
        Reply::Text("Done.".into()),
    ]);

    let result = run(provider, config, None, "change b").await;

    assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "fn a() {}\nfn b() { 1 }\n");
    let listed = changes.list();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].path.as_str(), listed[0].kind, listed[0].added, listed[0].removed), ("src/a.rs", ChangeKind::Modified, 1, 1));
    assert!(changes.diff("src/a.rs").unwrap().contains("+fn b() { 1 }"));
    assert!(result.events.iter().any(|event| matches!(event, AgentEvent::FileChanged { path, added: 1, removed: 1, .. } if path == "src/a.rs")));
    assert!(tool_text(&result)[0].contains("edited src/a.rs"), "{:?}", tool_text(&result));
}

#[tokio::test]
async fn undo_after_a_run_restores_every_file() {
    let dir = workspace("undo");
    std::fs::write(dir.join("src/a.rs"), "old\n").unwrap();
    let changes = ChangeTracker::new();
    let mut config = LoopConfig::new(&dir);
    config.changes = changes.clone();
    // Deleting a file asks the user; this run's user says yes.
    config.approver = Some(Arc::new(agent_core::AutoApprove));
    let (provider, _) = Scripted::new(vec![
        Reply::Calls(vec![
            call("1", "write_file", json!({"path": "src/new.rs", "contents": "fresh\n"})),
            call("2", "edit_file", json!({"path": "src/a.rs", "old_string": "old", "new_string": "new"})),
            call("3", "delete_file", json!({"path": "src/a.rs"})),
        ]),
        Reply::Text("ok".into()),
    ]);
    run(provider, config, None, "go").await;

    assert!(dir.join("src/new.rs").exists() && !dir.join("src/a.rs").exists());
    let kinds: Vec<_> = changes.list().into_iter().map(|change| (change.path, change.kind)).collect();
    assert_eq!(kinds, vec![("src/a.rs".to_owned(), ChangeKind::Deleted), ("src/new.rs".to_owned(), ChangeKind::Created)]);

    let (undone, failed) = changes.undo_all(&dir, false);
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(undone.len(), 2);
    assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "old\n");
    assert!(!dir.join("src/new.rs").exists());
}

#[tokio::test]
async fn a_failed_edit_is_reported_to_the_model_not_applied() {
    let dir = workspace("fail");
    std::fs::write(dir.join("src/a.rs"), "one\n").unwrap();
    let mut config = LoopConfig::new(&dir);
    let changes = ChangeTracker::new();
    config.changes = changes.clone();
    let (provider, _) = Scripted::new(vec![
        Reply::Calls(vec![call("1", "edit_file", json!({"path": "src/a.rs", "old_string": "two", "new_string": "2"}))]),
        Reply::Text("gave up".into()),
    ]);
    let result = run(provider, config, None, "x").await;
    assert!(tool_text(&result)[0].contains("not found"), "{:?}", tool_text(&result));
    assert!(changes.is_empty());
    assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "one\n");
}

#[tokio::test]
async fn paths_outside_the_workspace_are_refused() {
    let dir = workspace("outside");
    let (provider, _) = Scripted::new(vec![
        Reply::Calls(vec![call("1", "write_file", json!({"path": "../escaped.txt", "contents": "x"}))]),
        Reply::Text("ok".into()),
    ]);
    let result = run(provider, LoopConfig::new(&dir), None, "x").await;
    assert!(tool_text(&result)[0].contains("outside the workspace"), "{:?}", tool_text(&result));
    assert!(!dir.parent().unwrap().join("escaped.txt").exists());
}

#[tokio::test]
async fn plan_and_ask_are_not_offered_write_tools() {
    let dir = workspace("modes");
    for (mode, expect_tools) in [(AgentMode::Plan, true), (AgentMode::Ask, true)] {
        let mut config = LoopConfig::new(&dir);
        config.set_mode(mode);
        let (provider, requests) = Scripted::new(vec![Reply::Text("hi".into())]);
        run(provider, config, None, "x").await;
        let requests = requests.lock().unwrap();
        let names: Vec<String> = requests[0].tools.iter().filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned)).collect();
        assert_eq!(!names.is_empty(), expect_tools, "{mode:?}");
        for write in ["edit_file", "write_file", "delete_file", "run_terminal", "apply_patch"] {
            assert!(!names.iter().any(|name| name == write), "{mode:?} offered {write}");
        }
    }
}

#[tokio::test]
async fn agent_mode_offers_the_edit_tools_and_hides_the_legacy_alias() {
    let dir = workspace("offer");
    let (provider, requests) = Scripted::new(vec![Reply::Text("hi".into())]);
    run(provider, LoopConfig::new(&dir), None, "x").await;
    let requests = requests.lock().unwrap();
    let names: Vec<String> = requests[0].tools.iter().filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned)).collect();
    for expected in ["codebase_search", "read_file", "list_dir", "grep_search", "file_search", "edit_file", "search_replace", "delete_file", "reapply", "run_terminal_cmd", "web_search", "todo_write"] {
        assert!(names.iter().any(|name| name == expected), "missing {expected}: {names:?}");
    }
    for hidden in ["apply_patch", "write_file", "search", "find_files", "run_terminal"] {
        assert!(!names.iter().any(|name| name == hidden), "{hidden} is offered: {names:?}");
    }
}

const BLOCK: &str = "src/a.rs\n```\n<<<<<<< SEARCH\nfn b() {}\n=======\nfn b() { 2 }\n>>>>>>> REPLACE\n```\n";

#[tokio::test]
async fn a_model_without_tool_calling_edits_through_search_replace_blocks() {
    let dir = workspace("textedit");
    std::fs::write(dir.join("src/a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    let changes = ChangeTracker::new();
    let mut config = LoopConfig::new(&dir);
    config.changes = changes.clone();
    let (provider, requests) = Scripted::without_tools(vec![Reply::Text(format!("Here is the change:\n\n{BLOCK}"))]);

    let result = run(provider, config, Some("base system"), "make b return 2").await;

    assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "fn a() {}\nfn b() { 2 }\n");
    assert_eq!(changes.list().len(), 1);
    assert!(result.events.iter().any(|event| matches!(event, AgentEvent::Notice { .. })));
    assert!(result.events.iter().any(|event| matches!(event, AgentEvent::FileChanged { .. })));
    let requests = requests.lock().unwrap();
    assert!(requests[0].tools.is_empty(), "no tool schemas for a model that can't use them");
    let system = requests[0].messages[0].plain_text();
    assert!(system.starts_with("base system") && system.contains("existing code"), "{system}");
}

#[tokio::test]
async fn a_failed_block_goes_back_to_the_model_and_the_retry_applies() {
    let dir = workspace("retry");
    std::fs::write(dir.join("src/a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    let wrong = "src/a.rs\n```\n<<<<<<< SEARCH\nfn c() {}\n=======\nfn c() { 3 }\n>>>>>>> REPLACE\n```\n";
    let (provider, requests) = Scripted::without_tools(vec![Reply::Text(wrong.into()), Reply::Text(BLOCK.into())]);

    run(provider, LoopConfig::new(&dir), Some("sys"), "edit").await;

    assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "fn a() {}\nfn b() { 2 }\n");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let feedback = requests[1].messages.last().unwrap().plain_text();
    assert!(feedback.contains("Results of your actions") && feedback.contains("not found"), "{feedback}");
}

#[tokio::test]
async fn a_model_that_rejects_tools_mid_run_switches_to_text_edits_without_losing_a_step() {
    let dir = workspace("reject");
    std::fs::write(dir.join("src/a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    let mut config = LoopConfig::new(&dir);
    config.max_steps = 2;
    let (provider, requests) = Scripted::new(vec![Reply::ToolsUnsupported, Reply::Text(BLOCK.into())]);

    let result = run(provider, config, Some("sys"), "edit").await;

    assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "fn a() {}\nfn b() { 2 }\n");
    let requests = requests.lock().unwrap();
    assert!(!requests[0].tools.is_empty(), "first try offers tools");
    assert!(requests[1].tools.is_empty(), "the retry does not");
    assert!(requests[1].messages[0].plain_text().contains("existing code"));
    assert!(result.events.iter().any(|event| matches!(event, AgentEvent::Notice { .. })));
}

#[tokio::test]
async fn a_model_that_only_announces_the_change_is_sent_back_to_make_it() {
    let dir = workspace("announce");
    std::fs::write(dir.join("src/a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    let (provider, requests) = Scripted::new(vec![
        Reply::Text("I'll update b in src/a.rs.".into()),
        Reply::Calls(vec![call("1", "edit_file", json!({"path": "src/a.rs", "old_string": "fn b() {}", "new_string": "fn b() { 1 }"}))]),
        Reply::Text("Done.".into()),
    ]);
    run(provider, LoopConfig::new(&dir), None, "change b").await;
    assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "fn a() {}\nfn b() { 1 }\n");
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn a_tool_calling_model_that_pastes_its_edit_gets_it_applied() {
    let dir = workspace("pasted");
    std::fs::write(dir.join("src/a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    let (provider, _) = Scripted::new(vec![Reply::Text(BLOCK.into()), Reply::Text("Done.".into())]);
    run(provider, LoopConfig::new(&dir), None, "change b").await;
    assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "fn a() {}\nfn b() { 2 }\n");
}

#[tokio::test]
async fn text_blocks_are_ignored_once_the_model_has_called_tools_or_in_ask_mode() {
    let dir = workspace("noblocks");
    std::fs::write(dir.join("src/a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    let (provider, _) = Scripted::new(vec![Reply::Calls(vec![call("1", "read_file", json!({"path": "src/a.rs"}))]), Reply::Text(BLOCK.into())]);
    run(provider, LoopConfig::new(&dir), None, "explain").await;
    assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "fn a() {}\nfn b() {}\n", "an explanation containing a block is not an edit");
    let (provider, _) = Scripted::new(vec![Reply::Text(BLOCK.into())]);
    let mut config = LoopConfig::new(&dir);
    config.set_mode(AgentMode::Ask);
    run(provider, config, None, "explain").await;
    assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "fn a() {}\nfn b() {}\n");
}

struct Recording {
    decisions: Mutex<VecDeque<Decision>>,
    asked: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Approver for Recording {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        self.asked.lock().unwrap().push(request.summary);
        self.decisions.lock().unwrap().pop_front().unwrap_or(Decision::Deny)
    }
}

fn approver(decisions: Vec<Decision>) -> (Arc<Recording>, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    (Arc::new(Recording { decisions: Mutex::new(decisions.into()), asked: asked.clone() }), asked)
}

#[tokio::test]
async fn terminal_commands_wait_for_approval_and_a_denial_is_reported() {
    let dir = workspace("deny");
    let (approver, asked) = approver(vec![Decision::Deny]);
    let mut config = LoopConfig::new(&dir);
    config.approver = Some(approver);
    let (provider, _) = Scripted::new(vec![Reply::Calls(vec![call("1", "run_terminal", json!({"command": "echo hi"}))]), Reply::Text("ok".into())]);

    let result = run(provider, config, None, "run it").await;

    assert_eq!(asked.lock().unwrap().as_slice(), ["echo hi"]);
    assert!(tool_text(&result)[0].contains("did not allow"), "{:?}", tool_text(&result));
    assert!(result.events.iter().any(|event| matches!(event, AgentEvent::ApprovalRequested { summary, .. } if summary == "echo hi")));
}

#[tokio::test]
async fn allow_for_run_asks_once_for_several_commands() {
    let dir = workspace("allow");
    let (approver, asked) = approver(vec![Decision::AllowForRun]);
    let mut config = LoopConfig::new(&dir);
    config.approver = Some(approver);
    let (provider, _) = Scripted::new(vec![
        Reply::Calls(vec![call("1", "run_terminal", json!({"command": "echo one"})), call("2", "run_terminal", json!({"command": "echo two"}))]),
        Reply::Text("ok".into()),
    ]);

    let result = run(provider, config, None, "run").await;

    assert_eq!(asked.lock().unwrap().len(), 1);
    let texts = tool_text(&result);
    assert!(texts[0].contains("one") && texts[1].contains("two"), "{texts:?}");
}

#[tokio::test]
async fn without_an_approver_or_approval_the_terminal_refuses() {
    let dir = workspace("noapprover");
    let (provider, _) = Scripted::new(vec![Reply::Calls(vec![call("1", "run_terminal", json!({"command": "echo hi"}))]), Reply::Text("ok".into())]);
    let result = run(provider, LoopConfig::new(&dir), None, "run").await;
    assert!(tool_text(&result)[0].contains("approval"), "{:?}", tool_text(&result));
}

#[tokio::test]
async fn list_dir_lists_files_and_skips_build_folders() {
    let dir = workspace("list");
    std::fs::write(dir.join("src/a.rs"), "x").unwrap();
    std::fs::create_dir_all(dir.join("target/debug")).unwrap();
    std::fs::write(dir.join("README.md"), "x").unwrap();
    let (provider, _) = Scripted::new(vec![Reply::Calls(vec![call("1", "list_dir", json!({"depth": 2}))]), Reply::Text("ok".into())]);
    let result = run(provider, LoopConfig::new(&dir), None, "ls").await;
    let listing = &tool_text(&result)[0];
    assert!(listing.contains("src/") && listing.contains("src/a.rs") && listing.contains("README.md"), "{listing}");
    assert!(!listing.contains("target"), "{listing}");
}

#[tokio::test]
async fn a_channel_approver_hands_the_request_to_the_host_and_waits() {
    let dir = workspace("channel");
    let (approver, mut pending) = approval_channel();
    let mut config = LoopConfig::new(&dir);
    config.approver = Some(Arc::new(approver));
    let (provider, _) = Scripted::new(vec![Reply::Calls(vec![call("1", "run_terminal", json!({"command": "echo hosted"}))]), Reply::Text("ok".into())]);

    let host = tokio::spawn(async move {
        use futures::StreamExt;
        let request = pending.next().await.expect("a request");
        assert_eq!(request.request.summary, "echo hosted");
        request.resolve(Decision::Allow);
    });
    let result = run(provider, config, None, "run").await;
    host.await.unwrap();
    assert!(tool_text(&result)[0].contains("hosted"), "{:?}", tool_text(&result));
}

#[tokio::test]
async fn a_dropped_request_is_a_denial() {
    let dir = workspace("dropped");
    let (approver, mut pending) = approval_channel();
    let mut config = LoopConfig::new(&dir);
    config.approver = Some(Arc::new(approver));
    let (provider, _) = Scripted::new(vec![Reply::Calls(vec![call("1", "run_terminal", json!({"command": "echo no"}))]), Reply::Text("ok".into())]);
    let host = tokio::spawn(async move {
        use futures::StreamExt;
        drop(pending.next().await);
    });
    let result = run(provider, config, None, "run").await;
    host.await.unwrap();
    assert!(tool_text(&result)[0].contains("did not allow"), "{:?}", tool_text(&result));
}
