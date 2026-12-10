//! Probe a provider endpoint and list chat-compatible model ids.

use serde_json::{Value, json};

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

    let normalized = crate::settings::normalize_openai_compatible_base_url(base_url);
    let base = if normalized.is_empty() { kind.default_base_url() } else { normalized.as_str() };

    match kind {
        ProviderKind::Anthropic => list_anthropic_models(base, api_key).await,
        ProviderKind::OpenAi
        | ProviderKind::Gemini
        | ProviderKind::OpenRouter
        | ProviderKind::Nvidia
        | ProviderKind::Groq
        | ProviderKind::OpenCode
        | ProviderKind::Ollama
        | ProviderKind::Vllm
        | ProviderKind::Custom => list_openai_compatible_models(kind, base, api_key).await,
    }
}

/// Ask the provider for the selected model's context length in tokens.
///
/// Prefer this over `default_context_window` for local Ollama / OpenAI-compatible hosts that
/// expose real model metadata (e.g. Ollama `POST /api/show` → `*.context_length`).
pub async fn probe_model_context_window(
    kind: ProviderKind,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
) -> Option<usize> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let normalized = crate::settings::normalize_openai_compatible_base_url(base_url);
    let base = if normalized.is_empty() { kind.default_base_url() } else { normalized.as_str() };

    if let Some(from_catalog) = context_length_from_openai_models(kind, base, api_key, model).await {
        return Some(from_catalog);
    }
    if matches!(
        kind,
        ProviderKind::Ollama | ProviderKind::Vllm | ProviderKind::Custom | ProviderKind::OpenCode
    ) {
        if let Some(from_show) = context_length_from_ollama_show(base, model).await {
            return Some(from_show);
        }
    }
    None
}

async fn context_length_from_openai_models(
    kind: ProviderKind,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
) -> Option<usize> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()
        .ok()?;
    let mut request = client.get(&url);
    if let Some(key) = api_key.filter(|value| !value.is_empty()) {
        request = request.bearer_auth(key);
    }
    let payload: Value = request.send().await.ok()?.error_for_status().ok()?.json().await.ok()?;
    let want = normalize_chat_model_id(kind, model).to_ascii_lowercase();
    payload
        .get("data")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .find_map(|entry| {
            let id = entry
                .get("id")
                .and_then(|id| id.as_str())
                .map(|id| id.strip_prefix("models/").unwrap_or(id).to_ascii_lowercase())?;
            if id != want && !id.ends_with(&format!(":{want}")) && !want.ends_with(&id) {
                return None;
            }
            json_usize(
                entry
                    .get("context_length")
                    .or_else(|| entry.get("context_window"))
                    .or_else(|| entry.pointer("/meta/n_ctx"))
                    .or_else(|| entry.pointer("/meta/context_length")),
            )
        })
}

async fn context_length_from_ollama_show(base_url: &str, model: &str) -> Option<usize> {
    let root = ollama_native_root(base_url)?;
    let url = format!("{root}/api/show");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .ok()?;
    let payload: Value = client
        .post(&url)
        .json(&json!({ "name": model, "model": model }))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    parse_ollama_context_length(&payload)
}

/// `http://host:11434/v1` → `http://host:11434` for native Ollama routes.
pub fn ollama_native_root(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if let Some(root) = trimmed.strip_suffix("/v1") {
        let root = root.trim_end_matches('/');
        return (!root.is_empty()).then(|| root.to_owned());
    }
    Some(trimmed.to_owned())
}

/// Read `context_length` from an Ollama `/api/show` JSON body.
pub fn parse_ollama_context_length(payload: &Value) -> Option<usize> {
    if let Some(n) = json_usize(payload.get("context_length")) {
        return Some(n);
    }
    let info = payload.get("model_info")?.as_object()?;
    let mut best = 0usize;
    for (key, value) in info {
        let key = key.to_ascii_lowercase();
        if key.ends_with("context_length") || key == "context_length" {
            if let Some(n) = json_usize(Some(value)) {
                best = best.max(n);
            }
        }
    }
    (best > 0).then_some(best)
}

fn json_usize(value: Option<&Value>) -> Option<usize> {
    let value = value?;
    if let Some(n) = value.as_u64() {
        return usize::try_from(n).ok().filter(|n| *n > 0);
    }
    if let Some(n) = value.as_i64() {
        return usize::try_from(n).ok().filter(|n| *n > 0);
    }
    if let Some(n) = value.as_f64() {
        if n.is_finite() && n > 0.0 {
            return Some(n as usize);
        }
    }
    value.as_str().and_then(|s| s.trim().parse::<usize>().ok()).filter(|n| *n > 0)
}

/// Strip Gemini-native `models/` prefixes and reject non-chat ids for the provider.
pub fn normalize_chat_model_id(kind: ProviderKind, model: &str) -> String {
    let trimmed = model.trim();
    let without_prefix = trimmed.strip_prefix("models/").unwrap_or(trimmed).trim();
    let lower = without_prefix.to_ascii_lowercase();
    if kind == ProviderKind::Gemini && (lower.contains("antigravity") || lower.contains("imagen") || lower.contains("veo")) {
        return ProviderKind::Gemini.default_model().to_owned();
    }
    if without_prefix.is_empty() {
        return kind.default_model().to_owned();
    }
    without_prefix.to_owned()
}

async fn list_openai_compatible_models(kind: ProviderKind, base_url: &str, api_key: Option<&str>) -> AgentResult<ModelList> {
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
        models: refine_provider_models(kind, parse_openai_models(&payload)),
    })
}

/// Normalize + provider-specific chat filters on a live `/models` catalog (never a static preset list).
pub fn refine_provider_models(kind: ProviderKind, models: Vec<String>) -> Vec<String> {
    let mut models: Vec<String> = models
        .into_iter()
        .map(|id| normalize_chat_model_id(kind, &id))
        .filter(|id| is_chat_compatible(id))
        .collect();
    models.sort();
    models.dedup();
    if kind == ProviderKind::Nvidia {
        // Prefer likely chat/instruct ids; if that empties the list, keep the chat-compatible catalog.
        let preferred: Vec<String> = models.iter().filter(|id| nvidia_chat_model_likely(id)).cloned().collect();
        if !preferred.is_empty() {
            models = preferred;
        }
        models.sort_by_key(|id| (!nvidia_chat_model_preferred(id), id.clone()));
    }
    models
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
        .filter_map(|entry| entry.get("id").and_then(|id| id.as_str()).map(|id| id.strip_prefix("models/").unwrap_or(id).to_owned()))
        .filter(|id| is_chat_compatible(id))
        .collect();
    models.sort();
    models.dedup();
    models
}

fn is_chat_compatible(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    // Antigravity / media / embed models are listed by some Google catalogs but reject multiturn chat.
    let blocked = [
        "embedding",
        "embed-",
        "whisper",
        "tts-",
        "dall-e",
        "moderation",
        "realtime",
        "audio-",
        "transcribe",
        "image-",
        "imagen",
        "veo-",
        "antigravity",
        "aqa",
        "starcoder",
        "gliner",
        "deplot",
        "fuyu",
        "cosmos-reason",
        "nv-embed",
        "rerank",
    ];
    !blocked.iter().any(|needle| lower.contains(needle))
}

/// NVIDIA `GET /models` includes many registry ids that are not provisioned for `/chat/completions`.
fn nvidia_chat_model_likely(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    if !is_chat_compatible(&lower) {
        return false;
    }
    // Prefer instruct / chat / nemotron / llama / mistral-style chat endpoints.
    lower.contains("instruct")
        || lower.contains("chat")
        || lower.contains("nemotron")
        || lower.contains("llama-3")
        || lower.contains("llama3")
        || lower.contains("mistral")
        || lower.contains("qwen")
        || lower.contains("deepseek")
        || lower.contains("kimi")
        || lower.contains("gemma")
}

fn nvidia_chat_model_preferred(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    lower.contains("llama-3.3") || lower.contains("nemotron") || lower.contains("instruct")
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
                { "id": "models/antigravity-preview-05-2026" },
            ]
        });
        assert_eq!(parse_openai_models(&payload), vec!["gpt-4o-mini".to_owned(), "o4-mini".to_owned()]);
    }

    #[test]
    fn parses_ollama_show_context_length() {
        let payload = json!({
            "model_info": {
                "general.architecture": "qwen4",
                "qwen4.context_length": 1_048_576,
                "qwen4.embedding_length": 2048
            }
        });
        assert_eq!(parse_ollama_context_length(&payload), Some(1_048_576));
        assert_eq!(ollama_native_root("http://10.0.0.1:11434/v1"), Some("http://10.0.0.1:11434".into()));
    }

    #[test]
    fn normalizes_gemini_model_ids() {
        assert_eq!(
            normalize_chat_model_id(ProviderKind::Gemini, "models/gemini-2.5-flash"),
            "gemini-2.5-flash"
        );
        assert_eq!(
            normalize_chat_model_id(ProviderKind::Gemini, "models/antigravity-preview-05-2026"),
            "gemini-2.5-flash"
        );
    }

    #[test]
    fn filters_deprecated_nvidia_catalog_ids() {
        assert!(!is_chat_compatible("bigcode/starcoder2-15b"));
        assert!(nvidia_chat_model_likely("meta/llama-3.3-70b-instruct"));
        assert!(!nvidia_chat_model_likely("bigcode/starcoder2-15b"));
        let refined = refine_provider_models(
            ProviderKind::Nvidia,
            vec![
                "bigcode/starcoder2-15b".into(),
                "meta/llama-3.3-70b-instruct".into(),
                "nvidia/llama-3.3-nemotron-super-49b-v1".into(),
            ],
        );
        assert_eq!(refined[0], "meta/llama-3.3-70b-instruct");
        assert!(!refined.iter().any(|id| id.contains("starcoder")));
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
