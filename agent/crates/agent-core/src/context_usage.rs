//! How much of the model's context window a request fills, by kind, as Cursor's "Context Usage" shows it.
//! Tokens are estimated at four characters each: no tokenizer ships with the overlay, and the figure is a gauge.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::settings::ProviderKind;
use crate::types::{Message, Role};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCategory {
    /// `system`, `tools`, `rules`, `files` or `conversation`.
    pub key: String,
    pub label: String,
    pub tokens: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    pub categories: Vec<UsageCategory>,
    /// The model's context window, in tokens.
    pub limit: usize,
}

impl ContextUsage {
    pub fn used(&self) -> usize {
        self.categories.iter().map(|category| category.tokens).sum()
    }

    /// Used over limit, 0 to 1.
    pub fn fraction(&self) -> f32 {
        if self.limit == 0 { 0.0 } else { (self.used() as f32 / self.limit as f32).min(1.0) }
    }
}

pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// The context window to assume for `model` when the settings do not say.
/// Prefer `probe_model_context_window` (and saving `context_window`) for local deployments
/// that advertise the real length (Ollama `context length` / `*.context_length`).
pub fn default_context_window(provider: ProviderKind, model: &str) -> usize {
    let model = model.to_ascii_lowercase();
    // Prefer model-name heuristics before the provider fallback so Custom→Ollama large models
    // (e.g. qwen4 with a 1M window) are not stuck on the generic 128K gauge.
    if model.contains("claude") {
        return 200_000;
    }
    if model.contains("gemini") {
        return 1_000_000;
    }
    if model.contains("qwen4") || model.contains("qwen3") {
        // Many Qwen3/4 GGUFs ship with 256K–1M; without a probe, prefer a large gauge over 128K.
        return 1_048_576;
    }
    match provider {
        ProviderKind::Anthropic => 200_000,
        ProviderKind::Gemini => 1_000_000,
        ProviderKind::Groq => 128_000,
        // What Ollama often loads mid-size chat models with; a model file or the server can set another.
        ProviderKind::Ollama | ProviderKind::Vllm => 32_768,
        _ => 128_000,
    }
}

/// Where the text of a request goes: the system prompt's sections, the tool schemas, files attached with @, and the
/// conversation.
pub fn measure(messages: &[Message], tools: &[Value], limit: usize) -> ContextUsage {
    let (mut system, mut tool_tokens, mut rules, mut files, mut conversation) = (0, 0, 0, 0, 0);
    if !tools.is_empty() {
        tool_tokens += estimate_tokens(&serde_json::to_string(tools).unwrap_or_default());
    }
    for message in messages {
        let text = message.plain_text();
        match message.role {
            Role::System => {
                for (heading, section) in sections(&text) {
                    let tokens = estimate_tokens(section);
                    if heading.starts_with("## Project instructions") {
                        rules += tokens;
                    } else if heading.starts_with("## How to act") {
                        // The text protocol stands in for the tool schemas of a model without tool calling.
                        tool_tokens += tokens;
                    } else {
                        system += tokens;
                    }
                }
            }
            Role::User => match text.split_once("\n\n# Attached context\n") {
                Some((said, attached)) => {
                    conversation += estimate_tokens(said);
                    files += estimate_tokens(attached);
                }
                None => conversation += estimate_tokens(&text),
            },
            Role::Assistant | Role::Tool => {
                conversation += estimate_tokens(&text);
                if let Some(calls) = &message.tool_calls {
                    conversation += calls.iter().map(|call| estimate_tokens(&call.name) + estimate_tokens(&call.arguments.to_string())).sum::<usize>();
                }
            }
        }
    }
    let category = |key: &str, label: &str, tokens: usize| UsageCategory { key: key.into(), label: label.into(), tokens };
    ContextUsage {
        categories: vec![
            category("system", "System prompt", system),
            category("tools", "Tool definitions", tool_tokens),
            category("rules", "Rules", rules),
            category("files", "Attached files", files),
            category("conversation", "Conversation", conversation),
        ],
        limit,
    }
}

/// The `## ` sections of a system prompt with their headings; text before the first heading has an empty one.
fn sections(text: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut heading = "";
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with("## ") && offset > start {
            out.push((heading, &text[start..offset]));
            start = offset;
        }
        if line.starts_with("## ") {
            heading = line.trim_end();
        }
        offset += line.len();
    }
    out.push((heading, &text[start..]));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Message, Role};

    #[test]
    fn a_request_is_split_by_kind() {
        let system = format!("Preamble.\n## Environment\n- OS: x\n## Project instructions: AGENTS.md\n{}\n", "r".repeat(400));
        let user = format!("fix it\n\n# Attached context\n\n## @a.rs\n```\n{}\n```\n", "f".repeat(800));
        let messages = vec![Message::text(Role::System, system), Message::text(Role::User, user), Message::text(Role::Assistant, "done")];
        let tools = vec![serde_json::json!({ "type": "function", "function": { "name": "read_file" } })];
        let usage = measure(&messages, &tools, 8_192);
        let tokens = |key: &str| usage.categories.iter().find(|category| category.key == key).unwrap().tokens;
        assert!(tokens("rules") > 100 && tokens("rules") < 120, "{usage:?}");
        assert!(tokens("files") > 200, "{usage:?}");
        assert!(tokens("system") > 0 && tokens("system") < 20, "{usage:?}");
        assert!(tokens("tools") > 0 && tokens("conversation") > 0);
        assert_eq!(usage.used(), usage.categories.iter().map(|category| category.tokens).sum::<usize>());
        assert!(usage.fraction() > 0.0 && usage.fraction() < 1.0);
    }

    #[test]
    fn ollama_assumes_its_default_window() {
        assert_eq!(default_context_window(ProviderKind::Ollama, "qwen2.5-coder"), 32_768);
        assert_eq!(default_context_window(ProviderKind::Anthropic, "claude-sonnet"), 200_000);
        assert_eq!(default_context_window(ProviderKind::Custom, "qwen4:latest"), 1_048_576);
    }
}
