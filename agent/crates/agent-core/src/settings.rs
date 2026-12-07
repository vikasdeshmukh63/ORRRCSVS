//! Agent settings (A10). API keys are never stored here — only provider/model/base URL.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{AgentError, AgentResult};
use crate::mode::AgentMode;
use crate::policy::{PathPolicy, ProtectedAction};
use crate::provider::{AnthropicProvider, MockProvider, OpenAiCompatibleProvider, Provider};

/// Built-in provider catalog (Orca as HTTP wrapper — no CLI spawn).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    OpenAi,
    Anthropic,
    OpenCode,
    Ollama,
    Custom,
}

impl ProviderKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::OpenCode => "opencode",
            Self::Ollama => "ollama",
            Self::Custom => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic (Claude)",
            Self::OpenCode => "OpenCode",
            Self::Ollama => "Ollama",
            Self::Custom => "Custom (OpenAI-compatible)",
        }
    }

    pub fn all() -> &'static [ProviderKind] {
        &[Self::OpenAi, Self::Anthropic, Self::OpenCode, Self::Ollama, Self::Custom]
    }

    pub fn parse(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "openai" => Some(Self::OpenAi),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "opencode" => Some(Self::OpenCode),
            "ollama" => Some(Self::Ollama),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::OpenCode => "http://127.0.0.1:4096/v1",
            Self::Ollama => "http://127.0.0.1:11434/v1",
            Self::Custom => "https://api.openai.com/v1",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::OpenAi => "gpt-4o-mini",
            Self::Anthropic => "claude-sonnet-4-20250514",
            Self::OpenCode => "default",
            Self::Ollama => "llama3.2",
            Self::Custom => "gpt-4o-mini",
        }
    }

    /// Suggested model ids for the settings dropdown (custom free-text always allowed).
    pub fn preset_models(self) -> &'static [&'static str] {
        match self {
            Self::OpenAi => &["gpt-4o-mini", "gpt-4o", "o4-mini", "gpt-4.1-mini"],
            Self::Anthropic => &["claude-sonnet-4-20250514", "claude-opus-4-20250514", "claude-haiku-4-20250414"],
            Self::OpenCode => &["default"],
            Self::Ollama => &["llama3.2", "llama3.1", "qwen2.5-coder", "codellama"],
            Self::Custom => &["gpt-4o-mini"],
        }
    }

    pub fn needs_api_key(self) -> bool {
        !matches!(self, Self::Ollama)
    }

    pub fn shows_base_url(self) -> bool {
        matches!(self, Self::OpenCode | Self::Custom | Self::Ollama)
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
        match self.provider {
            ProviderKind::Anthropic => Arc::new(AnthropicProvider::new(self.api_base_url.clone(), self.model.clone(), api_key)),
            ProviderKind::OpenAi | ProviderKind::OpenCode | ProviderKind::Ollama | ProviderKind::Custom => {
                Arc::new(OpenAiCompatibleProvider::new(self.api_base_url.clone(), self.model.clone(), api_key))
            }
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
}
