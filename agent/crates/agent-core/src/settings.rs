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
    /// Groq OpenAI-compatible inference (`api.groq.com`).
    Groq,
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
            Self::Groq => "groq",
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
            Self::Groq => "Groq",
            Self::OpenCode => "OpenCode",
            Self::Ollama => "Ollama (Local)",
            Self::Vllm => "vLLM / LM Studio (Local)",
            Self::Custom => "Custom / Self-hosted",
        }
    }

    pub fn all() -> &'static [ProviderKind] {
        // Local / self-hosted first so they stay visible in the settings dropdown.
        &[
            Self::Ollama,
            Self::Vllm,
            Self::Custom,
            Self::OpenCode,
            Self::OpenAi,
            Self::Anthropic,
            Self::Gemini,
            Self::OpenRouter,
            Self::Nvidia,
            Self::Groq,
        ]
    }

    pub fn parse(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "openai" => Some(Self::OpenAi),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "gemini" | "google" => Some(Self::Gemini),
            "openrouter" => Some(Self::OpenRouter),
            "nvidia" | "nim" | "nvidia-nim" => Some(Self::Nvidia),
            "groq" => Some(Self::Groq),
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
            Self::Groq => "https://api.groq.com/openai/v1",
            Self::OpenCode => "http://127.0.0.1:4096/v1",
            Self::Ollama => "http://127.0.0.1:11434/v1",
            Self::Vllm => "http://127.0.0.1:8000/v1",
            // Generic OpenAI-compatible gateway (remote vLLM, TGI, llama.cpp server, …).
            Self::Custom => "http://127.0.0.1:8000/v1",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::OpenAi => "gpt-4o-mini",
            Self::Anthropic => "claude-sonnet-4-20250514",
            Self::Gemini => "gemini-2.5-flash",
            Self::OpenRouter => "anthropic/claude-sonnet-4",
            Self::Nvidia => "meta/llama-3.3-70b-instruct",
            Self::Groq => "llama-3.3-70b-versatile",
            Self::OpenCode => "default",
            Self::Ollama => "llama3.2",
            Self::Vllm => "Qwen/Qwen2.5-Coder-7B-Instruct",
            Self::Custom => "my-model",
        }
    }

    /// Offline-mock / documentation hints only. Live UI always loads ids from the provider `/models` API.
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
            Self::Groq => &[
                "llama-3.3-70b-versatile",
                "llama-3.1-8b-instant",
                "openai/gpt-oss-120b",
                "qwen/qwen3-32b",
                "meta-llama/llama-4-scout-17b-16e-instruct",
            ],
            Self::OpenCode => &["default"],
            Self::Ollama => &["llama3.2", "llama3.1", "qwen2.5-coder", "codellama"],
            Self::Vllm => &["Qwen/Qwen2.5-Coder-7B-Instruct", "Qwen/Qwen2.5-Coder-32B-Instruct", "deepseek-ai/DeepSeek-Coder-V2-Lite-Instruct"],
            Self::Custom => &["my-model"],
        }
    }

    /// Preferred environment variable for this provider's API key (never persisted).
    /// Names are provider-specific so `.env` makes clear which key is which.
    pub fn default_api_key_env(self) -> &'static str {
        match self {
            Self::OpenAi => "OPENAI_API_KEY",
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
            Self::OpenRouter => "OPENROUTER_API_KEY",
            Self::Nvidia => "NVIDIA_API_KEY",
            Self::Groq => "GROQ_API_KEY",
            Self::OpenCode => "OPENCODE_API_KEY",
            Self::Ollama => "OLLAMA_API_KEY",
            Self::Vllm => "VLLM_API_KEY",
            Self::Custom => "CUSTOM_LLM_API_KEY",
        }
    }

    /// Local / self-hosted OpenAI-compatible servers (key is optional).
    pub fn is_local_openai_compatible(self) -> bool {
        matches!(self, Self::Ollama | Self::Vllm | Self::Custom | Self::OpenCode)
    }

    pub fn needs_api_key(self) -> bool {
        !self.is_local_openai_compatible()
    }

    /// Show the optional API-key field (blank is fine for most local servers).
    pub fn shows_optional_api_key(self) -> bool {
        self.is_local_openai_compatible()
    }

    pub fn shows_base_url(self) -> bool {
        self.is_local_openai_compatible()
    }
}

/// Grow the step budget for large trees so multi-file work does not stop early.
/// Scans at most a few thousand entries and skips common build/vendor dirs.
pub fn scale_max_steps_for_workspace(base: usize, workspace_root: &Path) -> usize {
    let files = estimate_workspace_file_count(workspace_root, 4_000);
    // +1 step per ~40 tracked files, up to +128.
    let bonus = (files / 40).min(128);
    (base.saturating_add(bonus)).clamp(base, max_steps_ceiling())
}

fn estimate_workspace_file_count(root: &Path, limit: usize) -> usize {
    let skip = [
        ".git", "node_modules", "target", "dist", "build", ".next", "vendor", "__pycache__", ".venv", "venv",
    ];
    let mut count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') && name != ".orca" && name != ".cursor" {
                // Keep scanning .orca/.cursor lightly; skip other dotdirs.
                if path.is_dir() && name != ".orca" && name != ".cursor" {
                    continue;
                }
            }
            if path.is_dir() {
                if skip.iter().any(|s| name.eq_ignore_ascii_case(s)) {
                    continue;
                }
                stack.push(path);
            } else {
                count += 1;
                if count >= limit {
                    return count;
                }
            }
        }
    }
    count
}

/// Normalize a pasted OpenAI-compatible URL down to the `/v1` (or host) root used by chat + `/models`.
/// Accepts `…/v1`, `…/v1/`, `…/v1/chat/completions`, or a bare origin.
pub fn normalize_openai_compatible_base_url(url: &str) -> String {
    let mut base = url.trim().trim_end_matches('/').to_owned();
    for suffix in ["/chat/completions", "/completions", "/models"] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped.trim_end_matches('/').to_owned();
            break;
        }
    }
    base
}

/// Cursor-compatible Source Control preferences (REA: `autoRunBugbotOnCommit`, `attributeCommitsToAgent`, …).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SourceControlSettings {
    /// `reviewCursor` (Origin), `github`, `graphite`, or `team_default`.
    #[serde(default = "default_review_provider")]
    pub review_provider: String,
    /// `inApp` or `externalBrowser`.
    #[serde(default = "default_pr_link_destination")]
    pub pr_link_destination: String,
    /// Start Agent Review automatically after each commit.
    #[serde(default)]
    pub auto_run_bugbot_on_commit: bool,
    #[serde(default = "default_true")]
    pub bugbot_include_submodules: bool,
    #[serde(default = "default_true")]
    pub bugbot_include_untracked_files: bool,
    /// When true, Default Approach is Deep; otherwise Quick.
    #[serde(default)]
    pub bugbot_deep_review_default: bool,
    /// Append `Co-authored-by: Orca <orca@orrrcsvs.dev>` on agent commits.
    #[serde(default = "default_true")]
    pub attribute_commits_to_agent: bool,
    /// Mark pull requests as made with Orca / ORRRCSVS.
    #[serde(default = "default_true")]
    pub attribute_prs_to_agent: bool,
    /// Prefix for new Agent branches (e.g. `orca/`).
    #[serde(default = "default_agent_branch_prefix")]
    pub agent_branch_prefix: String,
    /// Clean up stale agent worktrees automatically.
    #[serde(default = "default_true")]
    pub worktree_cleanup: bool,
    #[serde(default = "default_max_worktrees")]
    pub max_worktrees: usize,
    /// Soft cap on total agent worktree disk use (0 = no cap shown as Unlimited).
    #[serde(default)]
    pub max_worktree_size_gb: f32,
}

fn default_review_provider() -> String {
    "github".into()
}

fn default_pr_link_destination() -> String {
    "inApp".into()
}

fn default_agent_branch_prefix() -> String {
    "orca/".into()
}

fn default_max_worktrees() -> usize {
    20
}

impl Default for SourceControlSettings {
    fn default() -> Self {
        Self {
            review_provider: default_review_provider(),
            pr_link_destination: default_pr_link_destination(),
            auto_run_bugbot_on_commit: false,
            bugbot_include_submodules: true,
            bugbot_include_untracked_files: true,
            bugbot_deep_review_default: false,
            attribute_commits_to_agent: true,
            attribute_prs_to_agent: true,
            agent_branch_prefix: default_agent_branch_prefix(),
            worktree_cleanup: true,
            max_worktrees: default_max_worktrees(),
            max_worktree_size_gb: 0.0,
        }
    }
}

impl SourceControlSettings {
    /// Trailer to append when `attribute_commits_to_agent` is on.
    pub fn commit_coauthor_trailer(&self) -> Option<&'static str> {
        self.attribute_commits_to_agent
            .then_some("Co-authored-by: Orca <orca@orrrcsvs.dev>")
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
    /// Max model/tool rounds per turn. Soft-stops with a continue hint (does not wipe progress).
    #[serde(default = "default_max_steps")]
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
    /// After the agent writes a file, run Format Document (Silent) when a provider exists.
    #[serde(default = "default_true")]
    pub format_on_write: bool,
    /// Before a turn, if intent heuristics disagree with the current mode, ask before switching.
    #[serde(default = "default_true")]
    pub suggest_mode: bool,
    /// Cursor-compatible Source Control / PR / Agent Review preferences.
    #[serde(default)]
    pub source_control: SourceControlSettings,
}

fn default_true() -> bool {
    true
}

/// Default step budget sized for multi-file / large-repo agent turns.
pub fn default_max_steps() -> usize {
    96
}

/// Hard ceiling so a runaway loop cannot burn unbounded tokens.
pub fn max_steps_ceiling() -> usize {
    256
}

impl Default for AgentSettings {
    fn default() -> Self {
        // Privacy-local by default (C5): local OpenAI-compatible endpoint first; cloud is opt-in.
        Self {
            provider: ProviderKind::Ollama,
            default_mode: AgentMode::Agent,
            model: ProviderKind::Ollama.default_model().into(),
            api_base_url: ProviderKind::Ollama.default_base_url().into(),
            api_key_env: ProviderKind::Ollama.default_api_key_env().into(),
            max_steps: default_max_steps(),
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
            format_on_write: true,
            suggest_mode: true,
            source_control: SourceControlSettings::default(),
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

    /// Normalize a pasted base URL (strip `/chat/completions`, trailing slash) before save/use.
    pub fn set_api_base_url(&mut self, url: impl Into<String>) {
        self.api_base_url = normalize_openai_compatible_base_url(&url.into());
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
        let mut settings: Self = serde_json::from_str(&text).unwrap_or_default();
        // Legacy installs used 16 steps, which stops mid-task on large repos — lift to the new default.
        if settings.max_steps > 0 && settings.max_steps < 32 {
            settings.max_steps = default_max_steps();
        }
        if settings.max_steps == 0 {
            settings.max_steps = default_max_steps();
        }
        settings.max_steps = settings.max_steps.min(max_steps_ceiling());
        // Merge Cursor/ORR permissions.json next to the user home (`.cursor/permissions.json` or `.orca/permissions.json`).
        for candidate in [
            user_home.join("permissions.json"),
            user_home.join(".cursor").join("permissions.json"),
            user_home.join(".orca").join("permissions.json"),
        ] {
            if let Some(policy) = crate::permissions::PermissionPolicy::load_file(&candidate) {
                settings.permissions.merge_cursor(policy);
                break;
            }
        }
        settings
    }

    /// Step budget for a turn, scaled up for larger workspaces (capped).
    pub fn effective_max_steps(&self, workspace_root: &Path) -> usize {
        scale_max_steps_for_workspace(self.max_steps.max(1), workspace_root)
    }

    /// Overlay project-level Cursor permissions from the workspace (`.cursor/permissions.json` or `.orca/permissions.json`).
    pub fn with_workspace_permissions(mut self, workspace_root: &Path) -> Self {
        for candidate in [
            workspace_root.join(".orca").join("permissions.json"),
            workspace_root.join(".cursor").join("permissions.json"),
            workspace_root.join("permissions.json"),
        ] {
            if let Some(policy) = crate::permissions::PermissionPolicy::load_file(&candidate) {
                self.permissions.merge_cursor(policy);
                break;
            }
        }
        self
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
            | ProviderKind::Groq
            | ProviderKind::OpenCode
            | ProviderKind::Ollama
            | ProviderKind::Vllm
            | ProviderKind::Custom => {
                let model = crate::models::normalize_chat_model_id(kind, model);
                let base = normalize_openai_compatible_base_url(base_url);
                // Self-hosted servers usually have no tool parser; Orca runs tools in-process via text protocol.
                let native_tools = !kind.is_local_openai_compatible();
                Arc::new(OpenAiCompatibleProvider::with_native_tools(base, model, api_key, native_tools))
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
        settings.source_control.auto_run_bugbot_on_commit = true;
        settings.source_control.review_provider = "graphite".into();
        settings.source_control.agent_branch_prefix = "feat/".into();
        settings.save(&dir).unwrap();
        let loaded = AgentSettings::load(&dir);
        assert_eq!(loaded.provider, ProviderKind::Anthropic);
        assert_eq!(loaded.model, "claude-test");
        assert!(loaded.source_control.auto_run_bugbot_on_commit);
        assert_eq!(loaded.source_control.review_provider, "graphite");
        assert_eq!(loaded.source_control.agent_branch_prefix, "feat/");
        assert_eq!(
            loaded.source_control.commit_coauthor_trailer(),
            Some("Co-authored-by: Orca <orca@orrrcsvs.dev>")
        );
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

    #[test]
    fn each_provider_has_a_distinct_api_key_env_name() {
        assert_eq!(ProviderKind::OpenAi.default_api_key_env(), "OPENAI_API_KEY");
        assert_eq!(ProviderKind::Anthropic.default_api_key_env(), "ANTHROPIC_API_KEY");
        assert_eq!(ProviderKind::Gemini.default_api_key_env(), "GEMINI_API_KEY");
        assert_eq!(ProviderKind::OpenRouter.default_api_key_env(), "OPENROUTER_API_KEY");
        assert_eq!(ProviderKind::Nvidia.default_api_key_env(), "NVIDIA_API_KEY");
        assert_eq!(ProviderKind::Groq.default_api_key_env(), "GROQ_API_KEY");
        assert_eq!(ProviderKind::OpenCode.default_api_key_env(), "OPENCODE_API_KEY");
        assert_eq!(ProviderKind::Custom.default_api_key_env(), "CUSTOM_LLM_API_KEY");
        let names: Vec<_> = ProviderKind::all().iter().map(|p| p.default_api_key_env()).collect();
        let unique: std::collections::BTreeSet<_> = names.iter().copied().collect();
        assert_eq!(unique.len(), names.len(), "API key env names must be unique per provider");
    }

    #[test]
    fn groq_catalog_defaults() {
        assert_eq!(ProviderKind::parse("groq"), Some(ProviderKind::Groq));
        assert_eq!(ProviderKind::Groq.default_base_url(), "https://api.groq.com/openai/v1");
        assert_eq!(ProviderKind::Groq.default_model(), "llama-3.3-70b-versatile");
        assert!(ProviderKind::all().contains(&ProviderKind::Groq));
    }

    #[test]
    fn custom_self_hosted_needs_no_api_key() {
        assert!(!ProviderKind::Custom.needs_api_key());
        assert!(ProviderKind::Custom.shows_base_url());
        assert!(ProviderKind::Custom.is_local_openai_compatible());
        assert!(!ProviderKind::Ollama.needs_api_key());
        assert!(!ProviderKind::Vllm.needs_api_key());
    }

    #[test]
    fn normalizes_pasted_openai_compatible_urls() {
        assert_eq!(
            normalize_openai_compatible_base_url("http://127.0.0.1:8000/v1/chat/completions"),
            "http://127.0.0.1:8000/v1"
        );
        assert_eq!(
            normalize_openai_compatible_base_url("http://host:11434/v1/"),
            "http://host:11434/v1"
        );
        assert_eq!(
            normalize_openai_compatible_base_url("http://host:8000/v1/models"),
            "http://host:8000/v1"
        );
    }

    #[test]
    fn lifts_legacy_sixteen_step_budget_on_load() {
        let dir = std::env::temp_dir().join(format!("orca-agent-steps-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("orca-agent.json");
        std::fs::write(
            &path,
            r#"{"provider":"ollama","default_mode":"agent","model":"x","api_base_url":"http://127.0.0.1:11434/v1","api_key_env":"OLLAMA_API_KEY","max_steps":16,"context_token_budget":8000,"path_policy":{"protected_prefixes":[],"on_write":"warn"}}"#,
        )
        .unwrap();
        let loaded = AgentSettings::load(&dir);
        assert_eq!(loaded.max_steps, default_max_steps());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scales_step_budget_for_large_workspaces() {
        let dir = std::env::temp_dir().join(format!("orca-agent-scale-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        for i in 0..120 {
            std::fs::write(dir.join("src").join(format!("f{i}.rs")), "fn x() {}\n").unwrap();
        }
        let scaled = scale_max_steps_for_workspace(96, &dir);
        assert!(scaled > 96, "expected bonus for ~120 files, got {scaled}");
        assert!(scaled <= max_steps_ceiling());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
