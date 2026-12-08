//! Orca Agent settings panel: provider, model, base URL, API key (secret store).

use std::path::Path;
use std::sync::Arc;
use std::thread;

use agent_core::{list_provider_models, AgentSettings, Provider, ProviderKind};
use futures::StreamExt;
use gpui::{
    App, Context, FocusHandle, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString, Styled, Window, div, prelude::*, px,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ModelsFetchState {
    #[default]
    Idle,
    Checking,
    Ok,
    Failed,
}

pub(crate) struct AgentSettingsForm {
    pub open: bool,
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
    /// Models returned by the last successful provider probe.
    pub fetched_models: Vec<String>,
    pub fetch_state: ModelsFetchState,
    /// Generation counter so stale probe replies are ignored.
    pub fetch_generation: u64,
}

impl AgentSettingsForm {
    pub fn new(cx: &mut gpui::App) -> Self {
        Self {
            open: false,
            provider: ProviderKind::OpenAi,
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
            fetched_models: Vec::new(),
            fetch_state: ModelsFetchState::Idle,
            fetch_generation: 0,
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
        return Err("No API key configured. Open Agent Settings (gear) to add one, or enable Offline mock.".into());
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
        self.agent_chat.settings.open = true;
        self.agent_chat.settings.status = SharedString::default();
        // Probe current provider when a key (or Ollama) is already available.
        self.probe_agent_provider(window, cx);
        cx.notify();
    }

    fn select_agent_provider(&mut self, kind: ProviderKind, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_chat.settings.provider = kind;
        self.agent_chat.settings.model.set_value(String::new());
        self.agent_chat.settings.base_url.set_value(kind.default_base_url().to_owned());
        self.agent_chat.settings.key_saved = agent_secrets::has(kind.id());
        self.agent_chat.settings.api_key.set_value(String::new());
        self.agent_chat.settings.reset_models();
        self.agent_chat.settings.status = format!("Checking {}…", kind.label()).into();
        self.probe_agent_provider(window, cx);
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

    /// Check connection and fetch models for the selected provider (off the UI thread).
    pub(super) fn probe_agent_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_chat.settings.use_mock {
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
            self.agent_chat.settings.status = format!("Paste an API key for {}, then check connection", provider.label()).into();
            cx.notify();
            return;
        }

        self.agent_chat.settings.fetch_generation += 1;
        let generation = self.agent_chat.settings.fetch_generation;
        self.agent_chat.settings.fetch_state = ModelsFetchState::Checking;
        self.agent_chat.settings.fetched_models.clear();
        self.agent_chat.settings.status = format!("Checking connection to {}…", provider.label()).into();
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
                        workbench.agent_chat.settings.status = "Connected, but no chat models were returned".into();
                    }
                    Ok(models) => {
                        workbench.agent_chat.settings.fetch_state = ModelsFetchState::Ok;
                        let current = workbench.agent_chat.settings.model.value.trim().to_owned();
                        if current.is_empty() || !models.iter().any(|model| model == &current) {
                            if let Some(first) = models.first() {
                                workbench.agent_chat.settings.model.set_value(first.clone());
                            }
                        }
                        workbench.agent_chat.settings.status = format!("Connected · {} model(s) — pick one below", models.len()).into();
                        workbench.agent_chat.settings.fetched_models = models;
                    }
                    Err(error) => {
                        workbench.agent_chat.settings.fetch_state = ModelsFetchState::Failed;
                        workbench.agent_chat.settings.fetched_models.clear();
                        workbench.agent_chat.settings.status = format!("Connection failed: {error}").into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_agent_settings(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let home = self.agent_user_home(cx);
        let form = &self.agent_chat.settings;
        if !form.use_mock && form.fetch_state != ModelsFetchState::Ok {
            self.agent_chat.settings.status = "Check connection and pick a model before saving".into();
            cx.notify();
            return;
        }
        if form.model.value.trim().is_empty() {
            self.agent_chat.settings.status = "Select a model from the list (or type a custom id after a successful check)".into();
            cx.notify();
            return;
        }

        let mut settings = AgentSettings::load(&home);
        settings.provider = form.provider;
        settings.model = form.model.value.clone();
        settings.api_base_url = form.base_url.value.clone();
        if settings.api_base_url.trim().is_empty() {
            settings.api_base_url = form.provider.default_base_url().into();
        }
        settings.api_key_env = form.provider.default_api_key_env().into();
        settings.use_mock = form.use_mock;

        let key = form.api_key.value.trim().to_owned();
        if !key.is_empty() {
            if let Err(error) = agent_secrets::set(form.provider.id(), &key) {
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
        let provider = self.agent_chat.settings.provider;
        let key_saved = self.agent_chat.settings.key_saved;
        let mock = self.agent_chat.settings.use_mock;
        let status = self.agent_chat.settings.status.clone();
        let fetch_state = self.agent_chat.settings.fetch_state;
        let models = self.agent_chat.settings.fetched_models.clone();
        let selected_model = self.agent_chat.settings.model.value.clone();
        let models_ready = fetch_state == ModelsFetchState::Ok;
        let key_hint = if key_saved {
            "Saved in OS secret store — paste to replace, then Check Connection"
        } else {
            "Paste API key, then Check Connection to load models"
        };

        let mut provider_row = div().flex().flex_wrap().gap(px(6.));
        for (index, kind) in ProviderKind::all().iter().copied().enumerate() {
            let active = kind == provider;
            let label = kind.label();
            provider_row = provider_row.child(
                div()
                    .id(("orca-agent-provider", index))
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(border)
                    .when(active, |chip| chip.bg(button_bg).text_color(button_fg))
                    .when(!active, |chip| chip.text_color(fg).hover(|style| style.bg(hover)))
                    .cursor_pointer()
                    .child(label)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                            workbench.select_agent_provider(kind, window, cx);
                        }),
                    ),
            );
        }

        let mut model_chips = div().id("orca-agent-model-chips").flex().flex_wrap().gap(px(6.)).max_h(px(180.)).overflow_y_scroll();
        if models.is_empty() {
            model_chips = model_chips.child(
                div()
                    .text_size(px(11.))
                    .text_color(muted)
                    .child(match fetch_state {
                        ModelsFetchState::Checking => "Fetching models…",
                        ModelsFetchState::Failed => "Fix connection, then try again",
                        ModelsFetchState::Idle => "Select a provider and check connection to load models",
                        ModelsFetchState::Ok => "No models listed",
                    }),
            );
        } else {
            for (index, model) in models.iter().enumerate() {
                let active = model == &selected_model;
                let model_id = model.clone();
                model_chips = model_chips.child(
                    div()
                        .id(("orca-agent-model", index))
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(border)
                        .when(active, |chip| chip.bg(button_bg).text_color(button_fg))
                        .when(!active, |chip| chip.text_color(fg).hover(|style| style.bg(hover)))
                        .cursor_pointer()
                        .child(model.clone())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                                workbench.agent_chat.settings.model.set_value(model_id.clone());
                                cx.notify();
                            }),
                        ),
                );
            }
        }

        let base_field = self.agent_settings_field(InputId::AgentBaseUrl, provider.default_base_url(), false, window, cx);
        let key_field = self.agent_settings_field(InputId::AgentApiKey, "sk-…", true, window, cx);
        let model_field = self.agent_settings_field(InputId::AgentModel, "custom model id (optional)", false, window, cx);
        let checking = fetch_state == ModelsFetchState::Checking;

        let body = div()
            .id("orca-agent-settings-body")
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(12.))
            .child(div().text_size(px(14.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(fg).child("Agent Settings"))
            .child(div().text_size(px(11.)).text_color(muted).child("1. Provider — connection is checked when you select one"))
            .child(provider_row)
            .when(provider.shows_base_url(), |panel| {
                panel.child(div().text_size(px(11.)).text_color(muted).child("Base URL")).child(base_field)
            })
            .when(provider.needs_api_key(), |panel| {
                panel.child(div().text_size(px(11.)).text_color(muted).child(key_hint)).child(key_field)
            })
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(self.agent_settings_button("Check Connection", FETCH_AGENT_MODELS_COMMAND, !checking, cx)),
            )
            .child(div().text_size(px(11.)).text_color(muted).child("2. Model — pick from the provider list after a successful check"))
            .child(model_chips)
            .when(models_ready, |panel| {
                panel
                    .child(div().text_size(px(11.)).text_color(muted).child("Or type a custom model id"))
                    .child(model_field)
            })
            .child(
                div()
                    .id("orca-agent-mock-toggle")
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .cursor_pointer()
                    .child(div().text_size(px(13.)).text_color(fg).child(if mock { "☑ Offline mock" } else { "☐ Offline mock" }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                            workbench.agent_chat.settings.use_mock = !workbench.agent_chat.settings.use_mock;
                            workbench.probe_agent_provider(window, cx);
                            cx.notify();
                        }),
                    ),
            )
            .when(!status.is_empty(), |panel| panel.child(div().text_size(px(11.)).text_color(muted).child(status)))
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .mt(px(8.))
                    .pb(px(8.))
                    .child(self.agent_settings_button("Save", SAVE_AGENT_SETTINGS_COMMAND, models_ready || mock, cx))
                    .child(self.agent_settings_button("Clear Key", CLEAR_AGENT_KEY_COMMAND, provider.needs_api_key(), cx))
                    .child(self.agent_settings_button("Close", CLOSE_AGENT_SETTINGS_COMMAND, true, cx)),
            );

        self.scrollable("orca-agent-settings-scroll", None, body, cx)
            .id("orca-agent-settings")
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(bg)
            .into_any_element()
    }

    fn agent_settings_field(&mut self, id: InputId, placeholder: &str, password: bool, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let focused = self.input_focus(id).is_focused(window);
        let look = InputLook {
            password,
            placeholder: Some(placeholder.into()),
            focused,
        };
        div()
            .w_full()
            .h(px(32.))
            .px(px(8.))
            .rounded(px(4.))
            .border_1()
            .border_color(self.color(if focused { "focusBorder" } else { "input.border" }))
            .bg(self.color("input.background"))
            .flex()
            .items_center()
            .child(div().flex_1().min_w_0().h_full().flex().child(self.input_text(id, look, cx)))
            .into_any_element()
    }

    fn agent_settings_button(&self, label: &'static str, command: &'static str, enabled: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .id(command)
            .px(px(10.))
            .py(px(5.))
            .rounded(px(4.))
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
