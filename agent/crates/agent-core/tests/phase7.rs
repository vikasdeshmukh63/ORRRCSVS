//! Phase 7: Cursor's agent shape: lazy `edit_file` with the apply step, `search_replace`, `reapply`, `todo_write`,
//! tool calls a model wrote as text, and code-block edits from models without tool calling.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use agent_core::{AgentEvent, AgentLoop, AgentResult, ChatRequest, ContentPart, LoopConfig, Message, Provider, ProviderStream, Role, ToolCall, ToolRegistry};
use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use serde_json::json;
use tokio::sync::{broadcast, watch};

enum Reply {
    Text(String),
    Calls(Vec<ToolCall>),
}

type Requests = Arc<Mutex<Vec<ChatRequest>>>;

struct Scripted {
    replies: Mutex<VecDeque<Reply>>,
    requests: Requests,
    tools_supported: bool,
}

impl Scripted {
    fn with(replies: Vec<Reply>, tools_supported: bool) -> (Arc<Self>, Requests) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        (Arc::new(Self { replies: Mutex::new(replies.into()), requests: requests.clone(), tools_supported }), requests)
    }
}

#[async_trait]
impl Provider for Scripted {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        self.requests.lock().unwrap().push(request);
        let reply = self.replies.lock().unwrap().pop_front().unwrap_or(Reply::Text("(script ended)".into()));
        let message = |text: String, tool_calls| Message { role: Role::Assistant, content: vec![ContentPart::Text { text }], tool_calls, tool_call_id: None, name: None };
        let items = match reply {
            Reply::Text(text) => vec![Ok(ProviderStream::Delta(text.clone())), Ok(ProviderStream::Finished(message(text, None)))],
            Reply::Calls(calls) => vec![Ok(ProviderStream::Finished(message(String::new(), Some(calls))))],
        };
        Ok(Box::pin(stream::iter(items)))
    }

    fn supports_tools(&self, _model: &str) -> bool {
        self.tools_supported
    }
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall { id: id.into(), name: name.into(), arguments }
}

fn workspace(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("agent-p7-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    dir
}

struct Run {
    events: Vec<AgentEvent>,
    messages: Vec<Message>,
}

async fn run(provider: Arc<dyn Provider>, dir: &std::path::Path, prompt: &str) -> Run {
    let agent = AgentLoop::new(provider, ToolRegistry::mvp(), LoopConfig::new(dir));
    let (_cancel, cancel_rx) = watch::channel(false);
    let (events_tx, mut events_rx) = broadcast::channel(256);
    let messages = vec![Message::text(Role::System, "sys"), Message::text(Role::User, prompt)];
    let outcome = agent.run(messages, cancel_rx, events_tx).await.expect("loop");
    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    Run { events, messages: outcome.messages }
}

fn tool_results(run: &Run) -> Vec<String> {
    run.messages.iter().filter(|message| message.role == Role::Tool).map(Message::plain_text).collect()
}

const MINIFIED: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"UTF-8\"/><title>City Twin Intelligence</title></head><body><div id=\"root\"></div></body></html>";

/// The reply `qwen2.5-coder` gave in the app: the call as JSON text, a mangled path and a guessed old_string. The call
/// runs, the failure carries the file's text, and the corrected retry edits the file.
#[tokio::test]
async fn a_call_written_as_json_text_runs_and_its_failure_shows_the_file() {
    let dir = workspace("jsontext");
    std::fs::write(dir.join("index.html"), MINIFIED).unwrap();
    let guess = r#"{"name": "edit_file", "arguments": {"path": "@root/@index.html", "old_string": "<title>WebXR</title>", "new_string": "<title>Digital Twin</title>"}}"#;
    let fixed = r#"{"name": "search_replace", "arguments": {"file_path": "index.html", "old_string": "<title>City Twin Intelligence</title>", "new_string": "<title>Digital Twin</title>"}}"#;
    let (provider, _) = Scripted::with(vec![Reply::Text(guess.into()), Reply::Text(fixed.into()), Reply::Text("Done.".into())], true);

    let result = run(provider, &dir, "change the title of the @index.html to digital twin").await;

    assert_eq!(std::fs::read_to_string(dir.join("index.html")).unwrap(), MINIFIED.replace("City Twin Intelligence", "Digital Twin"));
    let results = tool_results(&result);
    assert!(results[0].contains("not found") && results[0].contains("City Twin Intelligence"), "{}", results[0]);
    let first = &result.messages[2];
    assert_eq!(first.tool_calls.as_ref().map(Vec::len), Some(1), "the JSON became a real call");
    assert!(first.plain_text().is_empty(), "and left the reply text");
}

#[tokio::test]
async fn edit_file_merges_a_lazy_edit_and_returns_the_diff() {
    let dir = workspace("lazy");
    std::fs::write(dir.join("src/app.js"), "import x from 'x';\n\nfunction render() {\n  const title = 'Old';\n  return title;\n}\n\nfunction other() {\n  return 1;\n}\n").unwrap();
    let code_edit = "// ... existing code ...\nfunction render() {\n  const title = 'New';\n  return title;\n}\n// ... existing code ...";
    let (provider, _) = Scripted::with(
        vec![
            Reply::Calls(vec![call("1", "edit_file", json!({ "target_file": "src/app.js", "instructions": "I am renaming the title.", "code_edit": code_edit }))]),
            Reply::Text("Done.".into()),
        ],
        true,
    );

    let result = run(provider, &dir, "rename the title").await;

    assert_eq!(
        std::fs::read_to_string(dir.join("src/app.js")).unwrap(),
        "import x from 'x';\n\nfunction render() {\n  const title = 'New';\n  return title;\n}\n\nfunction other() {\n  return 1;\n}\n"
    );
    let results = tool_results(&result);
    assert!(results[0].starts_with("edited src/app.js") && results[0].contains("-  const title = 'Old';") && results[0].contains("+  const title = 'New';"), "{}", results[0]);
}

/// An edit the merge can not place goes to the apply model, which rewrites the file.
#[tokio::test]
async fn an_edit_the_merge_can_not_place_is_rewritten_by_the_apply_model() {
    let dir = workspace("applymodel");
    std::fs::write(dir.join("src/a.py"), "def a():\n    return 1\n\ndef b():\n    return 2\n").unwrap();
    let (provider, requests) = Scripted::with(
        vec![
            Reply::Calls(vec![call("1", "edit_file", json!({ "target_file": "src/a.py", "instructions": "b returns 3", "code_edit": "# ... existing code ...\n    return 3\n# ... existing code ..." }))]),
            Reply::Text("```python\ndef a():\n    return 1\n\ndef b():\n    return 3\n```".into()),
            Reply::Text("Done.".into()),
        ],
        true,
    );

    run(provider, &dir, "make b return 3").await;

    assert_eq!(std::fs::read_to_string(dir.join("src/a.py")).unwrap(), "def a():\n    return 1\n\ndef b():\n    return 3\n");
    let requests = requests.lock().unwrap();
    assert!(requests[1].tools.is_empty() && requests[1].messages[0].plain_text().contains("apply a code edit"), "the second request is the apply step");
}

#[tokio::test]
async fn a_model_without_tool_calling_edits_with_a_code_block_labelled_with_the_path() {
    let dir = workspace("codeblock");
    std::fs::write(dir.join("index.html"), MINIFIED).unwrap();
    let reply = "I'll change the title.\n\n```html:index.html\n<title>Digital Twin</title>\n```";
    let (provider, _) = Scripted::with(vec![Reply::Text(reply.into())], false);

    let result = run(provider, &dir, "change the title of @index.html to digital twin").await;

    assert_eq!(std::fs::read_to_string(dir.join("index.html")).unwrap(), MINIFIED.replace("City Twin Intelligence", "Digital Twin"));
    assert!(result.events.iter().any(|event| matches!(event, AgentEvent::FileChanged { path, .. } if path == "index.html")));
}

#[tokio::test]
async fn todo_write_keeps_the_list_across_steps_and_reports_it() {
    let dir = workspace("todos");
    let (provider, _) = Scripted::with(
        vec![
            Reply::Calls(vec![call("1", "todo_write", json!({ "todos": [{ "id": "1", "content": "Read", "status": "in_progress" }, { "id": "2", "content": "Edit" }] }))]),
            Reply::Calls(vec![call("2", "todo_write", json!({ "merge": true, "todos": [{ "id": "1", "status": "completed" }] }))]),
            Reply::Text("Done.".into()),
        ],
        true,
    );

    let result = run(provider, &dir, "plan it").await;

    let last = result.events.iter().rev().find_map(|event| match event {
        AgentEvent::Todos { items } => Some(items.clone()),
        _ => None,
    });
    let items = last.expect("a todo event");
    assert_eq!(items.iter().map(|item| (item.content.as_str(), item.status.as_str())).collect::<Vec<_>>(), [("Read", "completed"), ("Edit", "pending")]);
}

#[tokio::test]
async fn old_tool_names_still_run() {
    let dir = workspace("aliases");
    std::fs::write(dir.join("src/a.txt"), "needle\n").unwrap();
    let (provider, _) = Scripted::with(
        vec![
            Reply::Calls(vec![call("1", "search", json!({ "pattern": "needle" })), call("2", "find_files", json!({ "pattern": "*.txt" })), call("3", "read_file", json!({ "path": "src/a.txt" }))]),
            Reply::Text("Done.".into()),
        ],
        true,
    );

    let result = run(provider, &dir, "look").await;

    let results = tool_results(&result);
    assert!(results[0].contains("src/a.txt:1:needle"), "{}", results[0]);
    assert!(results[1].contains("src/a.txt"), "{}", results[1]);
    assert_eq!(results[2], agent_core::fence_untrusted("read_file", "needle\n"));
}
