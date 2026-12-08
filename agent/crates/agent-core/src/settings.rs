//! Agent settings (A10). API keys are never stored here — only provider/model/base URL.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{AgentError, AgentResult};
use crate::mode::AgentMode;
use crate::policy::{PathPolicy, ProtectedAction};
use crate::provider::{AnthropicProvider, FallbackProvider, MockProvider, OpenAiCompatibleProvider, Provider};

/// Built-in provider catalog (Orca as HTTP wrapper — no CLI spawn).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    OpenAi,
    Anthropic,
    Gemini,
    OpenRouter,
    /// NVIDIA NIM / build.nvidia.com hosted OpenAI-compatible API.
    Nvidia,
    OpenCode,
    Ollama,
    Vllm,
    Custom,
}

impl ProviderKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::OpenRouter => "openrouter",
            Self::Nvidia => "nvidia",
            Self::OpenCode => "opencode",
            Self::Ollama => "ollama",
            Self::Vllm => "vllm",
            Self::Custom => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic (Claude)",
            Self::Gemini => "Google Gemini",
            Self::OpenRouter => "OpenRouter",
            Self::Nvidia => "NVIDIA NIM",
            Self::OpenCode => "OpenCode",
            Self::Ollama => "Ollama (Local)",
            Self::Vllm => "vLLM / LM Studio (Local)",
            Self::Custom => "Custom (OpenAI-compatible)",
        }
    }

    pub fn all() -> &'static [ProviderKind] {
        &[
            Self::OpenAi,
            Self::Anthropic,
            Self::Gemini,
            Self::OpenRouter,
            Self::Nvidia,
            Self::Ollama,
            Self::Vllm,
            Self::OpenCode,
            Self::Custom,
        ]
    }

    pub fn parse(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "openai" => Some(Self::OpenAi),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "gemini" | "google" => Some(Self::Gemini),
            "openrouter" => Some(Self::OpenRouter),
            "nvidia" | "nim" | "nvidia-nim" => Some(Self::Nvidia),
            "opencode" => Some(Self::OpenCode),
            "ollama" => Some(Self::Ollama),
            "vllm" | "lmstudio" => Some(Self::Vllm),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Gemini => "https://generativelanguage.googleapis.com/v1beta/openai",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Nvidia => "https://integrate.api.nvidia.com/v1",
            Self::OpenCode => "http://127.0.0.1:4096/v1",
            Self::Ollama => "http://127.0.0.1:11434/v1",
            Self::Vllm => "http://127.0.0.1:8000/v1",
            Self::Custom => "https://api.openai.com/v1",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::OpenAi => "gpt-4o-mini",
            Self::Anthropic => "claude-sonnet-4-20250514",
            Self::Gemini => "gemini-2.5-flash",
            Self::OpenRouter => "anthropic/claude-sonnet-4",
            Self::Nvidia => "meta/llama-3.3-70b-instruct",
            Self::OpenCode => "default",
            Self::Ollama => "llama3.2",
            Self::Vllm => "Qwen/Qwen2.5-Coder-7B-Instruct",
            Self::Custom => "gpt-4o-mini",
        }
    }

    /// Suggested model ids for the settings dropdown (custom free-text always allowed).
    pub fn preset_models(self) -> &'static [&'static str] {
        match self {
            Self::OpenAi => &["gpt-4o-mini", "gpt-4o", "o4-mini", "gpt-4.1-mini"],
            Self::Anthropic => &["claude-sonnet-4-20250514", "claude-opus-4-20250514", "claude-haiku-4-20250414"],
            Self::Gemini => &["gemini-2.5-flash", "gemini-2.5-pro", "gemini-2.0-flash"],
            Self::OpenRouter => &["anthropic/claude-sonnet-4", "openai/gpt-4.1", "google/gemini-2.5-pro", "deepseek/deepseek-chat-v3-0324"],
            Self::Nvidia => &[
                "meta/llama-3.3-70b-instruct",
                "nvidia/llama-3.3-nemotron-super-49b-v1",
                "meta/llama-3.1-70b-instruct",
                "nvidia/nemotron-3-super-120b-a12b",
                "mistralai/mistral-nemotron",
            ],
            Self::OpenCode => &["default"],
            Self::Ollama => &["llama3.2", "llama3.1", "qwen2.5-coder", "codellama"],
            Self::Vllm => &["Qwen/Qwen2.5-Coder-7B-Instruct", "Qwen/Qwen2.5-Coder-32B-Instruct", "deepseek-ai/DeepSeek-Coder-V2-Lite-Instruct"],
            Self::Custom => &["gpt-4o-mini"],
        }
    }

    /// Preferred environment variable for this provider's API key (never persisted).
    pub fn default_api_key_env(self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA_API_KEY",
            _ => "ORR_AGENT_API_KEY",
        }
    }

    pub fn needs_api_key(self) -> bool {
        !matches!(self, Self::Ollama | Self::Vllm)
    }

    pub fn shows_base_url(self) -> bool {
        matches!(self, Self::OpenCode | Self::Custom | Self::Ollama | Self::Vllm)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentSettings {
    #[serde(default)]
    pub provider: ProviderKind,
    pub default_mode: AgentMode,
    pub model: String,
    /// Provider base URL (OpenAI-compatible `/v1` or Anthropic host root).
    pub api_base_url: String,
    /// Name of the environment variable that can supply the API key (value never persisted).
    pub api_key_env: String,
    pub max_steps: usize,
    pub context_token_budget: usize,
    pub path_policy: PathPolicy,
    pub tool_allowlist: Option<Vec<String>>,
    /// Explicit offline mock (settings UI). When false, live providers are used if a key is available.
    #[serde(default)]
    pub use_mock: bool,
    /// The model's context window in tokens, for the context usage gauge; 0 picks one from the provider and model.
    #[serde(default)]
    pub context_window: usize,
    /// Optional fallback provider (e.g. local Ollama/vLLM when cloud is unreachable).
    #[serde(default)]
    pub fallback_provider: Option<ProviderKind>,
    /// Optional model override when failing over to `fallback_provider`.
    #[serde(default)]
    pub fallback_model: Option<String>,
    /// Model per multi-agent role (`planner`, `research`, `frontend`, `backend`, `testing`, `debugging`, `reviewer`).
    /// A role without an entry uses `model`.
    #[serde(default)]
    pub role_models: std::collections::BTreeMap<String, String>,
    /// Standing permission choices: the web domains `web_fetch` may read without a prompt.
    #[serde(default)]
    pub permissions: crate::permissions::PermissionPolicy,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            provider: ProviderKind::OpenAi,
            default_mode: AgentMode::Agent,
            model: ProviderKind::OpenAi.default_model().into(),
            api_base_url: ProviderKind::OpenAi.default_base_url().into(),
            api_key_env: "ORR_AGENT_API_KEY".into(),
            max_steps: 16,
            context_token_budget: 8_000,
            path_policy: PathPolicy {
                on_write: ProtectedAction::Warn,
                ..PathPolicy::default()
            },
            tool_allowlist: None,
            use_mock: false,
            context_window: 0,
            fallback_provider: None,
            fallback_model: None,
            role_models: std::collections::BTreeMap::new(),
            permissions: crate::permissions::PermissionPolicy::default(),
        }
    }
}

impl AgentSettings {
    /// Local-first defaults (Ollama OpenAI-compatible endpoint).
    /// `context_window`, or the provider's usual window when it is 0.
    pub fn effective_context_window(&self) -> usize {
        if self.context_window > 0 { self.context_window } else { crate::context_usage::default_context_window(self.provider, &self.model) }
    }

    pub fn local_ollama() -> Self {
        Self {
            provider: ProviderKind::Ollama,
            model: ProviderKind::Ollama.default_model().into(),
            api_base_url: ProviderKind::Ollama.default_base_url().into(),
            ..Self::default()
        }
    }

    pub fn apply_provider_defaults(&mut self, provider: ProviderKind) {
        self.provider = provider;
        self.model = provider.default_model().into();
        self.api_base_url = provider.default_base_url().into();
        self.api_key_env = provider.default_api_key_env().into();
    }

    pub fn api_key_from_env(&self) -> Option<String> {
        std::env::var(&self.api_key_env).ok().filter(|value| !value.is_empty())
    }

    /// Non-secret config path: `<userHome>/orca-agent.json` (e.g. `~/.orca/User/orca-agent.json`).
    pub fn config_path(user_home: &Path) -> PathBuf {
        user_home.join("orca-agent.json")
    }

    pub fn load(user_home: &Path) -> Self {
        let path = Self::config_path(user_home);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self, user_home: &Path) -> AgentResult<()> {
        let path = Self::config_path(user_home);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| AgentError::Provider(format!("create {}: {error}", parent.display())))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|error| AgentError::Provider(error.to_string()))?;
        std::fs::write(&path, text).map_err(|error| AgentError::Provider(format!("write {}: {error}", path.display())))?;
        Ok(())
    }

    /// Build a provider from settings + an in-memory API key (from secret store or env).
    pub fn build_provider(&self, api_key: Option<String>) -> Arc<dyn Provider> {
        if self.use_mock {
            return Arc::new(MockProvider { model: self.model.clone() });
        }
        let primary: Arc<dyn Provider> = Self::provider_for(self.provider, &self.api_base_url, &self.model, api_key);
        if let Some(fb_kind) = self.fallback_provider.filter(|fb| *fb != self.provider) {
            let fb_model = self
                .fallback_model
                .clone()
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| fb_kind.default_model().to_owned());
            let fallback = Self::provider_for(fb_kind, fb_kind.default_base_url(), &fb_model, None);
            return Arc::new(FallbackProvider::new(primary, fallback, Some(fb_model)));
        }
        primary
    }

    fn provider_for(kind: ProviderKind, base_url: &str, model: &str, api_key: Option<String>) -> Arc<dyn Provider> {
        match kind {
            ProviderKind::Anthropic => Arc::new(AnthropicProvider::new(base_url.to_owned(), model.to_owned(), api_key)),
            ProviderKind::OpenAi
            | ProviderKind::Gemini
            | ProviderKind::OpenRouter
            | ProviderKind::Nvidia
            | ProviderKind::OpenCode
            | ProviderKind::Ollama
            | ProviderKind::Vllm
            | ProviderKind::Custom => Arc::new(OpenAiCompatibleProvider::new(base_url.to_owned(), model.to_owned(), api_key)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_config_without_secrets() {
        let dir = std::env::temp_dir().join(format!("orca-agent-settings-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = AgentSettings::default();
        settings.provider = ProviderKind::Anthropic;
        settings.apply_provider_defaults(ProviderKind::Anthropic);
        settings.model = "claude-test".into();
        settings.save(&dir).unwrap();
        let loaded = AgentSettings::load(&dir);
        assert_eq!(loaded.provider, ProviderKind::Anthropic);
        assert_eq!(loaded.model, "claude-test");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nvidia_nim_catalog_defaults() {
        assert_eq!(ProviderKind::parse("nvidia"), Some(ProviderKind::Nvidia));
        assert_eq!(ProviderKind::parse("NIM"), Some(ProviderKind::Nvidia));
        assert_eq!(ProviderKind::Nvidia.id(), "nvidia");
        assert_eq!(
            ProviderKind::Nvidia.default_base_url(),
            "https://integrate.api.nvidia.com/v1"
        );
        assert_eq!(ProviderKind::Nvidia.default_api_key_env(), "NVIDIA_API_KEY");
        assert!(ProviderKind::Nvidia.needs_api_key());
        assert!(ProviderKind::all().contains(&ProviderKind::Nvidia));
        let mut settings = AgentSettings::default();
        settings.apply_provider_defaults(ProviderKind::Nvidia);
        assert_eq!(settings.api_base_url, "https://integrate.api.nvidia.com/v1");
        assert_eq!(settings.api_key_env, "NVIDIA_API_KEY");
        assert_eq!(settings.model, "meta/llama-3.3-70b-instruct");
    }
}
