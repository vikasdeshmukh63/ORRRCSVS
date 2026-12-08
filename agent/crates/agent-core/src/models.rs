//! Probe a provider endpoint and list chat-compatible model ids.

use serde_json::Value;

use crate::error::{AgentError, AgentResult};
use crate::settings::ProviderKind;

/// Result of a connection check + model listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelList {
    pub models: Vec<String>,
}

/// GET models from the provider. Success means the connection and credentials work.
pub async fn list_provider_models(kind: ProviderKind, base_url: &str, api_key: Option<&str>) -> AgentResult<ModelList> {
    if kind.needs_api_key() && api_key.map(str::trim).unwrap_or("").is_empty() {
        return Err(AgentError::Provider("API key required to check this provider".into()));
    }

    let base = base_url.trim().trim_end_matches('/');
    let base = if base.is_empty() { kind.default_base_url() } else { base };

    match kind {
        ProviderKind::Anthropic => list_anthropic_models(base, api_key).await,
        ProviderKind::OpenAi
        | ProviderKind::Gemini
        | ProviderKind::OpenRouter
        | ProviderKind::Nvidia
        | ProviderKind::OpenCode
        | ProviderKind::Ollama
        | ProviderKind::Vllm
        | ProviderKind::Custom => list_openai_compatible_models(base, api_key).await,
    }
}

async fn list_openai_compatible_models(base_url: &str, api_key: Option<&str>) -> AgentResult<ModelList> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let client = reqwest::Client::new();
    let mut request = client.get(&url);
    if let Some(key) = api_key.filter(|value| !value.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.map_err(|error| AgentError::Provider(format!("connection failed: {error}")))?;
    let status = response.status();
    let text = response.text().await.map_err(|error| AgentError::Provider(error.to_string()))?;
    if !status.is_success() {
        return Err(AgentError::Provider(format!("HTTP {status}: {text}")));
    }
    let payload: Value = serde_json::from_str(&text).map_err(|error| AgentError::Provider(format!("invalid models JSON: {error}")))?;
    Ok(ModelList {
        models: parse_openai_models(&payload),
    })
}

async fn list_anthropic_models(base_url: &str, api_key: Option<&str>) -> AgentResult<ModelList> {
    let url = format!("{}/v1/models", base_url.trim_end_matches('/'));
    let client = reqwest::Client::new();
    let mut request = client.get(&url).header("anthropic-version", "2023-06-01");
    if let Some(key) = api_key.filter(|value| !value.is_empty()) {
        request = request.header("x-api-key", key);
    }
    let response = request.send().await.map_err(|error| AgentError::Provider(format!("connection failed: {error}")))?;
    let status = response.status();
    let text = response.text().await.map_err(|error| AgentError::Provider(error.to_string()))?;
    if !status.is_success() {
        return Err(AgentError::Provider(format!("HTTP {status}: {text}")));
    }
    let payload: Value = serde_json::from_str(&text).map_err(|error| AgentError::Provider(format!("invalid models JSON: {error}")))?;
    Ok(ModelList {
        models: parse_openai_models(&payload),
    })
}

/// Parse OpenAI-style `{ "data": [ { "id": "…" } ] }` (Anthropic uses the same shape).
pub fn parse_openai_models(payload: &Value) -> Vec<String> {
    let mut models: Vec<String> = payload
        .get("data")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("id").and_then(|id| id.as_str()).map(str::to_owned))
        .filter(|id| is_chat_compatible(id))
        .collect();
    models.sort();
    models.dedup();
    models
}

fn is_chat_compatible(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    let blocked = ["embedding", "embed-", "whisper", "tts-", "dall-e", "moderation", "realtime", "audio-", "transcribe", "image-"];
    !blocked.iter().any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_filters_openai_catalog() {
        let payload = json!({
            "data": [
                { "id": "gpt-4o-mini" },
                { "id": "text-embedding-3-small" },
                { "id": "whisper-1" },
                { "id": "o4-mini" },
            ]
        });
        assert_eq!(parse_openai_models(&payload), vec!["gpt-4o-mini".to_owned(), "o4-mini".to_owned()]);
    }

    #[test]
    fn rejects_missing_key_for_openai() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let err = runtime
            .block_on(list_provider_models(ProviderKind::OpenAi, "https://api.openai.com/v1", None))
            .unwrap_err();
        assert!(err.to_string().contains("API key"));
    }
}
