//! Phase 6: the text protocol for models without tool calling (tolerant paths, tool blocks) and the extra tools.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use agent_core::{
    AgentEvent, AgentLoop, AgentMode, AgentResult, ChangeTracker, ChatRequest, ContentPart, LoopConfig, Message, Provider, ProviderStream, Role, ToolCall, ToolRegistry,
};
use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use serde_json::json;
use tokio::sync::{broadcast, watch};

enum Reply {
    Text(String),
    Calls(Vec<ToolCall>),
}

struct Scripted {
    replies: Mutex<VecDeque<Reply>>,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    tools_supported: bool,
}

type Requests = Arc<Mutex<Vec<ChatRequest>>>;

impl Scripted {
    fn with(replies: Vec<Reply>, tools_supported: bool) -> (Arc<Self>, Requests) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        (Arc::new(Self { replies: Mutex::new(replies.into()), requests: requests.clone(), tools_supported }), requests)
    }

    fn new(replies: Vec<Reply>) -> (Arc<Self>, Requests) {
        Self::with(replies, true)
    }

    fn without_tools(replies: Vec<Reply>) -> (Arc<Self>, Requests) {
        Self::with(replies, false)
    }
}

#[async_trait]
impl Provider for Scripted {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        self.requests.lock().unwrap().push(request);
        let reply = self.replies.lock().unwrap().pop_front().unwrap_or(Reply::Text("(script ended)".into()));
        let items = match reply {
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
    let dir = std::env::temp_dir().join(format!("agent-p6-{name}-{}", std::process::id()));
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

fn last_user_text(requests: &Requests, request: usize) -> String {
    requests.lock().unwrap()[request].messages.last().unwrap().plain_text()
}

#[tokio::test]
async fn a_placeholder_path_in_an_edit_block_is_mapped_to_the_mentioned_file() {
    let dir = workspace("mention");
    std::fs::write(dir.join("index.html"), "<title>City Twin</title>\n").unwrap();
    // What llama3 wrote: the example path, spelled with an @, in a fence of its own.
    let reply = "Here is the modified @index.html file:\n\n```\npath/to/@index.html\n```\n\n```\n<<<<<<< SEARCH\n<title>City Twin</title>\n=======\n<title>Digital Twin</title>\n>>>>>>> REPLACE\n```\n";
    let (provider, _) = Scripted::without_tools(vec![Reply::Text(reply.into())]);

    run(provider, LoopConfig::new(&dir), Some("sys"), "change the title of the @index.html to digital twin").await;

    assert_eq!(std::fs::read_to_string(dir.join("index.html")).unwrap(), "<title>Digital Twin</title>\n");
    assert!(!dir.join("path").exists(), "the placeholder folder must not be created");
}

#[tokio::test]
async fn an_unnamed_block_goes_to_the_one_mentioned_file_but_never_overwrites_it_as_a_new_file() {
    let dir = workspace("unnamed");
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    let edit = "```\n<<<<<<< SEARCH\none\n=======\n1\n>>>>>>> REPLACE\n```\n";
    let (provider, _) = Scripted::without_tools(vec![Reply::Text(edit.into())]);
    run(provider, LoopConfig::new(&dir), Some("sys"), "use @a.txt").await;
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "1\n");

    // An empty SEARCH with no path would replace the whole mentioned file: it is refused instead.
    let create = "```\n<<<<<<< SEARCH\n=======\nbrand new\n>>>>>>> REPLACE\n```\n";
    let (provider, requests) = Scripted::without_tools(vec![Reply::Text(create.into()), Reply::Text("ok".into())]);
    run(provider, LoopConfig::new(&dir), Some("sys"), "use @a.txt").await;
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "1\n");
    assert!(last_user_text(&requests, 1).contains("no file path"));
}

#[tokio::test]
async fn an_edit_that_ends_mid_line_of_a_minified_file_still_applies() {
    let dir = workspace("minified");
    std::fs::write(dir.join("index.html"), "<head><title>City</title></head><body></body>").unwrap();
    let reply = "index.html\n```\n<<<<<<< SEARCH\n<head><title>City</title></head>\n=======\n<head><title>Digital Twin</title></head>\n>>>>>>> REPLACE\n```\n";
    let (provider, _) = Scripted::without_tools(vec![Reply::Text(reply.into())]);

    run(provider, LoopConfig::new(&dir), Some("sys"), "retitle").await;

    assert_eq!(std::fs::read_to_string(dir.join("index.html")).unwrap(), "<head><title>Digital Twin</title></head><body></body>");
}

#[tokio::test]
async fn a_tool_block_runs_and_its_result_goes_back_so_the_model_can_continue() {
    let dir = workspace("toolblock");
    std::fs::write(dir.join("notes.txt"), "secret word: pineapple\n").unwrap();
    let ask = "I'll read it first.\n```tool\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"notes.txt\"}}\n```";
    let (provider, requests) = Scripted::without_tools(vec![Reply::Text(ask.into()), Reply::Text("The word is pineapple.".into())]);

    let result = run(provider, LoopConfig::new(&dir), Some("sys"), "what is the secret word").await;

    assert_eq!(requests.lock().unwrap().len(), 2);
    let feedback = last_user_text(&requests, 1);
    assert!(feedback.contains("pineapple") && feedback.contains("### read_file"), "{feedback}");
    assert!(result.events.iter().any(|event| matches!(event, AgentEvent::ToolFinished { name, is_error: false, .. } if name == "read_file")));
}

#[tokio::test]
async fn text_mode_tool_blocks_obey_the_mode_and_the_approval_gate() {
    let dir = workspace("blockgate");
    std::fs::write(dir.join("a.txt"), "x").unwrap();
    let delete = "```tool\n{\"name\": \"delete_file\", \"arguments\": {\"path\": \"a.txt\"}}\n```";
    let mut config = LoopConfig::new(&dir);
    config.set_mode(AgentMode::Plan);
    let (provider, requests) = Scripted::without_tools(vec![Reply::Text(delete.into()), Reply::Text("ok".into())]);
    run(provider, config, Some("sys"), "x").await;
    assert!(dir.join("a.txt").exists());
    assert!(last_user_text(&requests, 1).contains("not allowed in plan mode"));

    let terminal = "```tool\n{\"name\": \"run_terminal\", \"arguments\": {\"command\": \"echo hi\"}}\n```";
    let (provider, requests) = Scripted::without_tools(vec![Reply::Text(terminal.into()), Reply::Text("ok".into())]);
    run(provider, LoopConfig::new(&dir), Some("sys"), "x").await;
    assert!(last_user_text(&requests, 1).contains("approval"));
}

#[tokio::test]
async fn ask_mode_in_text_mode_lists_only_read_tools_and_no_edit_protocol() {
    let dir = workspace("asktext");
    let mut config = LoopConfig::new(&dir);
    config.set_mode(AgentMode::Ask);
    let (provider, requests) = Scripted::without_tools(vec![Reply::Text("fine".into())]);
    run(provider, config, Some("sys"), "explain").await;
    let system = requests.lock().unwrap()[0].messages[0].plain_text();
    assert!(system.contains("- read_file(") && system.contains("- file_search(") && system.contains("- git("), "{system}");
    assert!(!system.contains("existing code") && !system.contains("- delete_file(") && !system.contains("- run_terminal_cmd("), "{system}");
}

#[tokio::test]
async fn find_files_finds_by_glob_and_by_name_and_skips_build_folders() {
    let dir = workspace("find");
    std::fs::create_dir_all(dir.join("public/pages")).unwrap();
    std::fs::create_dir_all(dir.join("node_modules/x")).unwrap();
    std::fs::write(dir.join("index.html"), "").unwrap();
    std::fs::write(dir.join("public/pages/about.html"), "").unwrap();
    std::fs::write(dir.join("node_modules/x/skip.html"), "").unwrap();
    std::fs::write(dir.join("src/a.rs"), "").unwrap();
    let (provider, _) = Scripted::new(vec![
        Reply::Calls(vec![
            call("1", "find_files", json!({ "pattern": "*.html" })),
            call("2", "find_files", json!({ "pattern": "about" })),
            call("3", "find_files", json!({ "pattern": "nothing-here.zzz" })),
        ]),
        Reply::Text("done".into()),
    ]);
    let result = run(provider, LoopConfig::new(&dir), None, "find").await;
    let outputs = tool_text(&result);
    assert_eq!(outputs[0], agent_core::fence_untrusted("find_files", "index.html\npublic/pages/about.html"));
    assert_eq!(outputs[1], agent_core::fence_untrusted("find_files", "public/pages/about.html"));
    assert!(outputs[2].contains("no files match"));
}

#[tokio::test]
async fn move_file_renames_tracks_both_halves_and_undo_restores_it() {
    let dir = workspace("move");
    std::fs::write(dir.join("src/old.rs"), "fn a() {}\n").unwrap();
    std::fs::write(dir.join("src/taken.rs"), "x").unwrap();
    let changes = ChangeTracker::new();
    let mut config = LoopConfig::new(&dir);
    config.changes = changes.clone();
    let (provider, _) = Scripted::new(vec![
        Reply::Calls(vec![
            call("1", "move_file", json!({ "from": "src/old.rs", "to": "src/new/renamed.rs" })),
            call("2", "move_file", json!({ "from": "src/new/renamed.rs", "to": "src/taken.rs" })),
        ]),
        Reply::Text("done".into()),
    ]);
    let result = run(provider, config, None, "rename").await;
    let outputs = tool_text(&result);
    assert!(outputs[0].contains("moved src/old.rs to src/new/renamed.rs"), "{outputs:?}");
    assert!(outputs[1].contains("already exists"), "{outputs:?}");
    assert!(!dir.join("src/old.rs").exists() && dir.join("src/new/renamed.rs").exists());
    assert_eq!(changes.list().len(), 2);
    changes.undo_all(&dir, false);
    assert!(dir.join("src/old.rs").exists() && !dir.join("src/new/renamed.rs").exists());
}

#[tokio::test]
async fn read_file_reads_a_line_range_and_cuts_big_files() {
    let dir = workspace("readrange");
    std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    std::fs::write(dir.join("big.txt"), "x".repeat(150_000)).unwrap();
    let (provider, _) = Scripted::new(vec![
        Reply::Calls(vec![call("1", "read_file", json!({ "path": "a.txt", "start_line": 2, "end_line": 3 })), call("2", "read_file", json!({ "path": "big.txt" }))]),
        Reply::Text("done".into()),
    ]);
    let result = run(provider, LoopConfig::new(&dir), None, "read").await;
    let outputs = tool_text(&result);
    assert_eq!(outputs[0], agent_core::fence_untrusted("read_file", "two\nthree\n\n[lines 2-3 of 4]"));
    assert!(outputs[1].len() < 101_000 && outputs[1].contains("[cut at 100000 bytes"), "{}", outputs[1].len());
}

#[tokio::test]
async fn a_failed_edit_sends_back_the_files_real_text_so_the_retry_can_copy_it() {
    let dir = workspace("echo");
    std::fs::write(dir.join("index.html"), "<head><title>City Twin Intelligence</title></head>\n").unwrap();
    let guess = "index.html\n```\n<<<<<<< SEARCH\n<title>Old title</title>\n=======\n<title>Digital Twin</title>\n>>>>>>> REPLACE\n```\n";
    let fixed = "index.html\n```\n<<<<<<< SEARCH\n<title>City Twin Intelligence</title>\n=======\n<title>Digital Twin</title>\n>>>>>>> REPLACE\n```\n";
    let (provider, requests) = Scripted::without_tools(vec![Reply::Text(guess.into()), Reply::Text(fixed.into())]);

    run(provider, LoopConfig::new(&dir), Some("sys"), "retitle @index.html").await;

    let feedback = last_user_text(&requests, 1);
    assert!(feedback.contains("currently contains") && feedback.contains("City Twin Intelligence"), "{feedback}");
    assert_eq!(std::fs::read_to_string(dir.join("index.html")).unwrap(), "<head><title>Digital Twin</title></head>\n");
}

#[tokio::test]
async fn text_mode_drops_the_tool_calling_guide_from_the_system_prompt() {
    let dir = workspace("guide");
    let (provider, requests) = Scripted::without_tools(vec![Reply::Text("hi".into())]);
    let assembled = format!("base rules

{}

more context", agent_core::mode_guide(AgentMode::Agent));
    assert!(assembled.contains("`edit_file`"), "the normal guide names the tool");
    run(provider, LoopConfig::new(&dir), Some(&assembled), "x").await;
    let system = requests.lock().unwrap()[0].messages[0].plain_text();
    assert!(!system.contains("<making_code_changes>"), "{system}");
    assert!(system.contains("existing code"));
}

#[tokio::test]
async fn git_runs_read_only_commands_and_refuses_writes() {
    let dir = workspace("git");
    let git = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&dir).args(args).output().map(|out| out.status.success()).unwrap_or(false);
    if !git(&["init", "-q"]) {
        return; // no git on this machine
    }
    std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
    let (provider, _) = Scripted::new(vec![
        Reply::Calls(vec![call("1", "git", json!({ "args": ["status", "--short"] })), call("2", "git", json!({ "args": ["commit", "-m", "x"] }))]),
        Reply::Text("done".into()),
    ]);
    let result = run(provider, LoopConfig::new(&dir), None, "status").await;
    let outputs = tool_text(&result);
    assert!(outputs[0].contains("a.txt"), "{outputs:?}");
    assert!(outputs[1].contains("not allowed"), "{outputs:?}");
}
