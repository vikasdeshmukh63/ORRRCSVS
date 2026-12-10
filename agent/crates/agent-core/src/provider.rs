use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{AgentError, AgentResult};
use crate::sse::{AnthropicStreamAssembler, OpenAiStreamAssembler, SseDecoder};
use crate::types::{ContentPart, Message, Role, ToolCall};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<serde_json::Value>,
    pub model: String,
}

/// Incremental tokens or a finished assistant turn (possibly with tool calls).
#[derive(Clone, Debug, PartialEq)]
pub enum ProviderStream {
    Delta(String),
    Finished(Message),
    /// The model rejected tool schemas. Nothing was generated; the caller should ask again without tools
    /// (the loop switches to the text edit protocol).
    ToolsUnsupported,
}

#[async_trait]
pub trait Provider: Send + Sync {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>>;

    /// Whether `model` accepts tool schemas. A provider that has learned otherwise (a rejected request) says no.
    fn supports_tools(&self, _model: &str) -> bool {
        true
    }
}

/// Automatic failover wrapper: tries `primary`, and on provider transport/HTTP error retries once on `fallback`.
pub struct FallbackProvider {
    pub primary: Arc<dyn Provider>,
    pub fallback: Arc<dyn Provider>,
    pub fallback_model: Option<String>,
}

impl FallbackProvider {
    pub fn new(primary: Arc<dyn Provider>, fallback: Arc<dyn Provider>, fallback_model: Option<String>) -> Self {
        Self {
            primary,
            fallback,
            fallback_model,
        }
    }
}

#[async_trait]
impl Provider for FallbackProvider {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        match self.primary.complete(request.clone()).await {
            Ok(stream) => Ok(stream),
            Err(primary_err) => {
                let mut fb_request = request;
                if let Some(model) = &self.fallback_model {
                    fb_request.model = model.clone();
                }
                self.fallback.complete(fb_request).await.map_err(|fb_err| {
                    AgentError::Provider(format!("primary failed ({primary_err}); fallback failed ({fb_err})"))
                })
            }
        }
    }

    fn supports_tools(&self, model: &str) -> bool {
        self.primary.supports_tools(model)
    }
}

fn is_transient_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

fn is_event_stream(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"))
}

/// Deterministic provider for tests and offline demos.
///
/// Script: each user turn maps to a fixed assistant reply. When the user text
/// contains `CALL <tool> <json>`, the assistant emits that tool call once.
pub struct MockProvider {
    pub model: String,
}

impl Default for MockProvider {
    fn default() -> Self {
        Self { model: "mock".into() }
    }
}

#[async_trait]
impl Provider for MockProvider {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        // After tool results land, finish with a plain assistant message so the loop exits.
        let after_tools = request.messages.iter().rev().any(|message| message.role == Role::Tool)
            && request
                .messages
                .iter()
                .rposition(|message| message.role == Role::User)
                .is_some_and(|idx| request.messages[idx + 1..].iter().any(|message| message.role == Role::Tool));

        let (text, tool_calls) = if after_tools {
            ("Mock done after tools.".into(), None)
        } else {
            let last_user = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == Role::User)
                .map(Message::plain_text)
                .unwrap_or_default();
            parse_mock_script(&last_user)
        };

        let message = Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: text.clone() }],
            tool_calls,
            tool_call_id: None,
            name: None,
        };

        let events = vec![Ok(ProviderStream::Delta(text)), Ok(ProviderStream::Finished(message))];
        Ok(Box::pin(stream::iter(events)))
    }
}

fn parse_mock_script(user: &str) -> (String, Option<Vec<ToolCall>>) {
    let trimmed = user.trim();
    if let Some(rest) = trimmed.strip_prefix("CALL ") {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("echo").to_owned();
        let args_raw = parts.next().unwrap_or("{}");
        let arguments = serde_json::from_str(args_raw).unwrap_or_else(|_| json!({ "input": args_raw }));
        let call = ToolCall { id: format!("call_{}", uuid::Uuid::new_v4().simple()), name, arguments };
        return (format!("Calling `{}`.", call.name), Some(vec![call]));
    }
    // Inline edit (B1): reply with only the rewritten selection body after the marker.
    if let Some(rest) = trimmed.strip_prefix("INLINE_EDIT ") {
        if let Some((_, selection)) = rest.split_once("\n<<<\n") {
            let selection = selection.strip_suffix("\n>>>").unwrap_or(selection);
            return (format!("// edited\n{selection}"), None);
        }
        return ("// edited\n".into(), None);
    }
    if trimmed.is_empty() {
        return ("(empty)".into(), None);
    }
    (format!("Mock reply: {trimmed}"), None)
}

/// OpenAI Chat Completions–compatible HTTP provider (OpenAI, Ollama `/v1`, etc.).
///
/// The API key is held in memory only; construct from `AgentSettings::api_key_from_env()`.
///
/// When `native_tools` is false (typical for self-hosted vLLM/Ollama without tool parsers),
/// chat requests never include OpenAI `tools` / `tool_choice` — the AgentLoop uses Orca's
/// in-app text tool protocol instead.
pub struct OpenAiCompatibleProvider {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    /// When false, never send OpenAI function-calling schemas to the server.
    pub native_tools: bool,
    client: reqwest::Client,
}

impl OpenAiCompatibleProvider {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>, api_key: Option<String>) -> Self {
        Self::with_native_tools(base_url, model, api_key, true)
    }

    pub fn with_native_tools(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
        native_tools: bool,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key,
            model: model.into(),
            native_tools,
            client: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl Provider for OpenAiCompatibleProvider {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        let raw = if request.model.is_empty() { self.model.as_str() } else { request.model.as_str() };
        // Gemini native catalogs use `models/…`; OpenAI-compatible chat wants the bare id.
        let model = raw.trim().strip_prefix("models/").unwrap_or(raw.trim()).to_owned();
        if model.to_ascii_lowercase().contains("antigravity") {
            return Err(AgentError::Provider(
                "model `antigravity-*` is not a multiturn chat model. Pick gemini-2.5-flash (or another Gemini chat id) in Agent Settings.".into(),
            ));
        }
        let messages: Vec<Value> = request.messages.iter().map(to_openai_message).collect();
        // Local gateways often 400 when `tools` / implied `tool_choice: auto` is sent. Orca then runs tools in-app.
        let with_tools = self.native_tools && !request.tools.is_empty();
        if !request.tools.is_empty() && !self.supports_tools(&model) {
            return Ok(Box::pin(stream::iter(vec![Ok(ProviderStream::ToolsUnsupported)])));
        }
        match self.chat_completion(&model, &messages, with_tools.then_some(request.tools.as_slice())).await {
            Ok(stream) => Ok(stream),
            Err(error) if with_tools && tools_unsupported(&error.to_string()) => {
                // Remember it, and tell the loop instead of quietly answering without tools: the loop
                // then switches to the text edit protocol so the agent can still change files.
                self.remember_no_tools(&model);
                Ok(Box::pin(stream::iter(vec![Ok(ProviderStream::ToolsUnsupported)])))
            }
            Err(error) => Err(error),
        }
    }

    fn supports_tools(&self, model: &str) -> bool {
        if !self.native_tools {
            return false;
        }
        let model = if model.is_empty() { self.model.as_str() } else { model };
        !no_tool_models().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&self.tools_key(model))
    }
}

/// Models that answered "does not support tools", for the life of the process: one failed request per model, not per run.
fn no_tool_models() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static MODELS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    MODELS.get_or_init(Default::default)
}

impl OpenAiCompatibleProvider {
    fn tools_key(&self, model: &str) -> String {
        format!("{}|{model}", self.base_url)
    }

    fn remember_no_tools(&self, model: &str) {
        no_tool_models().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(self.tools_key(model));
    }
}

impl OpenAiCompatibleProvider {
    async fn chat_completion(
        &self,
        model: &str,
        messages: &[Value],
        tools: Option<&[Value]>,
    ) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        let mut body = json!({
            "model": model,
            "messages": messages,
            "stream": true,
        });
        if let Some(tools) = tools.filter(|list| !list.is_empty()) {
            body["tools"] = json!(tools);
        }

        let url = format!("{}/chat/completions", self.base_url);
        let nvidia = self.base_url.contains("integrate.api.nvidia.com");
        let response = send_with_retries(|| {
            let mut http = self.client.post(&url).json(&body);
            if let Some(key) = &self.api_key {
                http = http.bearer_auth(key);
            }
            http
        })
        .await
        .map_err(|error| annotate_nvidia_404(error, nvidia))?;

        if is_event_stream(&response) {
            Ok(openai_sse_stream(response))
        } else {
            let payload: Value = response.json().await.map_err(|error| AgentError::Provider(error.to_string()))?;
            openai_completion_stream(payload)
        }
    }
}

fn annotate_nvidia_404(error: AgentError, nvidia: bool) -> AgentError {
    let text = error.to_string();
    if nvidia && text.contains("404") {
        AgentError::Provider(format!(
            "{text} — NVIDIA listed this id in /models but chat is not provisioned (often deprecated). Pick an instruct/chat model such as meta/llama-3.3-70b-instruct."
        ))
    } else {
        error
    }
}

async fn send_with_retries<F>(mut build: F) -> AgentResult<reqwest::Response>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let mut attempt = 0usize;
    loop {
        let result = build().send().await;
        match result {
            Ok(response) if response.status().is_success() => return Ok(response),
            Ok(response) if is_transient_status(response.status()) && attempt < 2 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(250 * (1 << attempt))).await;
            }
            Ok(response) => {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                return Err(AgentError::Provider(format!("HTTP {status}: {text}")));
            }
            Err(err) if (err.is_timeout() || err.is_connect()) && attempt < 2 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(250 * (1 << attempt))).await;
            }
            Err(err) => return Err(AgentError::Provider(err.to_string())),
        }
    }
}

fn openai_sse_stream(response: reqwest::Response) -> BoxStream<'static, AgentResult<ProviderStream>> {
    struct State {
        response: Option<reqwest::Response>,
        decoder: SseDecoder,
        assembler: OpenAiStreamAssembler,
        queue: VecDeque<AgentResult<ProviderStream>>,
        done: bool,
    }
    let initial = State {
        response: Some(response),
        decoder: SseDecoder::new(),
        assembler: OpenAiStreamAssembler::new(),
        queue: VecDeque::new(),
        done: false,
    };
    Box::pin(stream::unfold(initial, |mut st| async move {
        loop {
            if let Some(item) = st.queue.pop_front() {
                return Some((item, st));
            }
            if st.done {
                return None;
            }
            let Some(resp) = st.response.as_mut() else {
                st.done = true;
                for ev in st.assembler.finish() {
                    st.queue.push_back(Ok(ev));
                }
                continue;
            };
            match resp.chunk().await {
                Ok(Some(bytes)) => {
                    for frame in st.decoder.push_bytes(&bytes) {
                        for ev in st.assembler.on_frame(&frame) {
                            let is_finished = matches!(ev, ProviderStream::Finished(_));
                            st.queue.push_back(Ok(ev));
                            if is_finished {
                                st.done = true;
                                st.response = None;
                            }
                        }
                    }
                }
                Ok(None) => {
                    for frame in st.decoder.finish() {
                        for ev in st.assembler.on_frame(&frame) {
                            st.queue.push_back(Ok(ev));
                        }
                    }
                    for ev in st.assembler.finish() {
                        st.queue.push_back(Ok(ev));
                    }
                    st.done = true;
                    st.response = None;
                }
                Err(err) => {
                    st.done = true;
                    st.response = None;
                    return Some((Err(AgentError::Provider(err.to_string())), st));
                }
            }
        }
    }))
}

fn tools_unsupported(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("does not support tools")
        || lower.contains("does not support tool")
        || (lower.contains("tool") && lower.contains("not support"))
        // vLLM without --enable-auto-tool-choice / --tool-call-parser
        || lower.contains("enable-auto-tool-choice")
        || lower.contains("tool-call-parser")
        || lower.contains("tool_choice")
        || (lower.contains("tool choice") && lower.contains("auto"))
}

fn openai_completion_stream(payload: Value) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
    let choice = payload
        .pointer("/choices/0/message")
        .cloned()
        .ok_or_else(|| AgentError::Provider("missing choices[0].message".into()))?;

    let text = choice
        .get("content")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_owned();

    let tool_calls = choice.get("tool_calls").and_then(|value| value.as_array()).map(|calls| {
        calls
            .iter()
            .filter_map(|call| {
                let id = call.get("id")?.as_str()?.to_owned();
                let name = call.pointer("/function/name")?.as_str()?.to_owned();
                let args_raw = call.pointer("/function/arguments")?.as_str().unwrap_or("{}");
                let arguments = serde_json::from_str(args_raw).unwrap_or_else(|_| json!({}));
                Some(ToolCall { id, name, arguments })
            })
            .collect::<Vec<_>>()
    });

    let message = Message {
        role: Role::Assistant,
        content: vec![ContentPart::Text { text: text.clone() }],
        tool_calls: tool_calls.filter(|calls| !calls.is_empty()),
        tool_call_id: None,
        name: None,
    };

    let events = vec![Ok(ProviderStream::Delta(text)), Ok(ProviderStream::Finished(message))];
    Ok(Box::pin(stream::iter(events)))
}

/// Anthropic Messages API (`/v1/messages`).
pub struct AnthropicProvider {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    client: reqwest::Client,
}

impl AnthropicProvider {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>, api_key: Option<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key,
            model: model.into(),
            client: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        let model = if request.model.is_empty() { self.model.clone() } else { request.model.clone() };
        let (system, messages) = to_anthropic_messages(&request.messages);
        let mut body = json!({
            "model": model,
            "max_tokens": 4096,
            "messages": messages,
            "stream": true,
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        let tools = to_anthropic_tools(&request.tools);
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }

        let url = format!("{}/v1/messages", self.base_url);
        let response = send_with_retries(|| {
            let mut http = self
                .client
                .post(&url)
                .header("anthropic-version", "2023-06-01")
                .header("content-type", "application/json")
                .json(&body);
            if let Some(key) = &self.api_key {
                http = http.header("x-api-key", key);
            }
            http
        })
        .await?;

        if is_event_stream(&response) {
            return Ok(anthropic_sse_stream(response));
        }

        let payload: Value = response.json().await.map_err(|error| AgentError::Provider(error.to_string()))?;
        let content = payload.get("content").and_then(|value| value.as_array()).cloned().unwrap_or_default();

        let mut text = String::new();
        let mut tool_calls = Vec::new();
        for block in content {
            match block.get("type").and_then(|value| value.as_str()) {
                Some("text") => {
                    if let Some(piece) = block.get("text").and_then(|value| value.as_str()) {
                        text.push_str(piece);
                    }
                }
                Some("tool_use") => {
                    let id = block.get("id").and_then(|value| value.as_str()).unwrap_or("").to_owned();
                    let name = block.get("name").and_then(|value| value.as_str()).unwrap_or("").to_owned();
                    let arguments = block.get("input").cloned().unwrap_or_else(|| json!({}));
                    if !name.is_empty() {
                        tool_calls.push(ToolCall { id, name, arguments });
                    }
                }
                _ => {}
            }
        }

        let message = Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: text.clone() }],
            tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
            tool_call_id: None,
            name: None,
        };

        let events = vec![Ok(ProviderStream::Delta(text)), Ok(ProviderStream::Finished(message))];
        Ok(Box::pin(stream::iter(events)))
    }
}

fn anthropic_sse_stream(response: reqwest::Response) -> BoxStream<'static, AgentResult<ProviderStream>> {
    struct State {
        response: Option<reqwest::Response>,
        decoder: SseDecoder,
        assembler: AnthropicStreamAssembler,
        queue: VecDeque<AgentResult<ProviderStream>>,
        done: bool,
    }
    let initial = State {
        response: Some(response),
        decoder: SseDecoder::new(),
        assembler: AnthropicStreamAssembler::new(),
        queue: VecDeque::new(),
        done: false,
    };
    Box::pin(stream::unfold(initial, |mut st| async move {
        loop {
            if let Some(item) = st.queue.pop_front() {
                return Some((item, st));
            }
            if st.done {
                return None;
            }
            let Some(resp) = st.response.as_mut() else {
                st.done = true;
                for ev in st.assembler.finish() {
                    st.queue.push_back(Ok(ev));
                }
                continue;
            };
            match resp.chunk().await {
                Ok(Some(bytes)) => {
                    for frame in st.decoder.push_bytes(&bytes) {
                        for ev in st.assembler.on_frame(&frame) {
                            let is_finished = matches!(ev, ProviderStream::Finished(_));
                            st.queue.push_back(Ok(ev));
                            if is_finished {
                                st.done = true;
                                st.response = None;
                            }
                        }
                    }
                }
                Ok(None) => {
                    for frame in st.decoder.finish() {
                        for ev in st.assembler.on_frame(&frame) {
                            st.queue.push_back(Ok(ev));
                        }
                    }
                    for ev in st.assembler.finish() {
                        st.queue.push_back(Ok(ev));
                    }
                    st.done = true;
                    st.response = None;
                }
                Err(err) => {
                    st.done = true;
                    st.response = None;
                    return Some((Err(AgentError::Provider(err.to_string())), st));
                }
            }
        }
    }))
}

fn to_anthropic_messages(messages: &[Message]) -> (String, Vec<Value>) {
    let mut system = String::new();
    let mut out = Vec::new();
    for message in messages {
        match message.role {
            Role::System => {
                if !system.is_empty() {
                    system.push('\n');
                }
                system.push_str(&message.plain_text());
            }
            Role::User => {
                let images = message.image_urls();
                if images.is_empty() {
                    out.push(json!({ "role": "user", "content": message.plain_text() }));
                } else {
                    let mut blocks = Vec::new();
                    for url in images {
                        if let Some((media_type, data)) = parse_data_image_url(url) {
                            blocks.push(json!({
                                "type": "image",
                                "source": { "type": "base64", "media_type": media_type, "data": data }
                            }));
                        }
                    }
                    let text = message.plain_text();
                    if !text.is_empty() {
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                    out.push(json!({ "role": "user", "content": blocks }));
                }
            }
            Role::Assistant => {
                let mut content = Vec::new();
                let text = message.plain_text();
                if !text.is_empty() {
                    content.push(json!({ "type": "text", "text": text }));
                }
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        content.push(json!({
                            "type": "tool_use",
                            "id": call.id,
                            "name": call.name,
                            "input": call.arguments,
                        }));
                    }
                }
                if content.is_empty() {
                    content.push(json!({ "type": "text", "text": "" }));
                }
                out.push(json!({ "role": "assistant", "content": content }));
            }
            Role::Tool => {
                let tool_use_id = message.tool_call_id.clone().unwrap_or_default();
                out.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": message.plain_text(),
                    }]
                }));
            }
        }
    }
    (system, out)
}

fn to_anthropic_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            // OpenAI function-tool shape → Anthropic tool shape.
            let name = tool.pointer("/function/name").or_else(|| tool.get("name"))?.as_str()?.to_owned();
            let description = tool
                .pointer("/function/description")
                .or_else(|| tool.get("description"))
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_owned();
            let input_schema = tool
                .pointer("/function/parameters")
                .or_else(|| tool.get("input_schema"))
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            Some(json!({
                "name": name,
                "description": description,
                "input_schema": input_schema,
            }))
        })
        .collect()
}

fn to_openai_message(message: &Message) -> Value {
    let role = match message.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let images = message.image_urls();
    let content_val = if message.role == Role::User && !images.is_empty() {
        let mut parts = vec![json!({ "type": "text", "text": message.plain_text() })];
        for url in images {
            parts.push(json!({ "type": "image_url", "image_url": { "url": url } }));
        }
        json!(parts)
    } else {
        json!(message.plain_text())
    };
    let mut obj = json!({
        "role": role,
        "content": content_val,
    });
    if let Some(id) = &message.tool_call_id {
        obj["tool_call_id"] = json!(id);
    }
    if let Some(name) = &message.name {
        obj["name"] = json!(name);
    }
    if let Some(calls) = &message.tool_calls {
        obj["tool_calls"] = json!(calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.name,
                        "arguments": call.arguments.to_string(),
                    }
                })
            })
            .collect::<Vec<_>>());
    }
    obj
}

fn parse_data_image_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(";base64,")?;
    Some((meta, data))
}

#[cfg(test)]
mod tests {
    use super::tools_unsupported;

    #[test]
    fn detects_ollama_tools_unsupported_error() {
        let message = r#"HTTP 400 Bad Request: {"error":{"message":"registry.ollama.ai/library/llama3:latest does not support tools"}}"#;
        assert!(tools_unsupported(message));
        assert!(!tools_unsupported("HTTP 401 unauthorized"));
    }

    #[test]
    fn detects_vllm_auto_tool_choice_error() {
        let message = r#"HTTP 400 Bad Request: {"error":{"message":"\"auto\" tool choice requires --enable-auto-tool-choice and --tool-call-parser to be set","type":"BadRequestError","code":400}}"#;
        assert!(tools_unsupported(message));
    }
}
