//! ORRRCSVS overlay: in-IDE Agent chat (Cursor-style secondary side bar).
//! Runs `agent-core` in-process off the UI thread — no separate `orca-agent.exe`.
//! Not a VSRustium 1:1 port unit.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use agent_core::{
    AgentEvent, AgentLoop, AgentMode, ChangeKind, ChangeSummary, ChangeTracker, ContextAssembler, LoopConfig, Message, PendingApproval, Role, ToolRegistry, TurnHints,
    approval_channel,
};
use config::configuration::Overrides;
use futures::StreamExt;
use gpui::{
    App, AppContext, Context, FocusHandle, InteractiveElement, IntoElement, MouseButton, ParentElement, ScrollHandle, SharedString, Styled, Window, div,
    point, prelude::FluentBuilder, px, relative,
};
use search::ripgrep::Cancellation;
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use super::Workbench;
use super::agent_chat_changes::EditCard;
use super::agent_chat_md;
use super::agent_settings::{self, AgentSettingsForm, OPEN_AGENT_SETTINGS_COMMAND};
use super::input_box_view::{InputId, InputLook, InputView};
use super::layout::Part;
use super::panel::PanelView;
use super::view_locations::location_code;
use crate::anything_quick_access::FileEntry;
use crate::command_palette::MenuItem as PaletteItem;
use crate::commands::Outcome;
use crate::input_box::InputBox;
use crate::notifications::{Notification, Severity};

/// Max rows shown in the @-mention popup.
const MENTION_SUGGEST_LIMIT: usize = 12;

pub(crate) const AGENT_CONTAINER_ID: &str = "workbench.view.orcaAgent";
pub(crate) const AGENT_VIEW_ID: &str = "workbench.panel.orcaAgent.view";
pub(crate) const OPEN_AGENT_COMMAND: &str = "orr.workbench.action.openAgentChat";
pub(crate) const ASK_AGENT_COMMAND: &str = "orr.workbench.action.askAgent";
pub(crate) const CLEAR_AGENT_COMMAND: &str = "orr.workbench.action.clearAgentChat";

static AGENT_RUNNING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, Default)]
pub(crate) struct ChatLine {
    pub role: SharedString,
    pub text: SharedString,
    /// Set on `edit` lines: the file write the line stands for.
    pub edit: Option<EditCard>,
}

/// Active `@path` token under the caret + filtered file matches.
#[derive(Clone, Debug, Default)]
pub(crate) struct MentionSuggest {
    pub query: String,
    pub token_start: usize,
    pub token_end: usize,
    pub items: Vec<String>,
    pub selected: usize,
}

pub(crate) struct AgentChat {
    pub lines: Vec<ChatLine>,
    pub mode: AgentChatMode,
    /// When true, use the offline mock provider (explicit settings toggle only).
    pub use_mock: bool,
    pub status: SharedString,
    /// Streaming assistant text for the active turn (flushed into `lines` on Done).
    pub streaming: String,
    /// In-panel composer (right AuxiliaryBar only — never QuickInput / center header).
    pub input: InputBox,
    pub input_view: InputView,
    pub input_focus: FocusHandle,
    /// Workspace-relative file paths for @-mention filtering.
    pub mention_files: Vec<String>,
    pub mention_files_loading: bool,
    pub mention: Option<MentionSuggest>,
    pub settings: AgentSettingsForm,
    /// Transcript scroll; stick to bottom while the user hasn't scrolled away.
    pub scroll: ScrollHandle,
    pub stick_to_bottom: bool,
    /// Every file the agent wrote this session; shared with the running loop.
    pub changes: ChangeTracker,
    /// `changes.list()`, cached: refreshed when it changes, never computed while rendering.
    pub change_list: Vec<ChangeSummary>,
    /// A command the loop is waiting to run; answered from the approval card.
    pub pending_approval: Option<PendingApproval>,
    /// Stops the running turn.
    pub cancel: Option<watch::Sender<bool>>,
}

impl AgentChat {
    pub fn new(cx: &mut App) -> Self {
        Self {
            lines: Vec::new(),
            mode: AgentChatMode::Agent,
            use_mock: false,
            status: SharedString::default(),
            streaming: String::new(),
            input: InputBox::default(),
            input_view: InputView::default(),
            input_focus: cx.focus_handle().tab_stop(true),
            mention_files: Vec::new(),
            mention_files_loading: false,
            mention: None,
            settings: AgentSettingsForm::new(cx),
            scroll: ScrollHandle::new(),
            stick_to_bottom: true,
            changes: ChangeTracker::new(),
            change_list: Vec::new(),
            pending_approval: None,
            cancel: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AgentChatMode {
    Ask,
    #[default]
    Agent,
    Plan,
}

impl AgentChatMode {
    fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Agent => "Agent",
            Self::Plan => "Plan",
        }
    }

    fn cycle(self) -> Self {
        match self {
            Self::Ask => Self::Agent,
            Self::Agent => Self::Plan,
            Self::Plan => Self::Ask,
        }
    }

    fn to_core(self) -> AgentMode {
        match self {
            Self::Ask => AgentMode::Ask,
            Self::Agent => AgentMode::Agent,
            Self::Plan => AgentMode::Plan,
        }
    }
}

/// Events from the background agent thread → UI.
enum UiUpdate {
    Token(String),
    ToolStarted(String),
    ToolFinished { name: String, content: String, is_error: bool },
    FileChanged { path: String, kind: ChangeKind, added: usize, removed: usize, diff: String },
    Notice(String),
    Approval(PendingApproval),
    Done,
    Error(String),
}

/// Tools whose success is shown as an edit card instead of a tool line.
fn is_edit_tool(name: &str) -> bool {
    matches!(name, "edit_file" | "write_file" | "apply_patch" | "delete_file")
}

impl Workbench {
    pub(super) fn register_agent_chat(&mut self, cx: &mut Context<Self>) {
        self.register_agent_settings_commands();
        self.apply_agent_settings_from_disk(cx);

        self.register_panel_view(PanelView {
            id: AGENT_CONTAINER_ID,
            view_id: AGENT_VIEW_ID,
            title: "Orca Agent",
            open: |workbench, window, cx| {
                workbench.open_agent_panel(window, cx);
            },
            render: |workbench, window, cx| workbench.render_agent_chat(window, cx),
            actions: |workbench, window, cx| workbench.agent_chat_actions(window, cx),
            visible: |_| true,
            badge: |_| None,
        });

        self.place_agent_in_auxiliary_bar();
        self.workspace_storage.lock().unwrap().set("workbench.auxiliarybar.activepanelid", AGENT_CONTAINER_ID.to_string());

        self.commands.register(OPEN_AGENT_COMMAND, |workbench, _, window, cx| {
            workbench.open_agent_panel(window, cx);
            Outcome::done()
        });
        self.commands.register(ASK_AGENT_COMMAND, |workbench, _, window, cx| {
            workbench.focus_agent_chat_input(window, cx);
            Outcome::done()
        });
        self.commands.register("orr.workbench.action.acceptAgentChat", |workbench, _, window, cx| {
            workbench.accept_agent_chat_input(window, cx);
            Outcome::done()
        });
        self.commands.register(CLEAR_AGENT_COMMAND, |workbench, _, _, cx| {
            workbench.agent_chat.lines.clear();
            workbench.agent_chat.streaming.clear();
            workbench.agent_chat.status = SharedString::from("");
            workbench.agent_chat.input.set_value(String::new());
            workbench.agent_chat.stick_to_bottom = true;
            workbench.agent_chat.scroll.set_offset(point(px(0.), px(0.)));
            cx.notify();
            Outcome::done()
        });
        self.commands.register("orr.workbench.action.cycleAgentMode", |workbench, _, _, cx| {
            workbench.agent_chat.mode = workbench.agent_chat.mode.cycle();
            cx.notify();
            Outcome::done()
        });
        self.commands.register("orr.workbench.action.toggleAgentMock", |workbench, _, _, cx| {
            workbench.agent_chat.use_mock = !workbench.agent_chat.use_mock;
            workbench.agent_chat.settings.use_mock = workbench.agent_chat.use_mock;
            let home = workbench.agent_user_home(cx);
            let mut settings = agent_core::AgentSettings::load(&home);
            settings.use_mock = workbench.agent_chat.use_mock;
            let _ = settings.save(&home);
            cx.notify();
            Outcome::done()
        });

        for item in [open_agent_palette_item(), ask_agent_palette_item(), agent_settings_palette_item()] {
            if !self.quick_access.menu.iter().any(|existing| existing.id == item.id) {
                self.quick_access.menu.push(item);
            }
        }
    }

    pub(super) fn open_agent_panel(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.place_agent_in_auxiliary_bar();
        self.workspace_storage.lock().unwrap().set("workbench.auxiliarybar.activepanelid", AGENT_CONTAINER_ID.to_string());
        self.set_part_hidden(Part::AuxiliaryBar, false, cx);
        self.show_view_container(AGENT_CONTAINER_ID, cx);
        cx.notify();
    }

    fn place_agent_in_auxiliary_bar(&mut self) {
        let mut customizations = self.view_customizations();
        let locations = customizations["viewContainerLocations"].as_object_mut().expect("normalized");
        if locations.get(AGENT_CONTAINER_ID).and_then(|value| value.as_u64()) != Some(location_code(Part::AuxiliaryBar)) {
            locations.insert(AGENT_CONTAINER_ID.to_owned(), json!(location_code(Part::AuxiliaryBar)));
            self.save_view_customizations(&customizations);
        }
    }

    pub(super) fn agent_status_item(&self, foreground: gpui::Rgba, cx: &mut Context<Self>) -> gpui::AnyElement {
        let label = if self.agent_chat.use_mock { "Agent (mock)" } else { "Agent" };
        div()
            .id("status.orcaAgent")
            .h_full()
            .px(px(8.))
            .flex()
            .items_center()
            .cursor_pointer()
            .text_color(foreground)
            .hover(|style| style.bg(self.color("statusBarItem.hoverBackground")))
            .child(label)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    workbench.focus_agent_chat_input(window, cx);
                }),
            )
            .into_any_element()
    }

    /// Opens the right AuxiliaryBar agent panel and focuses the in-panel composer.
    pub(super) fn focus_agent_chat_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_agent_panel(window, cx);
        window.focus(&self.agent_chat.input_focus.clone(), cx);
        self.blink_caret(InputId::AgentChat, window, cx);
        cx.notify();
    }

    pub(super) fn edit_agent_chat_input(&mut self, edit: impl FnOnce(&mut InputBox), window: &mut Window, cx: &mut Context<Self>) {
        edit(&mut self.agent_chat.input);
        self.refresh_mention_suggest(window, cx);
        cx.notify();
    }

    /// Submit the in-panel composer (Enter). Never uses QuickInput.
    /// When an @-mention popup is open, Enter accepts the highlighted file instead.
    pub(super) fn accept_agent_chat_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_chat.mention.as_ref().is_some_and(|m| !m.items.is_empty()) {
            self.accept_mention_suggest(window, cx);
            return;
        }
        let prompt = self.agent_chat.input.value.trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        self.agent_chat.input.set_value(String::new());
        self.agent_chat.mention = None;
        cx.notify();
        self.start_agent_run(prompt, window, cx);
    }

    /// True when the @-file suggestion popup is open with matches.
    pub(super) fn agent_mention_open(&self) -> bool {
        self.agent_chat.mention.as_ref().is_some_and(|m| !m.items.is_empty())
    }

    pub(super) fn move_mention_suggest(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(mention) = self.agent_chat.mention.as_mut() else { return };
        if mention.items.is_empty() {
            return;
        }
        let len = mention.items.len() as isize;
        let next = (mention.selected as isize + delta).rem_euclid(len) as usize;
        mention.selected = next;
        cx.notify();
    }

    pub(super) fn dismiss_mention_suggest(&mut self, cx: &mut Context<Self>) {
        self.agent_chat.mention = None;
        cx.notify();
    }

    pub(super) fn accept_mention_suggest(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mention) = self.agent_chat.mention.clone() else { return };
        let Some(path) = mention.items.get(mention.selected).cloned() else { return };
        let start = mention.token_start;
        let end = mention.token_end.min(self.agent_chat.input.len());
        let insert = format!("@{path} ");
        self.edit_agent_chat_input(
            |input| {
                input.insert(Some(start..end), &insert);
            },
            window,
            cx,
        );
        // After insert the caret is past the path; clear popup until the next @.
        self.agent_chat.mention = None;
        cx.notify();
    }

    fn refresh_mention_suggest(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.agent_chat.input.value.clone();
        let caret = self.agent_chat.input.selection.1.min(value.chars().count());
        let Some((token_start, query, token_end)) = active_at_token(&value, caret) else {
            self.agent_chat.mention = None;
            return;
        };
        self.ensure_mention_files(window, cx);
        let items = filter_mention_files(&self.agent_chat.mention_files, &query, MENTION_SUGGEST_LIMIT);
        let selected = self
            .agent_chat
            .mention
            .as_ref()
            .and_then(|prev| {
                items
                    .iter()
                    .position(|item| prev.items.get(prev.selected) == Some(item))
            })
            .unwrap_or(0);
        self.agent_chat.mention = Some(MentionSuggest {
            query,
            token_start,
            token_end,
            items,
            selected,
        });
    }

    fn ensure_mention_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_chat.mention_files_loading || !self.agent_chat.mention_files.is_empty() {
            // Always refresh open editors into the front of the list.
            self.seed_mention_files_from_editors();
            return;
        }
        self.seed_mention_files_from_editors();
        let folders: Vec<PathBuf> = self.workspace().iter().flat_map(|workspace| &workspace.folders).map(|folder| folder.path.clone()).collect();
        if folders.is_empty() {
            return;
        }
        self.agent_chat.mention_files_loading = true;
        let settings = self.settings.clone();
        let query = search::query::file_query(&folders, &json!({ "filePattern": "", "sortByScore": true }), &|folder, key| {
            settings.lock().unwrap().get_value(Some(key), &Overrides { resource: Some(folder), ..Overrides::default() }).unwrap_or(Value::Null)
        });
        let rg = search::ripgrep::rg_path(&self.app_root);
        let cancellation = Arc::new(Cancellation::default());
        let search_cancellation = cancellation.clone();
        cx.spawn_in(window, async move |workbench, cx| {
            let files = cx
                .background_spawn(async move {
                    let mut files = Vec::new();
                    if !query.folder_queries.is_empty() {
                        let _ = search::file_search::search(&query, &rg, &search_cancellation, &mut |_folder, relative_path| {
                            files.push(FileEntry {
                                relative_path: relative_path.replace('\\', "/"),
                                path: PathBuf::new(),
                            });
                        });
                    }
                    files
                })
                .await;
            let _ = workbench.update(cx, |workbench, cx| {
                let mut paths: Vec<String> = files.into_iter().map(|f| f.relative_path).collect();
                // Keep editor-seeded paths first, then search results (deduped).
                let mut merged = std::mem::take(&mut workbench.agent_chat.mention_files);
                for path in paths.drain(..) {
                    if !merged.iter().any(|existing| existing == &path) {
                        merged.push(path);
                    }
                }
                workbench.agent_chat.mention_files = merged;
                workbench.agent_chat.mention_files_loading = false;
                // Re-filter if a token is still active.
                if workbench.agent_chat.mention.is_some() {
                    let value = workbench.agent_chat.input.value.clone();
                    let caret = workbench.agent_chat.input.selection.1.min(value.chars().count());
                    if let Some((token_start, query, token_end)) = active_at_token(&value, caret) {
                        let items = filter_mention_files(&workbench.agent_chat.mention_files, &query, MENTION_SUGGEST_LIMIT);
                        workbench.agent_chat.mention = Some(MentionSuggest {
                            query,
                            token_start,
                            token_end,
                            items,
                            selected: 0,
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn seed_mention_files_from_editors(&mut self) {
        let mut seeded = Vec::new();
        if let Some(workspace) = self.workspace() {
            let roots: Vec<_> = workspace.folders.iter().map(|f| f.path.as_path()).collect();
            for editor in &self.editors.editors {
                if editor.document().scheme != "file" {
                    continue;
                }
                let path = &editor.document().path;
                let relative = roots
                    .iter()
                    .find_map(|root| path.strip_prefix(root).ok())
                    .map(|p| p.display().to_string().replace('\\', "/"))
                    .unwrap_or_else(|| path.display().to_string().replace('\\', "/"));
                if !seeded.iter().any(|existing| existing == &relative) {
                    seeded.push(relative);
                }
            }
        }
        for path in seeded.into_iter().rev() {
            self.agent_chat.mention_files.retain(|existing| existing != &path);
            self.agent_chat.mention_files.insert(0, path);
        }
    }

    pub(super) fn start_agent_run(&mut self, prompt: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a folder before asking the agent.");
            return;
        };
        let user_home = self.agent_user_home(cx);
        if let Err(message) = agent_settings::resolve_agent_runtime(&user_home) {
            self.notify_error(&message);
            self.open_agent_settings(window, cx);
            return;
        }
        if AGENT_RUNNING.swap(true, Ordering::SeqCst) {
            self.notify(Notification::new(Severity::Info, "An agent run is already in progress."));
            return;
        }

        // Display the typed prompt only; Claude-style context (rules, git, open files, selection) goes in system/hints.
        let display = prompt.clone();
        let mut send_prompt = prompt;
        let mut hints = TurnHints::default();
        let roots: Vec<_> = self
            .workspace()
            .map(|workspace| workspace.folders.iter().map(|folder| folder.path.as_path()).collect())
            .unwrap_or_default();
        for editor in &self.editors.editors {
            if editor.document().scheme != "file" {
                continue;
            }
            let path = &editor.document().path;
            let relative = roots
                .iter()
                .find_map(|root| path.strip_prefix(root).ok())
                .map(|p| p.display().to_string().replace('\\', "/"))
                .unwrap_or_else(|| path.display().to_string().replace('\\', "/"));
            if !hints.open_files.iter().any(|existing| existing == &relative) {
                hints.open_files.push(relative);
            }
        }
        if let Some(editor_ctx) = self.agent_editor_context() {
            hints.active_file = Some(editor_ctx.relative.clone());
            if !send_prompt.contains(&format!("@{}", editor_ctx.relative)) {
                send_prompt = format!("@{} {send_prompt}", editor_ctx.relative);
            }
            if !editor_ctx.selected_text.is_empty() {
                hints.selection_path = Some(editor_ctx.relative.clone());
                hints.selection_text = Some(editor_ctx.selected_text.clone());
            }
        }

        self.agent_chat.lines.push(ChatLine { role: "you".into(), text: display.into(), ..Default::default() });
        self.agent_chat.streaming.clear();
        self.agent_chat.status = "Thinking…".into();
        self.agent_chat.stick_to_bottom = true;
        self.scroll_agent_chat_to_bottom();
        cx.notify();

        let mode = self.agent_chat.mode.to_core();
        hints.mode = Some(mode);
        let root = root.to_path_buf();
        let (ui_tx, ui_rx) = futures::channel::mpsc::unbounded::<UiUpdate>();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.agent_chat.cancel = Some(cancel_tx);
        let changes = self.agent_chat.changes.clone();

        thread::Builder::new()
            .name("orca-agent-loop".into())
            .spawn(move || run_agent_thread(root, user_home, mode, send_prompt, hints, changes, cancel_rx, ui_tx))
            .expect("spawn agent thread");

        cx.spawn_in(window, async move |workbench, cx| {
            let mut ui_rx = ui_rx;
            while let Some(update) = ui_rx.next().await {
                let _ = workbench.update(cx, |workbench, cx| {
                    match update {
                        UiUpdate::Token(text) => {
                            workbench.agent_chat.streaming.push_str(&text);
                            workbench.agent_chat.status = "Streaming…".into();
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::ToolStarted(name) => {
                            workbench.flush_streaming_assistant();
                            workbench.agent_chat.status = format!("Running {name}…").into();
                        }
                        UiUpdate::ToolFinished { name, content, is_error } => {
                            // A successful write is already an edit card; everything else gets one quiet line.
                            let quiet = is_edit_tool(&name) && !is_error && !content.contains("no net change");
                            if !quiet {
                                let first_line = content.lines().next().unwrap_or("");
                                let preview: String = first_line.chars().take(120).collect();
                                let role = if is_error { "tool_error" } else { "tool" };
                                workbench.agent_chat.lines.push(ChatLine { role: role.into(), text: format!("{name} · {preview}").into(), ..Default::default() });
                            }
                            workbench.agent_chat.status = "Thinking…".into();
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::FileChanged { path, kind, added, removed, diff } => {
                            workbench.flush_streaming_assistant();
                            let card = EditCard { path: path.clone().into(), kind, added, removed, diff: diff.into() };
                            workbench.agent_chat.lines.push(ChatLine { role: "edit".into(), text: path.into(), edit: Some(card) });
                            workbench.agent_refresh_changes();
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::Notice(text) => {
                            workbench.agent_chat.lines.push(ChatLine { role: "system".into(), text: text.into(), ..Default::default() });
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::Approval(pending) => {
                            workbench.flush_streaming_assistant();
                            workbench.agent_chat.status = "Waiting for your approval…".into();
                            workbench.agent_chat.pending_approval = Some(pending);
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::Done => {
                            workbench.flush_streaming_assistant();
                            workbench.agent_chat.status = "Done".into();
                            workbench.finish_agent_turn();
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::Error(message) => {
                            workbench.flush_streaming_assistant();
                            workbench.agent_chat.lines.push(ChatLine { role: "error".into(), text: message.into(), ..Default::default() });
                            workbench.agent_chat.status = "Failed".into();
                            workbench.finish_agent_turn();
                            workbench.scroll_agent_chat_to_bottom();
                        }
                    }
                    cx.notify();
                });
            }
            let _ = workbench.update(cx, |workbench, cx| {
                if AGENT_RUNNING.swap(false, Ordering::SeqCst) {
                    workbench.agent_chat.cancel = None;
                    workbench.flush_streaming_assistant();
                    if workbench.agent_chat.status.as_ref() == "Thinking…" || workbench.agent_chat.status.as_ref() == "Streaming…" {
                        workbench.agent_chat.status = "Done".into();
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// A turn ended (done, failed or stopped): nothing is running or waiting any more.
    fn finish_agent_turn(&mut self) {
        AGENT_RUNNING.store(false, Ordering::SeqCst);
        self.agent_chat.cancel = None;
        // A question still open when the turn ends is a denial.
        if let Some(pending) = self.agent_chat.pending_approval.take() {
            pending.resolve(agent_core::Decision::Deny);
        }
        self.agent_refresh_changes();
    }

    fn flush_streaming_assistant(&mut self) {
        if !self.agent_chat.streaming.is_empty() {
            let text = std::mem::take(&mut self.agent_chat.streaming);
            self.agent_chat.lines.push(ChatLine { role: "agent".into(), text: text.into(), ..Default::default() });
        }
    }

    /// Keep the transcript pinned to the latest message (standard chat sticky-bottom).
    fn scroll_agent_chat_to_bottom(&mut self) {
        if !self.agent_chat.stick_to_bottom {
            return;
        }
        let max_y = self.agent_chat.scroll.max_offset().y;
        self.agent_chat.scroll.set_offset(point(px(0.), -max_y));
    }

    fn render_agent_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.agent_chat.settings.open {
            return self.render_agent_settings_panel(window, cx);
        }

        let muted = self.color("descriptionForeground");
        let fg = self.color("foreground");
        let side = self.color("sideBar.background");
        let bubble = self.color("input.background");
        let code_bg = self.theme.color("textCodeBlock.background").map(Into::into).unwrap_or(bubble);
        let error_fg = self.color("errorForeground");
        let provider_label = self.agent_chat.settings.provider.label();
        let border = self.theme.color("panel.border").map(Into::into).unwrap_or_else(|| self.color("input.border"));
        let status = if self.agent_chat.status.is_empty() {
            None
        } else {
            Some(self.agent_chat.status.clone())
        };

        let mut transcript = Vec::new();
        if self.agent_chat.lines.is_empty() && self.agent_chat.streaming.is_empty() {
            transcript.push(
                div()
                    .px(px(16.))
                    .py(px(24.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(div().text_size(px(14.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(fg).child("Orca Agent"))
                    .child(div().text_size(px(12.)).text_color(muted).child("Ask about this workspace. Use @file for context. In Agent mode Orca edits files, and every change shows as a diff you can keep or undo. Gear opens provider settings."))
                    .into_any_element(),
            );
        } else {
            for line in &self.agent_chat.lines {
                transcript.push(self.render_chat_line(line, muted, fg, bubble, code_bg, error_fg, cx));
            }
            if !self.agent_chat.streaming.is_empty() {
                let streaming = ChatLine {
                    role: "agent".into(),
                    text: self.agent_chat.streaming.clone().into(),
                    ..Default::default()
                };
                transcript.push(self.render_chat_line(&streaming, muted, fg, bubble, code_bg, error_fg, cx));
            }
        }

        let focused = self.agent_chat.input_focus.is_focused(window);
        let look = InputLook {
            password: false,
            placeholder: Some("Message Orca… (@file)".into()),
            focused,
        };
        let composer = div()
            .id("orca-agent-composer")
            .flex_none()
            .mx(px(10.))
            .mb(px(10.))
            .mt(px(6.))
            .h(px(40.))
            .px(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(self.color(if focused { "focusBorder" } else { "input.border" }))
            .bg(self.color("input.background"))
            .flex()
            .items_center()
            .cursor_text()
            .child(div().flex_1().min_w_0().h_full().flex().child(self.input_text(InputId::AgentChat, look, cx)));

        let mention_popup = self.render_mention_suggest(muted, fg, cx);
        let approval = self.render_agent_approval(fg, muted, code_bg, cx);
        let changes_bar = self.render_agent_changes(fg, muted, cx);
        let stop_button = self.agent_chat.cancel.is_some().then(|| self.render_agent_stop(cx));
        let scroll = self.agent_chat.scroll.clone();
        let transcript_body = div()
            .id("orca-agent-transcript")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .px(px(12.))
            .py(px(12.))
            .children(transcript);
        let transcript_scroll = self
            .scrollable("orca-agent-transcript-scroll", Some(&scroll), transcript_body, cx)
            .flex_1()
            .min_h_0()
            .w_full();

        div()
            .id("orca-agent-chat")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .bg(side)
            .child(
                div()
                    .flex_none()
                    .px(px(12.))
                    .py(px(8.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().text_size(px(12.)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(self.agent_chat.mode.label()))
                            .child(div().text_size(px(11.)).text_color(muted).child(if self.agent_chat.use_mock {
                                "mock".to_owned()
                            } else {
                                provider_label.to_owned()
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .children(status.map(|status| div().text_size(px(11.)).text_color(muted).child(status)))
                            .children(stop_button),
                    ),
            )
            .child(transcript_scroll)
            .children(mention_popup)
            .children(approval)
            .children(changes_bar)
            .child(composer)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_chat_line(
        &self,
        line: &ChatLine,
        muted: gpui::Rgba,
        fg: gpui::Rgba,
        bubble: gpui::Rgba,
        code_bg: gpui::Rgba,
        error_fg: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let role = line.role.as_ref();
        match role {
            "you" => div()
                .w_full()
                .flex()
                .justify_end()
                .child(
                    div()
                        .max_w(relative(0.92))
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(bubble)
                        .child(agent_chat_md::render_chat_markdown(line.text.as_ref(), fg, muted, code_bg)),
                )
                .into_any_element(),
            "agent" => div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_size(px(11.)).font_weight(gpui::FontWeight::MEDIUM).text_color(muted).child("Orca"))
                .child(agent_chat_md::render_chat_markdown(line.text.as_ref(), fg, muted, code_bg))
                .into_any_element(),
            "edit" => match &line.edit {
                Some(card) => self.render_edit_card(card, fg, muted, code_bg, cx),
                None => div().w_full().text_size(px(11.)).text_color(muted).child(line.text.clone()).into_any_element(),
            },
            "tool" => div().w_full().px(px(2.)).text_size(px(11.)).text_color(muted).child(format!("› {}", line.text)).into_any_element(),
            "tool_error" => div().w_full().px(px(2.)).text_size(px(11.)).text_color(error_fg).child(format!("› {}", line.text)).into_any_element(),
            "error" => div()
                .w_full()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(8.))
                .border_1()
                .border_color(error_fg)
                .child(div().text_size(px(12.)).text_color(error_fg).child(line.text.clone()))
                .into_any_element(),
            _ => div()
                .w_full()
                .text_size(px(11.))
                .text_color(muted)
                .child(line.text.clone())
                .into_any_element(),
        }
    }

    fn render_mention_suggest(&self, muted: gpui::Rgba, fg: gpui::Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let mention = self.agent_chat.mention.as_ref()?;
        if mention.items.is_empty() {
            let hint = if self.agent_chat.mention_files_loading {
                "Searching files…"
            } else if self.agent_chat.mention_files.is_empty() {
                "Open a folder to @-mention files"
            } else {
                "No matching files"
            };
            return Some(
                div()
                    .id("orca-agent-mentions")
                    .mx(px(8.))
                    .mb(px(4.))
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(self.color("input.border"))
                    .bg(self.color("menu.background"))
                    .text_size(px(12.))
                    .text_color(muted)
                    .child(hint)
                    .into_any_element(),
            );
        }
        let selected = mention.selected;
        let rows: Vec<_> = mention
            .items
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let path_for_click = path.clone();
                let active = index == selected;
                div()
                    .id(("orca-agent-mention", index))
                    .w_full()
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(2.))
                    .cursor_pointer()
                    .when(active, |row| row.bg(self.color("list.activeSelectionBackground")).text_color(self.foreground_or("list.activeSelectionForeground")))
                    .when(!active, |row| row.text_color(fg).hover(|style| style.bg(self.color("list.hoverBackground"))))
                    .child(format!("@{path}"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            if let Some(mention) = workbench.agent_chat.mention.as_mut() {
                                if let Some(pos) = mention.items.iter().position(|item| item == &path_for_click) {
                                    mention.selected = pos;
                                }
                            }
                            workbench.accept_mention_suggest(window, cx);
                        }),
                    )
                    .into_any_element()
            })
            .collect();
        Some(
            div()
                .id("orca-agent-mentions")
                .mx(px(8.))
                .mb(px(4.))
                .py(px(4.))
                .rounded(px(4.))
                .border_1()
                .border_color(self.color("input.border"))
                .bg(self.color("menu.background"))
                .text_size(px(12.))
                .max_h(px(180.))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(div().px(px(8.)).pb(px(2.)).text_size(px(11.)).text_color(muted).child(format!(
                    "Files matching @{} · ↑↓ Tab/Enter",
                    if mention.query.is_empty() { "…" } else { mention.query.as_str() }
                )))
                .children(rows)
                .into_any_element(),
        )
    }

    fn agent_chat_actions(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let _ = window;
        div()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(self.search_action("gear", OPEN_AGENT_SETTINGS_COMMAND, true, cx))
            .child(self.search_action("comment-discussion", ASK_AGENT_COMMAND, true, cx))
            .child(self.search_action("arrow-swap", "orr.workbench.action.cycleAgentMode", true, cx))
            .child(self.search_action("beaker", "orr.workbench.action.toggleAgentMock", true, cx))
            .child(self.search_action("clear-all", CLEAR_AGENT_COMMAND, true, cx))
            .into_any_element()
    }
}

/// `@token` under the caret: `(start_of_@, query_after_@, end_of_token)` in char offsets.
fn active_at_token(value: &str, caret: usize) -> Option<(usize, String, usize)> {
    let chars: Vec<char> = value.chars().collect();
    let caret = caret.min(chars.len());
    // Walk left from caret to find `@` that starts the active token.
    let mut at = None;
    for i in (0..caret).rev() {
        match chars[i] {
            '@' => {
                at = Some(i);
                break;
            }
            c if c.is_whitespace() => return None,
            c if !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\')) => return None,
            _ => {}
        }
    }
    let start = at?;
    // Token cannot be email-like if we're still typing the first segment without path chars —
    // still show suggestions (user is picking a file).
    let mut end = caret;
    while end < chars.len() {
        let c = chars[end];
        if !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\')) {
            break;
        }
        end += 1;
    }
    // Only active when the caret is inside the token (not after a completed mention + space).
    if caret < start || caret > end {
        return None;
    }
    let query: String = chars[start + 1..end].iter().collect();
    Some((start, query, end))
}

fn filter_mention_files(files: &[String], query: &str, limit: usize) -> Vec<String> {
    let q = query.to_ascii_lowercase();
    let q = q.replace('\\', "/");
    let mut scored: Vec<(i32, &String)> = files
        .iter()
        .filter_map(|path| {
            let lower = path.to_ascii_lowercase();
            let score = if q.is_empty() {
                1
            } else if lower == q {
                300
            } else if lower.starts_with(&q) {
                200
            } else if path
                .rsplit('/')
                .next()
                .is_some_and(|name| name.to_ascii_lowercase().starts_with(&q))
            {
                150
            } else if search::file_search::fuzzy_contains(path, &q) || lower.contains(&q) {
                100
            } else {
                return None;
            };
            Some((score, path))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.len().cmp(&b.1.len())).then_with(|| a.1.cmp(b.1)));
    let mut out = Vec::new();
    for (_, path) in scored {
        if out.iter().any(|existing| existing == path) {
            continue;
        }
        out.push(path.clone());
        if out.len() >= limit {
            break;
        }
    }
    out
}

fn open_agent_palette_item() -> PaletteItem {
    PaletteItem {
        id: OPEN_AGENT_COMMAND.into(),
        title: "Open Agent Chat".into(),
        category: Some("Orca".into()),
        description: Some("Show the built-in Orca Agent chat in the secondary side bar".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn ask_agent_palette_item() -> PaletteItem {
    PaletteItem {
        id: ASK_AGENT_COMMAND.into(),
        title: "Ask Agent".into(),
        category: Some("Orca".into()),
        description: Some("Focus the in-panel agent composer in the secondary side bar".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn agent_settings_palette_item() -> PaletteItem {
    PaletteItem {
        id: OPEN_AGENT_SETTINGS_COMMAND.into(),
        title: "Agent Settings".into(),
        category: Some("Orca".into()),
        description: Some("Configure provider, model, base URL, and API key for Orca Agent".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn run_agent_thread(
    root: PathBuf,
    user_home: PathBuf,
    mode: AgentMode,
    prompt: String,
    hints: TurnHints,
    changes: ChangeTracker,
    cancel_rx: watch::Receiver<bool>,
    ui_tx: futures::channel::mpsc::UnboundedSender<UiUpdate>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).thread_name("orca-agent-rt").build() {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ui_tx.unbounded_send(UiUpdate::Error(format!("tokio runtime: {error}")));
            return;
        }
    };

    runtime.block_on(async move {
        let (settings, provider) = match agent_settings::resolve_agent_runtime(&user_home) {
            Ok(runtime) => runtime,
            Err(message) => {
                let _ = ui_tx.unbounded_send(UiUpdate::Error(message));
                return;
            }
        };

        let mut config = LoopConfig::new(&root);
        config.mode = mode;
        config.model = settings.model.clone();
        config.max_steps = settings.max_steps;
        config.path_policy = settings.path_policy.clone();
        config.changes = changes;
        // Commands wait for the user: the chat panel shows the question and sends the answer back.
        let (approver, mut approvals) = approval_channel();
        config.approver = Some(Arc::new(approver));
        {
            let ui_tx = ui_tx.clone();
            tokio::spawn(async move {
                while let Some(pending) = approvals.next().await {
                    if ui_tx.unbounded_send(UiUpdate::Approval(pending)).is_err() {
                        break;
                    }
                }
            });
        }

        let (system, user_prompt) = match ContextAssembler::new(&root, settings.context_token_budget)
            .assemble_for_turn_with_hints(&prompt, &hints)
            .await
        {
            Ok((assembled, appendix)) => (assembled.system, format!("{prompt}{appendix}")),
            Err(_) => (String::new(), prompt),
        };

        let agent = AgentLoop::new(provider, ToolRegistry::mvp(), config);
        let (events_tx, mut events_rx) = broadcast::channel(256);

        let forward = {
            let ui_tx = ui_tx.clone();
            async move {
                while let Ok(event) = events_rx.recv().await {
                    let update = match event {
                        AgentEvent::Token { text } => UiUpdate::Token(text),
                        AgentEvent::ToolStarted { name, .. } => UiUpdate::ToolStarted(name),
                        AgentEvent::ToolFinished { name, content, is_error, .. } => UiUpdate::ToolFinished { name, content, is_error },
                        AgentEvent::FileChanged { path, kind, added, removed, diff } => UiUpdate::FileChanged { path, kind, added, removed, diff },
                        AgentEvent::Notice { text } => UiUpdate::Notice(text),
                        AgentEvent::ApprovalRequested { .. } => continue,
                        AgentEvent::Done { .. } => {
                            let _ = ui_tx.unbounded_send(UiUpdate::Done);
                            break;
                        }
                        AgentEvent::Error { message } => {
                            let _ = ui_tx.unbounded_send(UiUpdate::Error(message));
                            break;
                        }
                        AgentEvent::Assistant { .. } => continue,
                    };
                    if ui_tx.unbounded_send(update).is_err() {
                        break;
                    }
                }
            }
        };

        let mut messages = Vec::new();
        if !system.is_empty() {
            messages.push(Message::text(Role::System, system));
        }
        messages.push(Message::text(Role::User, user_prompt));

        let run = agent.run(messages, cancel_rx, events_tx);
        let (result, _) = tokio::join!(run, forward);
        match result {
            Ok(_) => {
                let _ = ui_tx.unbounded_send(UiUpdate::Done);
            }
            Err(error) => {
                let _ = ui_tx.unbounded_send(UiUpdate::Error(error.to_string()));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_items_use_orr_ids() {
        assert_eq!(open_agent_palette_item().id, OPEN_AGENT_COMMAND);
        assert_eq!(ask_agent_palette_item().id, ASK_AGENT_COMMAND);
        assert!(open_agent_palette_item().title.contains("Agent"));
    }

    #[test]
    fn writes_are_edit_cards_and_reads_are_tool_lines() {
        for name in ["edit_file", "write_file", "apply_patch", "delete_file"] {
            assert!(is_edit_tool(name), "{name}");
        }
        for name in ["read_file", "list_dir", "search", "run_terminal"] {
            assert!(!is_edit_tool(name), "{name}");
        }
    }

    #[test]
    fn mode_cycles() {
        assert_eq!(AgentChatMode::Ask.cycle(), AgentChatMode::Agent);
        assert_eq!(AgentChatMode::Agent.cycle(), AgentChatMode::Plan);
        assert_eq!(AgentChatMode::Plan.cycle(), AgentChatMode::Ask);
    }

    #[test]
    fn active_at_token_finds_query_under_caret() {
        assert_eq!(active_at_token("see @src/ap", 11), Some((4, "src/ap".into(), 11)));
        assert_eq!(active_at_token("@", 1), Some((0, String::new(), 1)));
        assert_eq!(active_at_token("hello ", 6), None);
        assert_eq!(active_at_token("@agent_chat.rs ", 15), None);
    }

    #[test]
    fn filter_mention_files_ranks_prefix_and_basename() {
        let files = vec![
            "native/crates/app/src/workbench/agent_chat.rs".into(),
            "agent/docs/FEATURES.md".into(),
            "native/target/debug/orca.exe".into(),
        ];
        let hits = filter_mention_files(&files, "agent_chat", 10);
        assert_eq!(hits[0], "native/crates/app/src/workbench/agent_chat.rs");
        let hits = filter_mention_files(&files, "FEATURES", 10);
        assert_eq!(hits[0], "agent/docs/FEATURES.md");
    }
}
