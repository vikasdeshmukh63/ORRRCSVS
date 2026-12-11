//! Orca Agent settings panel: Cursor-like categories (Connection, Models, Source Control, …).

use std::path::Path;
use std::sync::Arc;
use std::thread;

use agent_core::{
    list_provider_models, probe_model_context_window, AgentSettings, Provider, ProviderKind, SourceControlSettings,
};
use futures::StreamExt;
use gpui::{
    App, Context, FocusHandle, InteractiveElement, IntoElement, MouseButton, ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    Window, div, prelude::*, px,
};

use super::Workbench;
use super::input_box_view::{InputId, InputLook, InputView};
use crate::commands::Outcome;
use crate::input_box::InputBox;
use crate::user_data_profile::UserDataProfilesService;
use crate::workbench::agent_secrets;

pub(crate) const OPEN_AGENT_SETTINGS_COMMAND: &str = "orr.workbench.action.openAgentSettings";
pub(crate) const SAVE_AGENT_SETTINGS_COMMAND: &str = "orr.workbench.action.saveAgentSettings";
pub(crate) const CLOSE_AGENT_SETTINGS_COMMAND: &str = "orr.workbench.action.closeAgentSettings";
pub(crate) const CLEAR_AGENT_KEY_COMMAND: &str = "orr.workbench.action.clearAgentApiKey";
pub(crate) const FETCH_AGENT_MODELS_COMMAND: &str = "orr.workbench.action.fetchAgentModels";

/// Public YepAPI site — users create / copy their own `yep_sk_…` key here.
pub(crate) const YEPAPI_HOME_URL: &str = "https://www.yepapi.com/";
pub(crate) const YEPAPI_DOCS_URL: &str = "https://docs.yepapi.com/";
pub(crate) const YEPAPI_MCP_DOCS_URL: &str = "https://docs.yepapi.com/ai-agents/mcp-server";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ModelsFetchState {
    #[default]
    Idle,
    Checking,
    Ok,
    Failed,
}

/// Top-level categories in the Agent Settings panel (Cursor-like left nav).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum AgentSettingsSection {
    #[default]
    General,
    Connection,
    Model,
    SourceControl,
    Behavior,
    Integrations,
}

impl AgentSettingsSection {
    fn all() -> &'static [AgentSettingsSection] {
        &[
            Self::General,
            Self::Connection,
            Self::Model,
            Self::SourceControl,
            Self::Behavior,
            Self::Integrations,
        ]
    }

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Connection => "Agents",
            Self::Model => "Models",
            Self::SourceControl => "Source Control",
            Self::Behavior => "Behavior",
            Self::Integrations => "Browser & Network",
        }
    }

    fn group(self) -> &'static str {
        match self {
            Self::General => "Workspace",
            Self::Connection | Self::Model | Self::SourceControl | Self::Behavior => "Agent",
            Self::Integrations => "Advanced",
        }
    }
}

pub(crate) struct AgentSettingsForm {
    pub open: bool,
    pub section: AgentSettingsSection,
    pub provider: ProviderKind,
    pub use_mock: bool,
    pub key_saved: bool,
    pub status: SharedString,
    pub api_key: InputBox,
    pub api_key_view: InputView,
    pub api_key_focus: FocusHandle,
    pub model: InputBox,
    pub model_view: InputView,
    pub model_focus: FocusHandle,
    pub base_url: InputBox,
    pub base_url_view: InputView,
    pub base_url_focus: FocusHandle,
    /// MCP servers listed for enable/disable toggles (B7).
    pub mcp_servers: Vec<agent_mcp::McpServerListing>,
    /// Models returned by the last successful provider probe.
    pub fetched_models: Vec<String>,
    pub fetch_state: ModelsFetchState,
    /// Generation counter so stale probe replies are ignored.
    pub fetch_generation: u64,
    /// YepAPI integration (optional tool provider).
    pub yepapi_enabled: bool,
    pub yepapi_key_saved: bool,
    pub yepapi_status: SharedString,
    pub yepapi_balance: SharedString,
    pub yepapi_transport: SharedString,
    pub yepapi_spent: SharedString,
    /// Catalog rows for per-tool toggles: (stable_id, mcp_name, category, enabled).
    pub yepapi_tools: Vec<(SharedString, SharedString, SharedString, bool)>,
    pub yepapi_key: InputBox,
    pub yepapi_key_view: InputView,
    pub yepapi_key_focus: FocusHandle,
    /// Max model/tool rounds per chat turn (scaled up further for large workspaces at run time).
    pub max_steps: usize,
    /// Context window override in tokens (`0` = Auto from provider/model heuristics or last probe).
    pub context_window: usize,
    /// Last successful probe from the provider (Ollama `/api/show`, etc.).
    pub detected_context_window: Option<usize>,
    pub provider_menu_open: bool,
    pub model_menu_open: bool,
    /// Vertical scroll for the open provider / model option lists.
    pub provider_menu_scroll: ScrollHandle,
    pub model_menu_scroll: ScrollHandle,
    pub mcp_list_scroll: ScrollHandle,
    pub yepapi_tools_scroll: ScrollHandle,
    /// Main settings content pane (native overflow — nested menus can receive the wheel).
    pub content_scroll: ScrollHandle,
}

impl AgentSettingsForm {
    pub fn new(cx: &mut gpui::App) -> Self {
        Self {
            open: false,
            section: AgentSettingsSection::Connection,
            provider: ProviderKind::Ollama,
            use_mock: false,
            key_saved: false,
            status: SharedString::default(),
            api_key: InputBox::default(),
            api_key_view: InputView::default(),
            api_key_focus: cx.focus_handle().tab_stop(true),
            model: InputBox::default(),
            model_view: InputView::default(),
            model_focus: cx.focus_handle().tab_stop(true),
            base_url: InputBox::default(),
            base_url_view: InputView::default(),
            base_url_focus: cx.focus_handle().tab_stop(true),
            mcp_servers: Vec::new(),
            fetched_models: Vec::new(),
            fetch_state: ModelsFetchState::Idle,
            fetch_generation: 0,
            yepapi_enabled: false,
            yepapi_key_saved: false,
            yepapi_status: SharedString::default(),
            yepapi_balance: SharedString::default(),
            yepapi_transport: "mcp".into(),
            yepapi_spent: SharedString::default(),
            yepapi_tools: Vec::new(),
            yepapi_key: InputBox::default(),
            yepapi_key_view: InputView::default(),
            yepapi_key_focus: cx.focus_handle().tab_stop(true),
            max_steps: agent_core::default_max_steps(),
            context_window: 0,
            detected_context_window: None,
            provider_menu_open: false,
            model_menu_open: false,
            provider_menu_scroll: ScrollHandle::new(),
            model_menu_scroll: ScrollHandle::new(),
            mcp_list_scroll: ScrollHandle::new(),
            yepapi_tools_scroll: ScrollHandle::new(),
            content_scroll: ScrollHandle::new(),
        }
    }

    fn reset_models(&mut self) {
        self.fetched_models.clear();
        self.fetch_state = ModelsFetchState::Idle;
    }
}

/// Load settings + secret/env key and build the HTTP (or mock) provider for a turn.
pub(crate) fn resolve_agent_runtime(user_home: &Path) -> Result<(AgentSettings, Arc<dyn Provider>), String> {
    let settings = AgentSettings::load(user_home);
    if settings.use_mock {
        return Ok((settings.clone(), settings.build_provider(None)));
    }
    let key = agent_secrets::resolve_api_key(settings.provider.id(), &settings.api_key_env);
    if settings.provider.needs_api_key() && key.is_none() {
        return Err(format!(
            "No API key for {}. Open Agent Settings (gear) and paste a key, or set {} in .env.",
            settings.provider.label(),
            settings.provider.default_api_key_env()
        ));
    }
    Ok((settings.clone(), settings.build_provider(key)))
}

impl Workbench {
    pub(super) fn register_agent_settings_commands(&mut self) {
        self.commands.register(OPEN_AGENT_SETTINGS_COMMAND, |workbench, _, window, cx| {
            workbench.open_agent_settings(window, cx);
            Outcome::done()
        });
        self.commands.register(CLOSE_AGENT_SETTINGS_COMMAND, |workbench, _, _, cx| {
            workbench.agent_chat.settings.open = false;
            cx.notify();
            Outcome::done()
        });
        self.commands.register(SAVE_AGENT_SETTINGS_COMMAND, |workbench, _, window, cx| {
            workbench.save_agent_settings(window, cx);
            Outcome::done()
        });
        self.commands.register(CLEAR_AGENT_KEY_COMMAND, |workbench, _, _, cx| {
            let provider = workbench.agent_chat.settings.provider;
            if let Err(error) = agent_secrets::delete(provider.id()) {
                workbench.agent_chat.settings.status = format!("Clear failed: {error}").into();
            } else {
                workbench.agent_chat.settings.api_key.set_value(String::new());
                workbench.agent_chat.settings.key_saved = false;
                workbench.agent_chat.settings.reset_models();
                workbench.agent_chat.settings.status = "API key cleared — fetch models again after adding a key".into();
            }
            cx.notify();
            Outcome::done()
        });
        self.commands.register(FETCH_AGENT_MODELS_COMMAND, |workbench, _, window, cx| {
            workbench.probe_agent_provider(window, cx);
            Outcome::done()
        });
    }

    pub(super) fn agent_user_home(&self, cx: &App) -> std::path::PathBuf {
        cx.try_global::<UserDataProfilesService>()
            .map(|svc| svc.profiles.default_profile().location.clone())
            .unwrap_or_else(std::env::temp_dir)
    }

    /// Sync panel/runtime flags from disk + secret store (call at startup and after save).
    pub(super) fn apply_agent_settings_from_disk(&mut self, cx: &App) {
        if cx.try_global::<UserDataProfilesService>().is_none() {
            return;
        }
        let home = self.agent_user_home(cx);
        let settings = AgentSettings::load(&home);
        self.agent_chat.settings.provider = settings.provider;
        self.agent_chat.settings.use_mock = settings.use_mock;
        self.agent_chat.settings.model.set_value(settings.model.clone());
        self.agent_chat.settings.base_url.set_value(settings.api_base_url.clone());
        self.agent_chat.settings.max_steps = settings.max_steps.clamp(1, agent_core::max_steps_ceiling());
        self.agent_chat.settings.context_window = settings.context_window;
        self.agent_chat.settings.detected_context_window = None;
        self.agent_chat.settings.key_saved = agent_secrets::has(settings.provider.id());
        self.agent_chat.settings.api_key.set_value(String::new());
        self.agent_chat.settings.reset_models();
        self.agent_chat.use_mock = settings.use_mock;
        if !settings.use_mock {
            let live = agent_secrets::resolve_api_key(settings.provider.id(), &settings.api_key_env).is_some() || !settings.provider.needs_api_key();
            if !live {
                self.agent_chat.status = "Configure API key in Agent Settings".into();
            }
        }
    }

    pub(super) fn open_agent_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_agent_panel(window, cx);
        self.apply_agent_settings_from_disk(cx);
        self.refresh_mcp_server_listings(cx);
        self.refresh_yepapi_settings(cx);
        self.agent_chat.mode_menu_open = false;
        self.agent_chat.model_menu_open = false;
        self.agent_chat.settings.open = true;
        self.agent_chat.settings.section = AgentSettingsSection::Connection;
        self.agent_chat.settings.provider_menu_open = false;
        self.agent_chat.settings.model_menu_open = false;
        self.agent_chat.settings.status = SharedString::default();
        // Probe current provider when a key (or Ollama) is already available.
        self.probe_agent_provider(window, cx);
        // Focus the API key field when the selected provider still needs one.
        let needs_key = self.agent_chat.settings.provider.needs_api_key() && !self.agent_chat.settings.key_saved;
        if needs_key {
            window.focus(&self.agent_chat.settings.api_key_focus.clone(), cx);
            self.blink_caret(InputId::AgentApiKey, window, cx);
        }
        cx.notify();
    }

    fn refresh_yepapi_settings(&mut self, cx: &App) {
        let home = self.agent_user_home(cx);
        let root = self
            .workspace()
            .and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone()))
            .unwrap_or_else(|| home.clone());
        let _ = agent_provider_yepapi::ensure_manifest(&root);
        let manifest = agent_provider::load_manifest(&root, agent_provider_yepapi::YEPAPI_ID);
        self.agent_chat.settings.yepapi_enabled = manifest.enabled;
        self.agent_chat.settings.yepapi_transport = manifest.transport.into();
        self.agent_chat.settings.yepapi_key_saved = agent_secrets::has("yepapi");
        self.agent_chat.settings.yepapi_key.set_value(String::new());
        // Offline catalog seed for toggles (live MCP list loads after Test Connection).
        let seed = [
            ("yepapi.seo.keywords", "seo_keywords", "seo"),
            ("yepapi.seo_serp", "seo_serp", "seo"),
            ("yepapi.seo_domain_overview", "seo_domain_overview", "seo"),
            ("yepapi.scrape", "scrape", "scraping"),
            ("yepapi.scrape_stealth", "scrape_stealth", "scraping"),
            ("yepapi.tools_qr", "tools_qr", "tools"),
            ("yepapi.tools_pdf", "tools_pdf", "tools"),
            ("yepapi.tools_whois", "tools_whois", "tools"),
        ];
        self.agent_chat.settings.yepapi_tools = seed
            .iter()
            .map(|(id, mcp, cat)| {
                let enabled = manifest
                    .tools_enabled
                    .iter()
                    .any(|e| e == "*" || e == id || e == mcp);
                ((*id).into(), (*mcp).into(), (*cat).into(), enabled)
            })
            .collect();
        let ledger_path = root
            .join(".orca")
            .join("providers")
            .join(agent_provider_yepapi::YEPAPI_ID)
            .join("usage.jsonl");
        let spent = agent_provider::SpendLedger::open(ledger_path)
            .map(|ledger| ledger.spent_total(agent_provider_yepapi::YEPAPI_ID))
            .unwrap_or(0.0);
        self.agent_chat.settings.yepapi_spent = format!("${spent:.4} recorded").into();
        if self.agent_chat.settings.yepapi_status.is_empty() {
            self.agent_chat.settings.yepapi_status = if manifest.enabled {
                "Installed · Enabled (tools load on next agent turn)".into()
            } else {
                "Installed · Disabled (optional — core Agent OS unaffected)".into()
            };
        }
    }

    fn save_yepapi_key(&mut self, cx: &mut Context<Self>) {
        let typed = self.agent_chat.settings.yepapi_key.value.trim().to_owned();
        if typed.is_empty() {
            self.agent_chat.settings.yepapi_status =
                "Paste your own key from https://www.yepapi.com/ (starts with yep_sk_…) then Save Key".into();
            cx.notify();
            return;
        }
        if !typed.starts_with("yep_sk_") {
            self.agent_chat.settings.yepapi_status =
                "YepAPI keys start with yep_sk_ — create one at https://www.yepapi.com/".into();
            cx.notify();
            return;
        }
        match agent_secrets::set("yepapi", &typed) {
            Ok(()) => {
                self.agent_chat.settings.yepapi_key.set_value(String::new());
                self.agent_chat.settings.yepapi_key_saved = true;
                self.agent_chat.settings.yepapi_status =
                    "Your YepAPI key is saved — enabled tools use it on the next agent turn".into();
            }
            Err(error) => self.agent_chat.settings.yepapi_status = format!("Key save failed: {error}").into(),
        }
        cx.notify();
    }

    fn clear_yepapi_key(&mut self, cx: &mut Context<Self>) {
        match agent_secrets::delete("yepapi") {
            Ok(()) => {
                self.agent_chat.settings.yepapi_key.set_value(String::new());
                self.agent_chat.settings.yepapi_key_saved = false;
                self.agent_chat.settings.yepapi_balance = SharedString::default();
                self.agent_chat.settings.yepapi_status = "YepAPI key cleared — tools need a new key to run".into();
            }
            Err(error) => self.agent_chat.settings.yepapi_status = format!("Clear failed: {error}").into(),
        }
        cx.notify();
    }

    fn open_yepapi_url(cx: &mut Context<Self>, url: &str) {
        cx.open_url(url);
    }

    fn toggle_yepapi_enabled(&mut self, cx: &mut Context<Self>) {
        let home = self.agent_user_home(cx);
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a workspace folder to configure YepAPI.");
            return;
        };
        let _ = home;
        let mut manifest = agent_provider::load_manifest(&root, agent_provider_yepapi::YEPAPI_ID);
        manifest.enabled = !manifest.enabled;
        if manifest.enabled {
            manifest.lifecycle = agent_provider::ProviderLifecycle::Configured;
            if manifest.tools_enabled.is_empty() {
                manifest.tools_enabled = vec![agent_provider_yepapi::TOOL_SEO_KEYWORDS.to_owned()];
            }
        } else {
            manifest.lifecycle = agent_provider::ProviderLifecycle::Disabled;
        }
        match agent_provider::save_manifest(&root, &manifest) {
            Ok(()) => {
                self.agent_chat.settings.yepapi_enabled = manifest.enabled;
                self.agent_chat.settings.yepapi_status = if manifest.enabled {
                    "YepAPI enabled — next agent turn will connect (MCP)".into()
                } else {
                    "YepAPI disabled — tools removed from discovery".into()
                };
            }
            Err(error) => self.notify_error(&error.to_string()),
        }
        cx.notify();
    }

    fn test_yepapi_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a workspace folder to test YepAPI.");
            return;
        };
        let key = agent_secrets::get("yepapi")
            .or_else(|| {
                let typed = self.agent_chat.settings.yepapi_key.value.trim();
                (!typed.is_empty()).then(|| typed.to_owned())
            })
            .or_else(|| std::env::var("YEP_API_KEY").ok().filter(|v| !v.is_empty()));
        let Some(key) = key else {
            self.agent_chat.settings.yepapi_status = "No YepAPI key — save one first".into();
            cx.notify();
            return;
        };
        self.agent_chat.settings.yepapi_status = "Testing YepAPI balance…".into();
        cx.notify();
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Result<(f64, String), String>>();
        std::thread::Builder::new()
            .name("orca-yepapi-health".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(error) => {
                        let _ = tx.unbounded_send(Err(error.to_string()));
                        return;
                    }
                };
                rt.block_on(async move {
                    let _ = agent_provider_yepapi::ensure_manifest(&root);
                    let providers = agent_provider::ProviderRegistry::with_workspace(&root);
                    if let Err(error) = agent_provider_yepapi::install_into_registry(&providers, &root) {
                        let _ = tx.unbounded_send(Err(error.to_string()));
                        return;
                    }
                    let mut values = serde_json::Map::new();
                    values.insert("api_key".into(), serde_json::json!(key));
                    if let Err(error) = providers
                        .configure(agent_provider_yepapi::YEPAPI_ID, agent_provider::ProviderConfig { values })
                        .await
                    {
                        let _ = tx.unbounded_send(Err(error.to_string()));
                        return;
                    }
                    match providers.health(agent_provider_yepapi::YEPAPI_ID).await {
                        Ok(health) if health.ok => {
                            let bal = health.balance_usd.unwrap_or(0.0);
                            let _ = tx.unbounded_send(Ok((bal, health.message.unwrap_or_default())));
                        }
                        Ok(health) => {
                            let _ = tx.unbounded_send(Err(health.message.unwrap_or_else(|| "health failed".into())));
                        }
                        Err(error) => {
                            let _ = tx.unbounded_send(Err(error.to_string()));
                        }
                    }
                });
            })
            .expect("spawn yepapi health");
        cx.spawn_in(window, async move |workbench, cx| {
            use futures::StreamExt;
            let outcome = rx.next().await;
            let _ = workbench.update(cx, |workbench, cx| {
                match outcome {
                    Some(Ok((bal, msg))) => {
                        workbench.agent_chat.settings.yepapi_balance = format!("${bal:.4}").into();
                        workbench.agent_chat.settings.yepapi_status = format!("Connected · {msg}").into();
                    }
                    Some(Err(error)) => {
                        workbench.agent_chat.settings.yepapi_status = format!("YepAPI error: {error}").into();
                    }
                    None => {
                        workbench.agent_chat.settings.yepapi_status = "YepAPI test cancelled".into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_yepapi_transport(&mut self, transport: &str, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a workspace folder to configure YepAPI.");
            return;
        };
        let mut manifest = agent_provider::load_manifest(&root, agent_provider_yepapi::YEPAPI_ID);
        manifest.transport = transport.to_owned();
        match agent_provider::save_manifest(&root, &manifest) {
            Ok(()) => {
                self.agent_chat.settings.yepapi_transport = transport.into();
                self.agent_chat.settings.yepapi_status = format!("Transport set to {transport} (mutual exclusion with the other mode)").into();
            }
            Err(error) => self.notify_error(&error.to_string()),
        }
        cx.notify();
    }

    fn toggle_yepapi_tool(&mut self, mcp_name: String, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a workspace folder to configure YepAPI tools.");
            return;
        };
        let mut manifest = agent_provider::load_manifest(&root, agent_provider_yepapi::YEPAPI_ID);
        if let Some(pos) = manifest.tools_enabled.iter().position(|e| e == &mcp_name || e.ends_with(&mcp_name)) {
            manifest.tools_enabled.remove(pos);
        } else {
            manifest.tools_enabled.push(mcp_name);
        }
        match agent_provider::save_manifest(&root, &manifest) {
            Ok(()) => self.refresh_yepapi_settings(cx),
            Err(error) => self.notify_error(&error.to_string()),
        }
        cx.notify();
    }

    fn uninstall_yepapi(&mut self, wipe_key: bool, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a workspace folder to uninstall YepAPI.");
            return;
        };
        let providers = agent_provider::ProviderRegistry::with_workspace(&root);
        let _ = agent_provider_yepapi::install_into_registry(&providers, &root);
        match providers.uninstall(agent_provider_yepapi::YEPAPI_ID, wipe_key) {
            Ok(delete_creds) => {
                if delete_creds || wipe_key {
                    let _ = agent_secrets::delete("yepapi");
                    self.agent_chat.settings.yepapi_key_saved = false;
                }
                self.agent_chat.settings.yepapi_enabled = false;
                self.agent_chat.settings.yepapi_status = if wipe_key {
                    "YepAPI uninstalled · credentials wiped · usage retained".into()
                } else {
                    "YepAPI uninstalled · credentials kept · usage retained".into()
                };
                self.refresh_yepapi_settings(cx);
            }
            Err(error) => self.notify_error(&error.to_string()),
        }
        cx.notify();
    }

    fn refresh_mcp_server_listings(&mut self, cx: &App) {
        let home = self.agent_user_home(cx);
        let root = self
            .workspace()
            .and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone()))
            .unwrap_or_else(|| home.clone());
        self.agent_chat.settings.mcp_servers = agent_mcp::list_servers(&root, Some(&home));
    }

    fn toggle_mcp_server(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let home = self.agent_user_home(cx);
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a workspace folder to toggle MCP servers.");
            return;
        };
        let enabled = self
            .agent_chat
            .settings
            .mcp_servers
            .iter()
            .find(|s| s.name == name)
            .map(|s| !s.enabled)
            .unwrap_or(true);
        match agent_mcp::set_server_enabled(&root, Some(&home), &name, enabled) {
            Ok(path) => {
                self.agent_chat.settings.status = format!(
                    "MCP `{}` {} ({})",
                    name,
                    if enabled { "enabled" } else { "disabled" },
                    path.display()
                )
                .into();
                self.refresh_mcp_server_listings(cx);
            }
            Err(error) => self.notify_error(&error),
        }
        let _ = window;
        cx.notify();
    }

    fn select_agent_provider(&mut self, kind: ProviderKind, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_chat.settings.provider = kind;
        self.agent_chat.settings.section = AgentSettingsSection::Connection;
        self.agent_chat.settings.model.set_value(String::new());
        self.agent_chat.settings.base_url.set_value(kind.default_base_url().to_owned());
        self.agent_chat.settings.key_saved = agent_secrets::has(kind.id());
        self.agent_chat.settings.api_key.set_value(String::new());
        self.agent_chat.settings.detected_context_window = None;
        self.agent_chat.settings.reset_models();
        self.agent_chat.settings.status = format!("Checking {}…", kind.label()).into();
        self.probe_agent_provider(window, cx);
        if kind.needs_api_key() && !self.agent_chat.settings.key_saved {
            window.focus(&self.agent_chat.settings.api_key_focus.clone(), cx);
            self.blink_caret(InputId::AgentApiKey, window, cx);
        }
        cx.notify();
    }

    /// Resolve the API key currently available for the form (typed, then secret store, then env).
    fn agent_settings_api_key(&self) -> Option<String> {
        let typed = self.agent_chat.settings.api_key.value.trim();
        if !typed.is_empty() {
            return Some(typed.to_owned());
        }
        let provider = self.agent_chat.settings.provider;
        agent_secrets::resolve_api_key(provider.id(), provider.default_api_key_env())
    }

    /// Fetch the live model catalog from the provider API (never a static preset list for live providers).
    pub(super) fn probe_agent_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_chat.settings.use_mock {
            // Offline mock has no HTTP catalog — presets are documentation-only stand-ins.
            self.agent_chat.settings.fetched_models = self.agent_chat.settings.provider.preset_models().iter().map(|model| (*model).to_owned()).collect();
            self.agent_chat.settings.fetch_state = ModelsFetchState::Ok;
            if self.agent_chat.settings.model.value.trim().is_empty() {
                if let Some(first) = self.agent_chat.settings.fetched_models.first() {
                    self.agent_chat.settings.model.set_value(first.clone());
                }
            }
            self.agent_chat.settings.status = "Offline mock — using preset models".into();
            cx.notify();
            return;
        }

        let provider = self.agent_chat.settings.provider;
        let base_url = {
            let value = self.agent_chat.settings.base_url.value.trim();
            if value.is_empty() {
                provider.default_base_url().to_owned()
            } else {
                value.to_owned()
            }
        };
        let api_key = self.agent_settings_api_key();
        if provider.needs_api_key() && api_key.is_none() {
            self.agent_chat.settings.reset_models();
            self.agent_chat.settings.status = format!("Paste an API key for {}, then models load from the provider API", provider.label()).into();
            cx.notify();
            return;
        }
        if provider.is_local_openai_compatible() {
            let base = self.agent_chat.settings.base_url.value.trim();
            if base.is_empty() {
                self.agent_chat.settings.reset_models();
                self.agent_chat.settings.status =
                    "Set Base URL first (OpenAI-compatible …/v1), then Refresh Models or type the model id".into();
                cx.notify();
                return;
            }
        }
        if let Some(ref key) = api_key {
            if let Some(hint) = provider_key_hint(provider, key) {
                self.agent_chat.settings.reset_models();
                self.agent_chat.settings.fetch_state = ModelsFetchState::Failed;
                self.agent_chat.settings.status = hint.into();
                cx.notify();
                return;
            }
        }

        self.agent_chat.settings.fetch_generation += 1;
        let generation = self.agent_chat.settings.fetch_generation;
        self.agent_chat.settings.fetch_state = ModelsFetchState::Checking;
        self.agent_chat.settings.fetched_models.clear();
        self.agent_chat.settings.status = format!("Fetching models from {}…", provider.label()).into();
        cx.notify();

        let (tx, rx) = futures::channel::mpsc::unbounded::<Result<Vec<String>, String>>();
        thread::Builder::new()
            .name("orca-agent-models".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = tx.unbounded_send(Err(error.to_string()));
                        return;
                    }
                };
                let result = runtime.block_on(list_provider_models(provider, &base_url, api_key.as_deref()));
                let _ = tx.unbounded_send(match result {
                    Ok(list) => Ok(list.models),
                    Err(error) => Err(error.to_string()),
                });
            })
            .expect("spawn model probe");

        cx.spawn_in(window, async move |workbench, cx| {
            let mut rx = rx;
            let Some(result) = rx.next().await else { return };
            let _ = workbench.update(cx, |workbench, cx| {
                if workbench.agent_chat.settings.fetch_generation != generation {
                    return;
                }
                match result {
                    Ok(models) if models.is_empty() => {
                        workbench.agent_chat.settings.fetch_state = ModelsFetchState::Failed;
                        workbench.agent_chat.settings.fetched_models.clear();
                        workbench.agent_chat.settings.status = "Connected, but no chat models were returned by the API".into();
                    }
                    Ok(models) => {
                        workbench.agent_chat.settings.fetch_state = ModelsFetchState::Ok;
                        let current = workbench.agent_chat.settings.model.value.trim().to_owned();
                        let normalized = agent_core::normalize_chat_model_id(provider, &current);
                        if current != normalized {
                            workbench.agent_chat.settings.model.set_value(normalized);
                        }
                        let pick = workbench.agent_chat.settings.model.value.trim().to_owned();
                        if pick.is_empty() || !models.iter().any(|model| model == &pick) {
                            // Prefer a known-good chat id from the live list; otherwise the first entry.
                            let fallback = models
                                .iter()
                                .find(|model| {
                                    let m = model.to_ascii_lowercase();
                                    m.contains("gemini-2.5-flash")
                                        || m.contains("llama-3.3-70b-instruct")
                                        || m.contains("llama-3.3-70b-versatile")
                                        || m.contains("gpt-4o-mini")
                                        || m.contains("claude-sonnet")
                                })
                                .or_else(|| models.first())
                                .cloned();
                            if let Some(first) = fallback {
                                workbench.agent_chat.settings.model.set_value(first);
                            }
                        }
                        workbench.agent_chat.settings.status =
                            format!("Loaded {} model(s) from {} API — pick one below", models.len(), provider.label()).into();
                        workbench.agent_chat.settings.fetched_models = models;
                        workbench.detect_agent_context_window(cx);
                    }
                    Err(error) => {
                        workbench.agent_chat.settings.fetch_state = ModelsFetchState::Failed;
                        workbench.agent_chat.settings.fetched_models.clear();
                        workbench.agent_chat.settings.status = if provider.is_local_openai_compatible() {
                            format!(
                                "Model list unavailable ({error}). Type the model id from your chat body and Save — Base URL is still used for chat."
                            )
                            .into()
                        } else {
                            format!("Model fetch failed: {error}").into()
                        };
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Ask the live provider for the selected model's context length and apply it when Auto (0).
    pub(super) fn detect_agent_context_window(&mut self, cx: &mut Context<Self>) {
        if self.agent_chat.settings.use_mock {
            return;
        }
        let provider = self.agent_chat.settings.provider;
        let model = self.agent_chat.settings.model.value.trim().to_owned();
        if model.is_empty() {
            return;
        }
        let base_url = {
            let value = self.agent_chat.settings.base_url.value.trim();
            if value.is_empty() {
                provider.default_base_url().to_owned()
            } else {
                value.to_owned()
            }
        };
        let api_key = self.agent_settings_api_key();
        let (tx, rx) = futures::channel::mpsc::unbounded::<Option<usize>>();
        thread::Builder::new()
            .name("orca-agent-ctx".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(_) => {
                        let _ = tx.unbounded_send(None);
                        return;
                    }
                };
                let found = runtime.block_on(probe_model_context_window(
                    provider,
                    &base_url,
                    api_key.as_deref(),
                    &model,
                ));
                let _ = tx.unbounded_send(found);
            })
            .expect("spawn context probe");

        cx.spawn(async move |workbench, cx| {
            let mut rx = rx;
            let Some(found) = rx.next().await else { return };
            let _ = workbench.update(cx, |workbench, cx| {
                if let Some(tokens) = found.filter(|n| *n > 0) {
                    workbench.agent_chat.settings.detected_context_window = Some(tokens);
                    // Auto mode follows the live model; an explicit override is left alone.
                    if workbench.agent_chat.settings.context_window == 0 {
                        workbench.agent_chat.settings.context_window = tokens;
                        workbench.agent_chat.settings.status =
                            format!("Detected context window: {} tokens — Save to keep it", format_context_tokens(tokens)).into();
                    } else {
                        workbench.agent_chat.settings.status = format!(
                            "Provider reports {} tokens (settings override: {})",
                            format_context_tokens(tokens),
                            format_context_tokens(workbench.agent_chat.settings.context_window)
                        )
                        .into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_agent_settings(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let home = self.agent_user_home(cx);
        let provider = self.agent_chat.settings.provider;
        let use_mock = self.agent_chat.settings.use_mock;
        let fetch_state = self.agent_chat.settings.fetch_state;
        let fetched_models = self.agent_chat.settings.fetched_models.clone();
        let selected = self.agent_chat.settings.model.value.trim().to_owned();
        let base_url = self.agent_chat.settings.base_url.value.trim().to_owned();
        let typed_key = self.agent_chat.settings.api_key.value.trim().to_owned();
        let local = provider.is_local_openai_compatible();
        if selected.is_empty() {
            self.agent_chat.settings.status = SharedString::from(if local {
                "Enter the model id your server expects (same as the `model` field in chat/completions)"
            } else {
                "Select a model from the live list before saving"
            });
            cx.notify();
            return;
        }
        if !use_mock && !local && fetch_state != ModelsFetchState::Ok {
            self.agent_chat.settings.status = "Refresh models from the provider API, then pick one before saving".into();
            cx.notify();
            return;
        }
        if !use_mock && !local && !fetched_models.iter().any(|model| model == &selected) {
            self.agent_chat.settings.status =
                "Selected model is not in the live API list — refresh models and pick one from the dropdown".into();
            cx.notify();
            return;
        }
        if local && base_url.is_empty() {
            self.agent_chat.settings.status = "Set the Base URL of your OpenAI-compatible server (e.g. http://127.0.0.1:8000/v1)".into();
            cx.notify();
            return;
        }

        let mut settings = AgentSettings::load(&home);
        settings.provider = provider;
        settings.model = selected;
        settings.set_api_base_url(if base_url.is_empty() {
            provider.default_base_url().to_owned()
        } else {
            base_url
        });
        // Keep the form field in sync with normalized URL.
        self.agent_chat.settings.base_url.set_value(settings.api_base_url.clone());
        settings.api_key_env = provider.default_api_key_env().into();
        settings.use_mock = use_mock;
        settings.max_steps = self
            .agent_chat
            .settings
            .max_steps
            .clamp(1, agent_core::max_steps_ceiling());
        settings.context_window = self.agent_chat.settings.context_window;

        if !typed_key.is_empty() {
            if let Err(error) = agent_secrets::set(provider.id(), &typed_key) {
                self.agent_chat.settings.status = format!("Key save failed: {error}").into();
                cx.notify();
                return;
            }
            self.agent_chat.settings.key_saved = true;
            self.agent_chat.settings.api_key.set_value(String::new());
        }

        if let Err(error) = settings.save(&home) {
            self.agent_chat.settings.status = format!("Save failed: {error}").into();
            cx.notify();
            return;
        }

        self.agent_chat.use_mock = settings.use_mock;
        let live = !settings.use_mock
            && (agent_secrets::resolve_api_key(settings.provider.id(), &settings.api_key_env).is_some() || !settings.provider.needs_api_key());
        self.agent_chat.settings.status = if settings.use_mock {
            "Saved (offline mock)".into()
        } else if live {
            format!("Saved · {} · {}", settings.provider.label(), settings.model).into()
        } else {
            "Saved — add an API key to go live".into()
        };
        self.agent_chat.settings.open = false;
        if !settings.use_mock && !live {
            self.agent_chat.status = "Configure API key in Agent Settings".into();
        } else if self.agent_chat.status.as_ref() == "Configure API key in Agent Settings" {
            self.agent_chat.status = SharedString::default();
        }
        cx.notify();
    }

    pub(super) fn render_agent_settings_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let muted = self.color("descriptionForeground");
        let fg = self.color("foreground");
        let border = self.color("input.border");
        let bg = self.color("sideBar.background");
        let hover = self.color("toolbar.hoverBackground");
        let button_bg = self.color("button.background");
        let button_fg = self.foreground_or("button.foreground");
        let section = self.agent_chat.settings.section;
        let provider = self.agent_chat.settings.provider;
        let key_saved = self.agent_chat.settings.key_saved;
        let mock = self.agent_chat.settings.use_mock;
        let status = self.agent_chat.settings.status.clone();
        let fetch_state = self.agent_chat.settings.fetch_state;
        let models = self.agent_chat.settings.fetched_models.clone();
        let selected_model = self.agent_chat.settings.model.value.clone();
        let models_ready = fetch_state == ModelsFetchState::Ok;
        let checking = fetch_state == ModelsFetchState::Checking;
        let local = provider.is_local_openai_compatible();
        let can_save = models_ready || mock || (local && !selected_model.trim().is_empty() && !self.agent_chat.settings.base_url.value.trim().is_empty());

        let nav = self.render_agent_settings_nav(section, fg, muted, border, hover, button_bg, button_fg, cx);
        let content = match section {
            AgentSettingsSection::General => self.render_agent_settings_general(fg, muted, border, hover, cx),
            AgentSettingsSection::Connection => {
                self.render_agent_settings_connection(window, provider, key_saved, mock, status, checking, fg, muted, border, hover, button_bg, button_fg, cx)
            }
            AgentSettingsSection::Model => {
                self.render_agent_settings_model(window, provider, models, selected_model, fetch_state, models_ready, local, fg, muted, border, hover, button_bg, button_fg, cx)
            }
            AgentSettingsSection::SourceControl => self.render_agent_settings_source_control(fg, muted, border, hover, button_bg, button_fg, window, cx),
            AgentSettingsSection::Behavior => self.render_agent_settings_behavior(fg, muted, border, hover, cx),
            AgentSettingsSection::Integrations => {
                self.render_agent_settings_integrations(window, fg, muted, border, hover, cx)
            }
        };

        let title = section.label();
        let detail = match section {
            AgentSettingsSection::General => "Workspace preferences and VS Code settings entry points.",
            AgentSettingsSection::Connection => "Provider, API key, and agent runtime connection.",
            AgentSettingsSection::Model => "Model catalog, context window, and step budget related picks.",
            AgentSettingsSection::SourceControl => "Pull requests, Agent Review, attribution, and agent branches.",
            AgentSettingsSection::Behavior => "Editing and turn behavior.",
            AgentSettingsSection::Integrations => "MCP servers, browser tools, and network providers.",
        };

        let content_col = div()
            .id("orca-agent-settings-content")
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(16.))
            .child(div().text_size(px(18.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(fg).child(title))
            .child(div().text_size(px(11.5)).text_color(muted).child(detail))
            .child(content)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .mt(px(8.))
                    .pb(px(8.))
                    .child(self.agent_settings_button("Save", SAVE_AGENT_SETTINGS_COMMAND, can_save, cx))
                    .child(self.agent_settings_button("Close", CLOSE_AGENT_SETTINGS_COMMAND, true, cx)),
            );

        // Native overflow scroll (not `scrollable()`): the workbench list scroll layer captures the
        // wheel in Capture phase and steals it from nested provider/model/MCP lists. Plain
        // overflow_y_scroll hits the deepest scrollable under the pointer instead.
        let content_scroll = self.agent_chat.settings.content_scroll.clone();
        let content_pane = div()
            .id("orca-agent-settings-scroll")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&content_scroll)
            .on_scroll(cx.listener(|_, _: &gpui::ScrollEvent, _, cx| {
                cx.stop_propagation();
            }))
            .child(content_col);

        // Stretch + min_h_0 so the scrollable pane gets a bounded height (items_start broke scrolling).
        let body = div()
            .id("orca-agent-settings-body")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .items_stretch()
            .gap(px(0.))
            .child(nav)
            .child(content_pane);

        div()
            .id("orca-agent-settings")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .bg(bg)
            .child(body)
            .into_any_element()
    }

    fn render_agent_settings_nav(
        &self,
        active: AgentSettingsSection,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        button_bg: gpui::Rgba,
        _button_fg: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut col = div()
            .id("orca-agent-settings-nav-items")
            .w_full()
            .flex()
            .flex_col()
            .gap(px(2.))
            .px(px(8.))
            .py(px(10.));
        let mut last_group = "";
        for (index, section) in AgentSettingsSection::all().iter().copied().enumerate() {
            if section.group() != last_group {
                last_group = section.group();
                // Group labels are not clickable — quieter than tabs so they read as section titles.
                col = col.child(
                    div()
                        .id(("orca-agent-settings-nav-group", index))
                        .mt(if index == 0 { px(0.) } else { px(12.) })
                        .mb(px(4.))
                        .px(px(8.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(div().h(px(1.)).flex_1().bg(gpui::Rgba { a: 0.35, ..border }))
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(10.))
                                .text_color(muted)
                                .child(format!("{last_group}")),
                        )
                        .child(div().h(px(1.)).flex_1().bg(gpui::Rgba { a: 0.35, ..border })),
                );
            }
            let selected = section == active;
            col = col.child(
                div()
                    .id(("orca-agent-settings-nav-item", index))
                    .w_full()
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .border_l(px(2.))
                    .border_color(if selected {
                        button_bg
                    } else {
                        gpui::Rgba { a: 0., ..border }
                    })
                    .when(selected, |tab| tab.bg(hover).text_color(fg))
                    .when(!selected, |tab| tab.text_color(muted).hover(|s| s.bg(hover).text_color(fg)))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(if selected { gpui::FontWeight::SEMIBOLD } else { gpui::FontWeight::MEDIUM })
                            .child(section.label()),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            workbench.agent_chat.settings.section = section;
                            workbench.agent_chat.settings.provider_menu_open = false;
                            workbench.agent_chat.settings.model_menu_open = false;
                            cx.notify();
                        }),
                    ),
            );
        }
        // Scrollable left rail so long nav + group labels stay reachable.
        self.scrollable("orca-agent-settings-nav-scroll", None, col, cx)
            .id("orca-agent-settings-nav")
            .w(px(200.))
            .flex_none()
            .h_full()
            .min_h_0()
            .border_r_1()
            .border_color(border)
            .bg(self.color("sideBar.background"))
            .into_any_element()
    }

    fn render_agent_settings_connection(
        &mut self,
        window: &mut Window,
        provider: ProviderKind,
        key_saved: bool,
        mock: bool,
        status: SharedString,
        checking: bool,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        button_bg: gpui::Rgba,
        button_fg: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let key_env = provider.default_api_key_env();
        let optional_key = provider.shows_optional_api_key();
        let key_title = if optional_key { "API Key (Optional)" } else { "API Key" };
        let key_hint = if optional_key {
            if key_saved {
                format!("Saved in OS secret store — leave blank for no auth, or paste to replace ({key_env})")
            } else {
                format!("Most local servers need no key. Paste only if your gateway requires Bearer auth ({key_env})")
            }
        } else if key_saved {
            format!("Saved in OS secret store — paste a new key to replace, or set {key_env} in .env")
        } else {
            format!("Paste your {} API key here (or set {key_env} in .env), then Refresh Models", provider.label())
        };
        let key_placeholder = match provider {
            ProviderKind::Nvidia => "Paste nvapi-… key",
            ProviderKind::Groq => "Paste gsk_… key",
            ProviderKind::Anthropic => "Paste sk-ant-… key",
            ProviderKind::OpenAi => "Paste sk-… key",
            ProviderKind::OpenRouter => "Paste sk-or-… key",
            ProviderKind::Gemini => "Paste AIza… key",
            _ if optional_key => "Optional API key…",
            _ => "Paste API key…",
        };
        let base_placeholder = if provider == ProviderKind::Ollama {
            "http://127.0.0.1:11434/v1"
        } else if provider == ProviderKind::Vllm {
            "http://127.0.0.1:8000/v1"
        } else if provider.is_local_openai_compatible() {
            "http://127.0.0.1:8000/v1  (or paste …/v1/chat/completions)"
        } else {
            provider.default_base_url()
        };

        let provider_open = self.agent_chat.settings.provider_menu_open;
        let mut provider_menu = div().id("orca-agent-provider-menu-items").flex().flex_col().gap(px(2.)).p(px(4.));
        let mut saw_cloud = false;
        for (index, kind) in ProviderKind::all().iter().copied().enumerate() {
            if !kind.is_local_openai_compatible() && !saw_cloud {
                saw_cloud = true;
                provider_menu = provider_menu.child(
                    div()
                        .id("orca-agent-provider-cloud-label")
                        .w_full()
                        .px(px(8.))
                        .pt(px(6.))
                        .pb(px(2.))
                        .text_size(px(10.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(muted)
                        .child("Cloud"),
                );
            }
            if index == 0 {
                provider_menu = provider_menu.child(
                    div()
                        .id("orca-agent-provider-local-label")
                        .w_full()
                        .px(px(8.))
                        .pt(px(2.))
                        .pb(px(2.))
                        .text_size(px(10.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(muted)
                        .child("Local / Self-hosted"),
                );
            }
            let active = kind == provider;
            provider_menu = provider_menu.child(
                div()
                    .id(("orca-agent-provider", index))
                    .w_full()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(active, |row| row.bg(button_bg).text_color(button_fg))
                    .when(!active, |row| row.text_color(fg).hover(|s| s.bg(hover)))
                    .child(kind.label())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                            workbench.agent_chat.settings.provider_menu_open = false;
                            workbench.select_agent_provider(kind, window, cx);
                        }),
                    ),
            );
        }
        let provider_dropdown = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .id("orca-agent-provider-dropdown")
                    .w_full()
                    .h(px(36.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .bg(self.color("editor.background"))
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .hover(|s| s.bg(hover))
                    .child(div().text_size(px(12.)).text_color(fg).child(provider.label()))
                    .child(div().text_size(px(11.)).text_color(muted).child(if provider_open { "▲" } else { "▼" }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                            workbench.agent_chat.settings.provider_menu_open = !workbench.agent_chat.settings.provider_menu_open;
                            workbench.agent_chat.settings.model_menu_open = false;
                            cx.notify();
                        }),
                    ),
            )
            .when(provider_open, |el| {
                let scroll = self.agent_chat.settings.provider_menu_scroll.clone();
                let menu = div()
                    .id("orca-agent-provider-menu")
                    .w_full()
                    .h(px(280.))
                    .min_h_0()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .bg(self.color("input.background"))
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .on_scroll(cx.listener(|_, _: &gpui::ScrollEvent, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(provider_menu);
                el.child(menu)
            });

        let base_field = self.agent_settings_field(InputId::AgentBaseUrl, base_placeholder, false, window, cx);
        let key_field = self.agent_settings_field(InputId::AgentApiKey, key_placeholder, true, window, cx);

        let key_badge = if key_saved {
            "Saved"
        } else if optional_key {
            "Optional"
        } else {
            "Required"
        };
        let key_card_border = if provider.needs_api_key() && !key_saved {
            self.color("focusBorder")
        } else {
            border
        };

        div()
            .id("orca-agent-settings-connection")
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.agent_settings_group_title("Provider", fg))
            .child(self.agent_settings_labeled_block(
                "orca-agent-provider-block",
                "Chat Provider",
                "Choose where chat requests go.",
                fg,
                muted,
                border,
                provider_dropdown.into_any_element(),
            ))
            .when(provider.shows_base_url(), |panel| {
                panel.child(self.agent_settings_labeled_block(
                    "orca-agent-base-url-block",
                    "Base URL",
                    "OpenAI-compatible root ending in /v1. Paste …/chat/completions and it is trimmed.",
                    fg,
                    muted,
                    border,
                    base_field,
                ))
            })
            // Always show the API key card so cloud keys are never scrolled past / buried.
            .child(
                div()
                    .id("orca-agent-api-key-card")
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(key_card_border)
                    .bg(self.color("input.background"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(px(12.5)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(key_title))
                            .child(div().text_size(px(11.)).text_color(muted).child(key_badge)),
                    )
                    .child(div().text_size(px(11.)).line_height(px(15.)).text_color(muted).child(key_hint))
                    .child(key_field)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(8.))
                            .child(self.agent_settings_button("Refresh Models", FETCH_AGENT_MODELS_COMMAND, !checking, cx))
                            .child(self.agent_settings_button("Clear Key", CLEAR_AGENT_KEY_COMMAND, key_saved, cx)),
                    ),
            )
            .when(mock, |panel| {
                panel.child(self.agent_settings_action_row(
                    "orca-agent-disable-mock",
                    "Offline Mock",
                    "Mock responses are ON. Switch to a live provider to send real requests.",
                    "Disable",
                    |workbench, window, cx| {
                        workbench.agent_chat.settings.use_mock = false;
                        workbench.agent_chat.use_mock = false;
                        let home = workbench.agent_user_home(cx);
                        let mut settings = AgentSettings::load(&home);
                        settings.use_mock = false;
                        let _ = settings.save(&home);
                        workbench.probe_agent_provider(window, cx);
                        cx.notify();
                    },
                    fg,
                    muted,
                    border,
                    hover,
                    cx,
                ))
            })
            .when(!status.is_empty(), |panel| {
                panel.child(self.agent_settings_group_hint(status.as_ref(), muted))
            })
            .child(self.agent_settings_action_row(
                "orca-agent-goto-model",
                "Next Step",
                "Pick a model after the provider and API key are set.",
                "Models →",
                |workbench, _window, cx| {
                    workbench.agent_chat.settings.section = AgentSettingsSection::Model;
                    cx.notify();
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .into_any_element()
    }

    fn render_agent_settings_model(
        &mut self,
        window: &mut Window,
        _provider: ProviderKind,
        models: Vec<String>,
        selected_model: String,
        fetch_state: ModelsFetchState,
        models_ready: bool,
        local: bool,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        button_bg: gpui::Rgba,
        button_fg: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let model_open = self.agent_chat.settings.model_menu_open;
        let checking = fetch_state == ModelsFetchState::Checking;
        let model_label = if selected_model.trim().is_empty() {
            match fetch_state {
                ModelsFetchState::Checking => "Fetching models from API…".to_owned(),
                ModelsFetchState::Failed => "Fetch failed — click Refresh Models".to_owned(),
                ModelsFetchState::Idle => "Open list or click Refresh Models".to_owned(),
                ModelsFetchState::Ok => "Select a model".to_owned(),
            }
        } else {
            selected_model.clone()
        };
        let mut model_menu = div().flex().flex_col().gap(px(2.)).p(px(4.));
        if models.is_empty() {
            model_menu = model_menu.child(div().px(px(8.)).py(px(6.)).text_size(px(11.)).text_color(muted).child(model_label.clone()));
        } else {
            for (index, model) in models.iter().enumerate() {
                let active = model == &selected_model;
                let model_id = model.clone();
                model_menu = model_menu.child(
                    div()
                        .id(("orca-agent-model", index))
                        .w_full()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .when(active, |row| row.bg(button_bg).text_color(button_fg))
                        .when(!active, |row| row.text_color(fg).hover(|s| s.bg(hover)))
                        .child(model.clone())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                                workbench.agent_chat.settings.model.set_value(model_id.clone());
                                workbench.agent_chat.settings.model_menu_open = false;
                                // Re-detect so a 1M-context GGUF is not stuck on a generic 128K gauge.
                                workbench.agent_chat.settings.context_window = 0;
                                workbench.detect_agent_context_window(cx);
                                cx.notify();
                            }),
                        ),
                );
            }
        }
        let model_dropdown = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .id("orca-agent-model-dropdown")
                    .w_full()
                    .h(px(36.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .bg(self.color("editor.background"))
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .hover(|s| s.bg(hover))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(12.)).text_color(fg).child(model_label))
                    .child(div().text_size(px(11.)).text_color(muted).child(if model_open { "▲" } else { "▼" }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                            let opening = !workbench.agent_chat.settings.model_menu_open;
                            workbench.agent_chat.settings.model_menu_open = opening;
                            workbench.agent_chat.settings.provider_menu_open = false;
                            if opening
                                && !matches!(
                                    workbench.agent_chat.settings.fetch_state,
                                    ModelsFetchState::Checking | ModelsFetchState::Ok
                                )
                            {
                                workbench.probe_agent_provider(window, cx);
                            }
                            cx.notify();
                        }),
                    ),
            )
            .when(model_open, |el| {
                let scroll = self.agent_chat.settings.model_menu_scroll.clone();
                let scrolled = div()
                    .id("orca-agent-model-menu")
                    .w_full()
                    .h(px(260.))
                    .min_h_0()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .bg(self.color("input.background"))
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .on_scroll(cx.listener(|_, _: &gpui::ScrollEvent, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(model_menu.id("orca-agent-model-menu-items").w_full());
                el.child(scrolled)
            });

        let model_field = self.agent_settings_field(
            InputId::AgentModel,
            if local {
                "model id from your server (required)"
            } else {
                "custom model id (must appear in live list)"
            },
            false,
            window,
            cx,
        );

        let context_row = self.render_agent_context_window_row(fg, muted, border, hover, cx);

        let model_hint = if local {
            "Refresh Models when /models works, or type the id from your request body."
        } else {
            "Live list from the provider API. Add your API key on the Agents tab first."
        };
        let advanced_hint = if local {
            "Must match the \"model\" value your server accepts."
        } else {
            "Type an id only if it appears in the live list above."
        };

        div()
            .id("orca-agent-settings-model")
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.agent_settings_group_title("Model", fg))
            .child(self.agent_settings_labeled_block(
                "orca-agent-model-block",
                "Selected Model",
                model_hint,
                fg,
                muted,
                border,
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(8.))
                            .child(self.agent_settings_button("Refresh Models", FETCH_AGENT_MODELS_COMMAND, !checking, cx)),
                    )
                    .child(model_dropdown)
                    .into_any_element(),
            ))
            .when(models_ready || local, |panel| {
                panel.child(self.agent_settings_labeled_block(
                    "orca-agent-model-id-block",
                    "Model Id",
                    advanced_hint,
                    fg,
                    muted,
                    border,
                    model_field,
                ))
            })
            .child(self.agent_settings_group_title("Context Window", fg))
            .child(self.agent_settings_labeled_block(
                "orca-agent-context-block",
                "Token Limit",
                "Must match the model's real context length (e.g. Ollama context length). Detect reads it from the server; Save keeps it.",
                fg,
                muted,
                border,
                context_row,
            ))
            .into_any_element()
    }

    fn render_agent_context_window_row(
        &mut self,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let current = self.agent_chat.settings.context_window;
        let detected = self.agent_chat.settings.detected_context_window;
        let effective = if current > 0 {
            current
        } else {
            detected.unwrap_or_else(|| {
                agent_core::default_context_window(
                    self.agent_chat.settings.provider,
                    self.agent_chat.settings.model.value.trim(),
                )
            })
        };
        let presets: &[(usize, &str)] = &[
            (0, "Auto"),
            (32_768, "32K"),
            (128_000, "128K"),
            (200_000, "200K"),
            (262_144, "256K"),
            (524_288, "512K"),
            (1_048_576, "1M"),
        ];
        let mut chips = div().id("orca-agent-context-window").flex().flex_col().gap(px(8.));
        chips = chips.child(
            div()
                .text_size(px(11.))
                .text_color(muted)
                .child(format!(
                    "Active: {} tokens{}",
                    format_context_tokens(effective),
                    match detected {
                        Some(n) if current == 0 || current == n => format!(" · detected {}", format_context_tokens(n)),
                        Some(n) => format!(" · provider reports {}", format_context_tokens(n)),
                        None => String::new(),
                    }
                )),
        );
        let mut row = div().flex().flex_wrap().items_center().gap(px(6.));
        for &(tokens, label) in presets {
            let selected = current == tokens;
            row = row.child(
                div()
                    .id(("orca-agent-context-preset", tokens))
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(border)
                    .when(selected, |el| el.bg(hover))
                    .cursor_pointer()
                    .hover(|s| s.bg(hover))
                    .child(div().text_size(px(11.)).text_color(fg).child(label))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            workbench.agent_chat.settings.context_window = tokens;
                            if tokens == 0 {
                                workbench.detect_agent_context_window(cx);
                            }
                            cx.notify();
                        }),
                    ),
            );
        }
        row = row.child(
            div()
                .id("orca-agent-context-detect")
                .px(px(8.))
                .py(px(4.))
                .rounded(px(4.))
                .border_1()
                .border_color(border)
                .cursor_pointer()
                .hover(|s| s.bg(hover))
                .child(div().text_size(px(11.)).text_color(fg).child("Detect"))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                        // Force apply of the probed value even if an override was set.
                        workbench.agent_chat.settings.context_window = 0;
                        workbench.agent_chat.settings.status = "Detecting context window from provider…".into();
                        workbench.detect_agent_context_window(cx);
                        cx.notify();
                    }),
                ),
        );
        chips = chips.child(row);
        chips.into_any_element()
    }

    fn render_agent_settings_general(
        &mut self,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .id("orca-agent-settings-general")
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.agent_settings_group_title("Preferences", fg))
            .child(self.agent_settings_described_toggle(
                "orca-sc-format-on-write-general",
                "Format on Agent Write",
                "After the agent writes a file, run Format Document when a formatter exists.",
                AgentSettings::load(&self.agent_user_home(cx)).format_on_write,
                |workbench, cx| {
                    let home = workbench.agent_user_home(cx);
                    let mut settings = AgentSettings::load(&home);
                    settings.format_on_write = !settings.format_on_write;
                    let _ = settings.save(&home);
                    cx.notify();
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_described_toggle(
                "orca-sc-suggest-mode-general",
                "Suggest Mode Switch",
                "Before a turn, ask when intent heuristics disagree with the current mode.",
                AgentSettings::load(&self.agent_user_home(cx)).suggest_mode,
                |workbench, cx| {
                    let home = workbench.agent_user_home(cx);
                    let mut settings = AgentSettings::load(&home);
                    settings.suggest_mode = !settings.suggest_mode;
                    let _ = settings.save(&home);
                    cx.notify();
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_group_title("VS Code Settings", fg))
            .child(self.agent_settings_action_row(
                "orca-open-vscode-settings",
                "Editor Settings",
                "Open the native settings UI for themes, keybindings, and workspace preferences.",
                "Open",
                |workbench, window, cx| {
                    drop(workbench.execute_command("workbench.action.openSettings", vec![], window, cx));
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .into_any_element()
    }

    fn render_agent_settings_source_control(
        &mut self,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        button_bg: gpui::Rgba,
        button_fg: gpui::Rgba,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let _ = (button_bg, button_fg, window);
        let home = self.agent_user_home(cx);
        let sc = AgentSettings::load(&home).source_control;
        let product = "Orca";

        let review_label = match sc.review_provider.as_str() {
            "reviewCursor" => "Origin",
            "graphite" => "Graphite",
            "team_default" => "Team Default",
            _ => "GitHub",
        };
        let pr_dest_label = if sc.pr_link_destination == "externalBrowser" {
            "Default Browser"
        } else {
            "Inside Orca"
        };
        let approach_label = if sc.bugbot_deep_review_default { "Deep" } else { "Quick" };

        div()
            .id("orca-agent-settings-source-control")
            .flex()
            .flex_col()
            .gap(px(12.))
            // Pull Requests
            .child(self.agent_settings_group_title("Pull Requests", fg))
            .child(self.agent_settings_dropdown_row(
                "orca-sc-review-provider",
                "Review Provider",
                "Choose Origin, GitHub, or Graphite for pull request links on web and desktop.",
                review_label,
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| {
                        sc.review_provider = match sc.review_provider.as_str() {
                            "github" => "reviewCursor".into(),
                            "reviewCursor" => "graphite".into(),
                            "graphite" => "team_default".into(),
                            _ => "github".into(),
                        };
                    });
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_dropdown_row(
                "orca-sc-pr-link-destination",
                "PR Link Destination",
                &format!("Open pull request links inside {product} or in the default browser."),
                pr_dest_label,
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| {
                        sc.pr_link_destination = if sc.pr_link_destination == "inApp" {
                            "externalBrowser".into()
                        } else {
                            "inApp".into()
                        };
                    });
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_action_row(
                "orca-sc-manage-origin",
                "Manage Origin Settings",
                "Open Origin (origin.cursor.com) team and review preferences.",
                "Open",
                |workbench, window, cx| {
                    drop(workbench.open_link(
                        super::opener::Target::Text("https://origin.cursor.com".into()),
                        super::opener::OpenOptions::default(),
                        window,
                        cx,
                    ));
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            // Agent Review
            .child(self.agent_settings_group_title("Agent Review", fg))
            .child(self.agent_settings_described_toggle(
                "orca-sc-auto-review",
                "Start Agent Review on Commit",
                "Automatically review your changes for issues after each commit.",
                sc.auto_run_bugbot_on_commit,
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| sc.auto_run_bugbot_on_commit = !sc.auto_run_bugbot_on_commit);
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_described_toggle(
                "orca-sc-include-submodules",
                "Include Submodules in Agent Review",
                "Include changes from Git submodules in the review.",
                sc.bugbot_include_submodules,
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| sc.bugbot_include_submodules = !sc.bugbot_include_submodules);
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_described_toggle(
                "orca-sc-include-untracked",
                "Include Untracked Files in Agent Review",
                "Include untracked files (new files not yet added to Git) in the review.",
                sc.bugbot_include_untracked_files,
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| {
                        sc.bugbot_include_untracked_files = !sc.bugbot_include_untracked_files;
                    });
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_dropdown_row(
                "orca-sc-default-approach",
                "Default Approach",
                "Choose between quick or more thorough, higher-cost analysis.",
                approach_label,
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| {
                        sc.bugbot_deep_review_default = !sc.bugbot_deep_review_default;
                    });
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            // Attribution
            .child(self.agent_settings_group_title("Attribution", fg))
            .child(self.agent_settings_described_toggle(
                "orca-sc-commit-attribution",
                "Commit Attribution",
                &format!("Mark Agent commits as co-authored by {product}."),
                sc.attribute_commits_to_agent,
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| {
                        sc.attribute_commits_to_agent = !sc.attribute_commits_to_agent;
                    });
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_described_toggle(
                "orca-sc-pr-attribution",
                "PR Attribution",
                &format!("Mark pull requests as made with {product}."),
                sc.attribute_prs_to_agent,
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| sc.attribute_prs_to_agent = !sc.attribute_prs_to_agent);
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            // Branches
            .child(self.agent_settings_group_title("Branches", fg))
            .child(self.agent_settings_dropdown_row(
                "orca-sc-branch-prefix",
                "Branch Prefix",
                "Prefix for new branches created by Agent (e.g., orca/, username/).",
                sc.agent_branch_prefix.as_str(),
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| {
                        sc.agent_branch_prefix = match sc.agent_branch_prefix.as_str() {
                            "orca/" => "agent/".into(),
                            "agent/" => "cursor/".into(),
                            _ => "orca/".into(),
                        };
                    });
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_described_toggle(
                "orca-sc-worktree-cleanup",
                "Worktree Cleanup",
                "Automatically remove stale agent worktrees when the max count or size is exceeded.",
                sc.worktree_cleanup,
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| sc.worktree_cleanup = !sc.worktree_cleanup);
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_dropdown_row(
                "orca-sc-max-worktrees",
                "Max Worktrees",
                "Upper bound on concurrent agent worktrees kept on disk.",
                &sc.max_worktrees.to_string(),
                |workbench, cx| {
                    workbench.mutate_source_control(cx, |sc| {
                        sc.max_worktrees = match sc.max_worktrees {
                            10 => 20,
                            20 => 40,
                            40 => 80,
                            _ => 10,
                        };
                    });
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .into_any_element()
    }

    fn mutate_source_control(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut SourceControlSettings)) {
        let home = self.agent_user_home(cx);
        let mut settings = AgentSettings::load(&home);
        edit(&mut settings.source_control);
        let _ = settings.save(&home);
        cx.notify();
    }

    fn agent_settings_described_toggle(
        &self,
        id: &'static str,
        title: &str,
        description: &str,
        on: bool,
        toggle: impl Fn(&mut Workbench, &mut Context<Workbench>) + 'static,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let title: SharedString = title.to_owned().into();
        let description: SharedString = description.to_owned().into();
        div()
            .id(id)
            .w_full()
            .px(px(10.))
            .py(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(border)
            .bg(self.color("input.background"))
            .cursor_pointer()
            .hover(|s| s.bg(hover))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(px(12.5)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(title))
                    .when(!description.is_empty(), |col| {
                        col.child(div().text_size(px(11.)).text_color(muted).child(description))
                    }),
            )
            .child(
                div()
                    .w(px(36.))
                    .h(px(20.))
                    .rounded(px(10.))
                    .px(px(2.))
                    .flex()
                    .items_center()
                    .when(on, |el| el.bg(self.color("button.background")).justify_end())
                    .when(!on, |el| el.bg(border).justify_start())
                    .child(div().size(px(16.)).rounded_full().bg(self.color("editor.background"))),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                    toggle(workbench, cx);
                }),
            )
            .into_any_element()
    }

    fn agent_settings_dropdown_row(
        &self,
        id: &'static str,
        title: &str,
        description: &str,
        value: &str,
        cycle: impl Fn(&mut Workbench, &mut Context<Workbench>) + 'static,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let title: SharedString = title.to_owned().into();
        let description: SharedString = description.to_owned().into();
        let value: SharedString = value.to_owned().into();
        div()
            .id(id)
            .w_full()
            .px(px(10.))
            .py(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(border)
            .bg(self.color("input.background"))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(px(12.5)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(title))
                    .child(div().text_size(px(11.)).text_color(muted).child(description)),
            )
            .child(
                div()
                    .id(format!("{id}-value"))
                    .px(px(10.))
                    .py(px(5.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .cursor_pointer()
                    .hover(|s| s.bg(hover))
                    .text_size(px(12.))
                    .text_color(fg)
                    .child(value)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            cycle(workbench, cx);
                        }),
                    ),
            )
            .into_any_element()
    }

    fn render_agent_settings_behavior(
        &mut self,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let home = self.agent_user_home(cx);
        let loaded = AgentSettings::load(&home);
        div()
            .id("orca-agent-settings-behavior")
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.agent_settings_group_title("Editing", fg))
            .child(self.agent_settings_described_toggle(
                "format-on-write",
                "Format on Agent Write",
                "After the agent writes a file, run Format Document when a formatter exists.",
                loaded.format_on_write,
                |workbench, cx| {
                    let home = workbench.agent_user_home(cx);
                    let mut settings = AgentSettings::load(&home);
                    settings.format_on_write = !settings.format_on_write;
                    let _ = settings.save(&home);
                    cx.notify();
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_described_toggle(
                "suggest-mode",
                "Suggest Mode Switch",
                "Before a turn, ask when intent heuristics disagree with the current mode.",
                loaded.suggest_mode,
                |workbench, cx| {
                    let home = workbench.agent_user_home(cx);
                    let mut settings = AgentSettings::load(&home);
                    settings.suggest_mode = !settings.suggest_mode;
                    let _ = settings.save(&home);
                    cx.notify();
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_group_title("Step Budget", fg))
            .child({
                let steps_row = self.render_agent_max_steps_row(fg, muted, border, hover, cx);
                self.agent_settings_labeled_block(
                    "orca-agent-step-budget-block",
                    "Max Steps Per Turn",
                    "Max model/tool rounds per turn. Large workspaces get extra headroom automatically. Hitting the budget soft-stops so you can continue.",
                    fg,
                    muted,
                    border,
                    steps_row,
                )
            })
            .into_any_element()
    }

    fn render_agent_max_steps_row(
        &mut self,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let current = self.agent_chat.settings.max_steps;
        let presets: &[usize] = &[48, 96, 160, 256];
        let mut chips = div().id("orca-agent-max-steps").flex().flex_wrap().items_center().gap(px(6.));
        chips = chips.child(
            div()
                .text_size(px(11.))
                .text_color(muted)
                .child(format!("Current: {current}")),
        );
        for &steps in presets {
            let selected = current == steps;
            chips = chips.child(
                div()
                    .id(("orca-agent-max-steps-preset", steps))
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(border)
                    .when(selected, |el| el.bg(hover))
                    .cursor_pointer()
                    .hover(|s| s.bg(hover))
                    .child(div().text_size(px(11.)).text_color(fg).child(format!("{steps}")))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            workbench.agent_chat.settings.max_steps = steps;
                            let home = workbench.agent_user_home(cx);
                            let mut settings = AgentSettings::load(&home);
                            settings.max_steps = steps;
                            let _ = settings.save(&home);
                            cx.notify();
                        }),
                    ),
            );
        }
        chips.into_any_element()
    }

    fn render_agent_settings_integrations(
        &mut self,
        window: &mut Window,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .id("orca-agent-settings-integrations")
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.agent_settings_group_title("MCP Servers", fg))
            .child(self.agent_settings_group_hint(
                "Enable or disable tools from MCP servers configured in this workspace.",
                muted,
            ))
            .child(self.render_mcp_server_manager(fg, muted, border, hover, cx))
            .child(self.agent_settings_group_title("YepAPI", fg))
            .child(self.agent_settings_group_hint(
                "Optional paid SEO/data tools (MCP or HTTP). One key powers every enabled tool. Stored in the OS secret store, never mcp.json.",
                muted,
            ))
            .child(self.render_yepapi_integration(window, fg, muted, border, hover, cx))
            .into_any_element()
    }

    fn render_yepapi_integration(
        &mut self,
        window: &mut Window,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let enabled = self.agent_chat.settings.yepapi_enabled;
        let key_saved = self.agent_chat.settings.yepapi_key_saved;
        let status = self.agent_chat.settings.yepapi_status.clone();
        let balance = self.agent_chat.settings.yepapi_balance.clone();
        let spent = self.agent_chat.settings.yepapi_spent.clone();
        let transport = self.agent_chat.settings.yepapi_transport.to_string();
        let key_field = self.agent_settings_field(InputId::YepApiKey, "yep_sk_…", true, window, cx);
        let tools = self.agent_chat.settings.yepapi_tools.clone();

        let mut tool_list = div().flex().flex_col().gap(px(8.));
        for (index, (_id, mcp, cat, on)) in tools.iter().enumerate() {
            let mcp_name = mcp.to_string();
            let on = *on;
            tool_list = tool_list.child(
                div()
                    .id(("orca-yepapi-tool", index))
                    .w_full()
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(border)
                    .bg(self.color("input.background"))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .cursor_pointer()
                    .hover(|s| s.bg(hover))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(div().text_size(px(12.5)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(mcp.clone()))
                            .child(div().text_size(px(11.)).text_color(muted).child(cat.clone())),
                    )
                    .child(
                        div()
                            .w(px(36.))
                            .h(px(20.))
                            .rounded(px(10.))
                            .px(px(2.))
                            .flex()
                            .items_center()
                            .when(on, |el| el.bg(self.color("button.background")).justify_end())
                            .when(!on, |el| el.bg(border).justify_start())
                            .child(div().size(px(16.)).rounded_full().bg(self.color("editor.background"))),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            workbench.toggle_yepapi_tool(mcp_name.clone(), cx);
                        }),
                    ),
            );
        }

        div()
            .id("orca-yepapi-integration")
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(self.agent_settings_described_toggle(
                "orca-yepapi-enable",
                "Enable YepAPI Tools",
                "Allow the agent to call YepAPI tools when a key is saved.",
                enabled,
                |workbench, cx| {
                    workbench.toggle_yepapi_enabled(cx);
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        div()
                            .id("orca-yepapi-open-site")
                            .px(px(10.))
                            .py(px(5.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .hover(|s| s.bg(hover))
                            .text_size(px(12.))
                            .text_color(fg)
                            .child("Get API Key")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|_workbench, _: &gpui::MouseDownEvent, _, cx| {
                                    Self::open_yepapi_url(cx, YEPAPI_HOME_URL);
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("orca-yepapi-open-docs")
                            .px(px(10.))
                            .py(px(5.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .hover(|s| s.bg(hover))
                            .text_size(px(12.))
                            .text_color(fg)
                            .child("Docs")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|_workbench, _: &gpui::MouseDownEvent, _, cx| {
                                    Self::open_yepapi_url(cx, YEPAPI_DOCS_URL);
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("orca-yepapi-open-mcp-docs")
                            .px(px(10.))
                            .py(px(5.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .hover(|s| s.bg(hover))
                            .text_size(px(12.))
                            .text_color(fg)
                            .child("MCP Tools")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|_workbench, _: &gpui::MouseDownEvent, _, cx| {
                                    Self::open_yepapi_url(cx, YEPAPI_MCP_DOCS_URL);
                                }),
                            ),
                    ),
            )
            .child(self.agent_settings_labeled_block(
                "orca-yepapi-key-block",
                "API Key",
                if key_saved {
                    "Key saved in OS secret store — paste a new yep_sk_… below to replace it."
                } else {
                    "Create a free key at yepapi.com ($5 credit), paste yep_sk_… here, then Save."
                },
                fg,
                muted,
                border,
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(key_field)
                    .child(
                        div()
                            .flex()
                            .gap(px(8.))
                            .flex_wrap()
                            .child(
                                div()
                                    .id("orca-yepapi-save-key")
                                    .px(px(10.))
                                    .py(px(5.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(border)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(hover))
                                    .text_size(px(12.))
                                    .text_color(fg)
                                    .child("Save Key")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                                            workbench.save_yepapi_key(cx);
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("orca-yepapi-clear-key")
                                    .px(px(10.))
                                    .py(px(5.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(border)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(hover))
                                    .text_size(px(12.))
                                    .text_color(fg)
                                    .child("Clear Key")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                                            workbench.clear_yepapi_key(cx);
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("orca-yepapi-test")
                                    .px(px(10.))
                                    .py(px(5.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(border)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(hover))
                                    .text_size(px(12.))
                                    .text_color(fg)
                                    .child("Test Connection")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                                            workbench.test_yepapi_connection(window, cx);
                                        }),
                                    ),
                            ),
                    )
                    .into_any_element(),
            ))
            .child(self.agent_settings_dropdown_row(
                "orca-yepapi-transport",
                "Transport",
                "Call tools over MCP or direct HTTP.",
                if transport == "http" { "HTTP" } else { "MCP" },
                |workbench, cx| {
                    let next = if workbench.agent_chat.settings.yepapi_transport.to_string() == "mcp" {
                        "http"
                    } else {
                        "mcp"
                    };
                    workbench.set_yepapi_transport(next, cx);
                },
                fg,
                muted,
                border,
                hover,
                cx,
            ))
            .child(self.agent_settings_group_hint(
                "Tools are deny-by-default — toggle On; each call uses your saved YepAPI key.",
                muted,
            ))
            .child({
                let scroll = self.agent_chat.settings.yepapi_tools_scroll.clone();
                div()
                    .id("orca-yepapi-tools-scroll")
                    .w_full()
                    .max_h(px(220.))
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .on_scroll(cx.listener(|_, _: &gpui::ScrollEvent, _, cx| {
                        cx.stop_propagation();
                    }))
                    .child(tool_list)
            })
            .child(
                div()
                    .flex()
                    .gap(px(12.))
                    .child(div().text_size(px(11.5)).text_color(muted).child(format!(
                        "Balance: {}",
                        if balance.is_empty() { "—" } else { balance.as_ref() }
                    )))
                    .child(div().text_size(px(11.5)).text_color(muted).child(format!(
                        "Usage: {}",
                        if spent.is_empty() { "—" } else { spent.as_ref() }
                    ))),
            )
            .when(!status.is_empty(), |panel| panel.child(self.agent_settings_group_hint(status.as_ref(), muted)))
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        div()
                            .id("orca-yepapi-uninstall")
                            .px(px(10.))
                            .py(px(5.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .hover(|s| s.bg(hover))
                            .text_size(px(12.))
                            .text_color(fg)
                            .child("Uninstall")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                                    workbench.uninstall_yepapi(false, cx);
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("orca-yepapi-uninstall-wipe")
                            .px(px(10.))
                            .py(px(5.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .hover(|s| s.bg(hover))
                            .text_size(px(12.))
                            .text_color(fg)
                            .child("Uninstall + Wipe Key")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                                    workbench.uninstall_yepapi(true, cx);
                                }),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_mcp_server_manager(
        &self,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let servers = &self.agent_chat.settings.mcp_servers;
        if servers.is_empty() {
            return div()
                .text_size(px(11.))
                .text_color(muted)
                .child("No MCP servers configured. Add mcpServers to .orca/mcp.json or run /import-cursor.")
                .into_any_element();
        }
        let mut list = div().flex().flex_col().gap(px(8.));
        for (index, server) in servers.iter().enumerate() {
            let name = server.name.clone();
            let enabled = server.enabled;
            let summary = server.summary.clone();
            list = list.child(
                div()
                    .id(("orca-mcp-row", index))
                    .w_full()
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(border)
                    .bg(self.color("input.background"))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .cursor_pointer()
                    .hover(|s| s.bg(hover))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(div().text_size(px(12.5)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(name.clone()))
                            .child(div().truncate().text_size(px(11.)).text_color(muted).child(summary)),
                    )
                    .child(
                        div()
                            .w(px(36.))
                            .h(px(20.))
                            .rounded(px(10.))
                            .px(px(2.))
                            .flex()
                            .items_center()
                            .when(enabled, |el| el.bg(self.color("button.background")).justify_end())
                            .when(!enabled, |el| el.bg(border).justify_start())
                            .child(div().size(px(16.)).rounded_full().bg(self.color("editor.background"))),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                            workbench.toggle_mcp_server(name.clone(), window, cx);
                        }),
                    ),
            );
        }
        let scroll = self.agent_chat.settings.mcp_list_scroll.clone();
        div()
            .id("orca-mcp-server-list")
            .w_full()
            .max_h(px(220.))
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .on_scroll(cx.listener(|_, _: &gpui::ScrollEvent, _, cx| {
                cx.stop_propagation();
            }))
            .child(list)
            .into_any_element()
    }

    /// Shared subsection title used by every settings tab.
    fn agent_settings_group_title(&self, title: &str, fg: gpui::Rgba) -> gpui::AnyElement {
        div()
            .w_full()
            .pt(px(2.))
            .text_size(px(13.))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(fg)
            .child(SharedString::from(title.to_owned()))
            .into_any_element()
    }

    /// Shared hint under a group title or control label.
    fn agent_settings_group_hint(&self, hint: &str, muted: gpui::Rgba) -> gpui::AnyElement {
        div()
            .w_full()
            .text_size(px(11.5))
            .line_height(px(16.))
            .text_color(muted)
            .child(SharedString::from(hint.to_owned()))
            .into_any_element()
    }

    /// Card shell shared by labeled controls across tabs.
    fn agent_settings_card(&self, id: impl Into<gpui::ElementId>, border: gpui::Rgba, child: gpui::AnyElement) -> gpui::AnyElement {
        div()
            .id(id)
            .w_full()
            .px(px(10.))
            .py(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(border)
            .bg(self.color("input.background"))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(child)
            .into_any_element()
    }

    /// Title + hint + control stacked inside a card (Connection / Models / Integrations).
    fn agent_settings_labeled_block(
        &self,
        id: impl Into<gpui::ElementId>,
        title: &str,
        hint: &str,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        control: gpui::AnyElement,
    ) -> gpui::AnyElement {
        self.agent_settings_card(
            id,
            border,
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(div().text_size(px(12.5)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(SharedString::from(title.to_owned())))
                .child(div().text_size(px(11.)).line_height(px(15.)).text_color(muted).child(SharedString::from(hint.to_owned())))
                .child(control)
                .into_any_element(),
        )
    }

    /// Action row: description on the left, button on the right (General / Source Control).
    fn agent_settings_action_row(
        &self,
        id: &'static str,
        title: &str,
        description: &str,
        action: &str,
        on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .id(id)
            .w_full()
            .px(px(10.))
            .py(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(border)
            .bg(self.color("input.background"))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(px(12.5)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(SharedString::from(title.to_owned())))
                    .child(div().text_size(px(11.)).text_color(muted).child(SharedString::from(description.to_owned()))),
            )
            .child(
                div()
                    .id(format!("{id}-action"))
                    .px(px(12.))
                    .py(px(5.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .cursor_pointer()
                    .hover(|s| s.bg(hover))
                    .text_size(px(12.))
                    .text_color(fg)
                    .child(SharedString::from(action.to_owned()))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            on_click(workbench, window, cx);
                        }),
                    ),
            )
            .into_any_element()
    }

    fn agent_settings_field(&mut self, id: InputId, placeholder: &str, password: bool, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let focused = self.input_focus(id).is_focused(window);
        let look = InputLook {
            password,
            placeholder: Some(placeholder.into()),
            focused,
        };
        let field_id = match id {
            InputId::AgentApiKey => "orca-agent-api-key-field",
            InputId::AgentModel => "orca-agent-model-field",
            InputId::AgentBaseUrl => "orca-agent-base-url-field",
            InputId::YepApiKey => "orca-yepapi-key-field",
            _ => "orca-agent-settings-field",
        };
        div()
            .id(field_id)
            .w_full()
            .h(px(36.))
            .px(px(10.))
            .rounded(px(6.))
            .border_1()
            .border_color(self.color(if focused { "focusBorder" } else { "input.border" }))
            .bg(self.color("editor.background"))
            .flex()
            .items_center()
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                    window.focus(&workbench.input_focus(id).clone(), cx);
                    workbench.blink_caret(id, window, cx);
                    cx.notify();
                }),
            )
            .child(div().flex_1().min_w_0().h_full().flex().child(self.input_text(id, look, cx)))
            .into_any_element()
    }

    fn agent_settings_toggle_row(
        &self,
        id: &'static str,
        label: &'static str,
        on: bool,
        toggle: impl Fn(&mut Workbench, &mut Context<Workbench>) + 'static,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        // Same card + switch chrome as described toggles (no description).
        self.agent_settings_described_toggle(id, label, "", on, toggle, fg, muted, border, hover, cx)
    }

    fn agent_settings_button(&self, label: &'static str, command: &'static str, enabled: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .id(command)
            .px(px(10.))
            .py(px(5.))
            .rounded(px(6.))
            .border_1()
            .border_color(self.color("input.border"))
            .when(enabled, |btn| btn.cursor_pointer().hover(|style| style.bg(self.color("toolbar.hoverBackground"))))
            .when(!enabled, |btn| btn.opacity(0.4))
            .text_size(px(12.))
            .text_color(self.color("foreground"))
            .child(label)
            .when(enabled, |btn| {
                btn.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                        drop(workbench.execute_command(command, vec![], window, cx));
                    }),
                )
            })
            .into_any_element()
    }
}

fn format_context_tokens(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        if (millions - millions.round()).abs() < 0.05 {
            format!("{}M", millions.round() as usize)
        } else {
            format!("{millions:.1}M")
        }
    } else if tokens >= 1_000 {
        let thousands = tokens as f64 / 1_000.0;
        if (thousands - thousands.round()).abs() < 0.05 {
            format!("{}K", thousands.round() as usize)
        } else {
            format!("{thousands:.1}K")
        }
    } else {
        tokens.to_string()
    }
}

/// Catch common cross-provider key mix-ups before we hit a cryptic HTTP 404/401.
fn provider_key_hint(provider: ProviderKind, key: &str) -> Option<String> {
    let key = key.trim();
    match provider {
        ProviderKind::Nvidia if key.starts_with("yep_sk_") => Some(
            "NVIDIA_API_KEY looks like a YepAPI tool key (yep_sk_…). Use an nvapi-… key from build.nvidia.com / NGC for NVIDIA NIM.".into(),
        ),
        ProviderKind::Nvidia if !key.is_empty() && !key.starts_with("nvapi-") => Some(
            "NVIDIA NIM keys usually start with nvapi-. Paste the key from build.nvidia.com, not a Gemini/OpenAI/YepAPI key.".into(),
        ),
        ProviderKind::Groq if !key.is_empty() && !key.starts_with("gsk_") => Some(
            "Groq keys usually start with gsk_. Create one at console.groq.com and set GROQ_API_KEY.".into(),
        ),
        _ => None,
    }
}
