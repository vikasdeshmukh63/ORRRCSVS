use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{AgentError, AgentResult};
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
pub struct OpenAiCompatibleProvider {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    client: reqwest::Client,
}

impl OpenAiCompatibleProvider {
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
impl Provider for OpenAiCompatibleProvider {
    async fn complete(&self, request: ChatRequest) -> AgentResult<BoxStream<'static, AgentResult<ProviderStream>>> {
        let model = if request.model.is_empty() { self.model.clone() } else { request.model.clone() };
        let messages: Vec<Value> = request.messages.iter().map(to_openai_message).collect();
        // Ollama (and some local gateways) 400 when `tools` is sent for models without tool support.
        // Omit tools when empty; if the API still rejects tools, retry once without them.
        let with_tools = !request.tools.is_empty();
        if with_tools && !self.supports_tools(&model) {
            return Ok(Box::pin(stream::iter(vec![Ok(ProviderStream::ToolsUnsupported)])));
        }
        match self.chat_completion(&model, &messages, with_tools.then_some(request.tools.as_slice())).await {
            Ok(payload) => openai_completion_stream(payload),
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
    async fn chat_completion(&self, model: &str, messages: &[Value], tools: Option<&[Value]>) -> AgentResult<Value> {
        let mut body = json!({
            "model": model,
            "messages": messages,
        });
        if let Some(tools) = tools.filter(|list| !list.is_empty()) {
            body["tools"] = json!(tools);
        }

        let url = format!("{}/chat/completions", self.base_url);
        let mut http = self.client.post(&url).json(&body);
        if let Some(key) = &self.api_key {
            http = http.bearer_auth(key);
        }

        let response = http.send().await.map_err(|error| AgentError::Provider(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(AgentError::Provider(format!("HTTP {status}: {text}")));
        }
        response.json().await.map_err(|error| AgentError::Provider(error.to_string()))
    }
}

fn tools_unsupported(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("does not support tools") || lower.contains("does not support tool") || (lower.contains("tool") && lower.contains("not support"))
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
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        let tools = to_anthropic_tools(&request.tools);
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }

        let url = format!("{}/v1/messages", self.base_url);
        let mut http = self
            .client
            .post(&url)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(&body);
        if let Some(key) = &self.api_key {
            http = http.header("x-api-key", key);
        }

        let response = http.send().await.map_err(|error| AgentError::Provider(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(AgentError::Provider(format!("HTTP {status}: {text}")));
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
}
