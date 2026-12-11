//! A model that shows or claims an edit but calls no tool still changes the file the user named, or says plainly that it did not.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use agent_core::{AgentEvent, AgentLoop, AgentResult, ChatRequest, ContentPart, LoopConfig, Message, Provider, ProviderStream, Role, ToolRegistry};
use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use tokio::sync::{broadcast, watch};

struct Scripted {
    replies: Mutex<VecDeque<String>>,
    requests: Arc<Mutex<usize>>,
}

#[async_trait]
impl Provider for Scripted {
    async fn complete(&self, _request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        *self.requests.lock().unwrap() += 1;
        let text = self.replies.lock().unwrap().pop_front().unwrap_or_else(|| "(script ended)".into());
        let message = Message { role: Role::Assistant, content: vec![ContentPart::Text { text: text.clone() }], tool_calls: None, tool_call_id: None, name: None };
        Ok(Box::pin(stream::iter(vec![Ok(ProviderStream::Delta(text)), Ok(ProviderStream::Finished(message))])))
    }

    fn supports_tools(&self, _model: &str) -> bool {
        true
    }
}

struct Run {
    events: Vec<AgentEvent>,
    requests: usize,
}

async fn run(name: &str, file: &str, replies: &[&str], prompt: &str) -> (std::path::PathBuf, Run) {
    let dir = std::env::temp_dir().join(format!("agent-fallback-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("index.html"), file).unwrap();
    let requests = Arc::new(Mutex::new(0));
    let provider = Arc::new(Scripted { replies: Mutex::new(replies.iter().map(|reply| (*reply).to_owned()).collect()), requests: requests.clone() });
    let agent = AgentLoop::new(provider, ToolRegistry::mvp(), LoopConfig::new(&dir));
    let (_cancel, cancel_rx) = watch::channel(false);
    let (events_tx, mut events_rx) = broadcast::channel(256);
    let messages = vec![Message::text(Role::System, "sys"), Message::text(Role::User, prompt)];
    agent.run(messages, cancel_rx, events_tx).await.expect("loop");
    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    let requests = *requests.lock().unwrap();
    (dir, Run { events, requests })
}

fn tools_run(run: &Run) -> Vec<String> {
    run.events.iter().filter_map(|event| if let AgentEvent::ToolStarted { name, .. } = event { Some(name.clone()) } else { None }).collect()
}

fn notices(run: &Run) -> Vec<String> {
    run.events.iter().filter_map(|event| if let AgentEvent::Notice { text } = event { Some(text.clone()) } else { None }).collect()
}

const SHOWN: &str = "Here is the updated code:\n```diff\n-<title>City</title>\n+<title>Digital Twin</title>\n```\nThis change has been applied.";

#[tokio::test]
async fn a_change_shown_in_chat_is_written_to_the_mentioned_file() {
    let (dir, run) = run("shown", "<title>City</title>\n", &[SHOWN, "```html\n<title>Digital Twin</title>\n```", "I changed the title."], "change the title of @index.html to digital twin").await;

    assert_eq!(std::fs::read_to_string(dir.join("index.html")).unwrap(), "<title>Digital Twin</title>\n");
    assert_eq!(tools_run(&run), vec!["write_file"], "the write goes through the normal tool so it is tracked");
    assert_eq!(run.requests, 3, "reply, apply model, summary");
}

#[tokio::test]
async fn a_short_yes_uses_the_request_before_it() {
    let dir = std::env::temp_dir().join(format!("agent-fallback-yes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("index.html"), "<title>City</title>\n").unwrap();
    let requests = Arc::new(Mutex::new(0));
    let provider = Arc::new(Scripted { replies: Mutex::new(["Replace the title with `Digital Twin`.\n```\n<title>Digital Twin</title>\n```", "```\n<title>Digital Twin</title>\n```", "Done."].iter().map(|reply| (*reply).to_owned()).collect()), requests });
    let agent = AgentLoop::new(provider, ToolRegistry::mvp(), LoopConfig::new(&dir));
    let (_cancel, cancel_rx) = watch::channel(false);
    let (events_tx, _events_rx) = broadcast::channel(256);
    let messages = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "change the title in @index.html to digital twin"),
        Message::text(Role::Assistant, "Should I update the file?"),
        Message::text(Role::User, "yes @index.html"),
    ];
    agent.run(messages, cancel_rx, events_tx).await.expect("loop");
    assert_eq!(std::fs::read_to_string(dir.join("index.html")).unwrap(), "<title>Digital Twin</title>\n");
}

#[tokio::test]
async fn a_question_about_a_file_is_never_turned_into_an_edit() {
    let (dir, run) = run("question", "<title>City</title>\n", &[SHOWN], "how do I change the title in @index.html?").await;

    assert_eq!(std::fs::read_to_string(dir.join("index.html")).unwrap(), "<title>City</title>\n");
    assert!(tools_run(&run).is_empty());
    assert!(notices(&run).iter().any(|text| text.contains("no file was written")), "a claim of a change that did not happen is called out");
}

#[tokio::test]
async fn without_one_named_file_nothing_is_guessed() {
    let (dir, run) = run("unnamed", "<title>City</title>\n", &[SHOWN], "change the title to digital twin").await;

    assert_eq!(std::fs::read_to_string(dir.join("index.html")).unwrap(), "<title>City</title>\n");
    assert!(tools_run(&run).is_empty());
    assert!(notices(&run).iter().any(|text| text.contains("no file was written")));
}

#[tokio::test]
async fn an_apply_model_that_returns_a_fragment_leaves_the_file_alone() {
    let big = format!("<title>City</title>\n{}", "<p>keep this line</p>\n".repeat(60));
    let (dir, run) = run("fragment", &big, &[SHOWN, "```\n<title>Digital Twin</title>\n```"], "change the title of @index.html to digital twin").await;

    assert_eq!(std::fs::read_to_string(dir.join("index.html")).unwrap(), big);
    assert!(notices(&run).iter().any(|text| text.contains("Could not apply")));
}
