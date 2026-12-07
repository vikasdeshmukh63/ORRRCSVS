//! A provider whose replies a closure decides. Used by the tests and by offline demos of a team run.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_core::{AgentResult, ChatRequest, ContentPart, Message, Provider, ProviderStream, Role, ToolCall};
use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use serde_json::Value;

type Respond = dyn Fn(&ChatRequest) -> AgentResult<Message> + Send + Sync;

pub struct ScriptedProvider {
    respond: Arc<Respond>,
    calls: AtomicU64,
}

impl ScriptedProvider {
    /// `respond` returns the assistant message for a request, or an error to simulate a failed provider.
    pub fn new(respond: impl Fn(&ChatRequest) -> AgentResult<Message> + Send + Sync + 'static) -> Self {
        Self { respond: Arc::new(respond), calls: AtomicU64::new(0) }
    }

    /// How many completions this provider has been asked for.
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }
}

/// An assistant message with plain text.
pub fn text_reply(text: impl Into<String>) -> Message {
    Message::text(Role::Assistant, text)
}

/// An assistant message that calls one tool.
pub fn tool_reply(name: &str, arguments: Value) -> Message {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    Message {
        role: Role::Assistant,
        content: vec![ContentPart::Text { text: format!("Calling `{name}`.") }],
        tool_calls: Some(vec![ToolCall { id: format!("call_{id}"), name: name.to_owned(), arguments }]),
        tool_call_id: None,
        name: None,
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let message = (self.respond)(&request)?;
        let text = message.plain_text();
        let events = vec![Ok(ProviderStream::Delta(text)), Ok(ProviderStream::Finished(message))];
        Ok(Box::pin(stream::iter(events)))
    }
}
