//! ORRRCSVS overlay: in-IDE Agent chat, multi-turn session runtime, slash commands,
//! multimodal attachments, expandable tool inspector, and background agent runner.
//! Runs `agent-core` in-process off the UI thread — no separate `orca-agent.exe`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use agent_core::{
    AgentEvent, AgentLoop, AgentMode, AgentPreset, AgentRunState, ChangeKind, ChangeSummary, ChangeTracker,
    ContextAssembler, DiagnosticSeverity, ExecutionId, HostDiagnostic, LoopConfig, Message, PauseController,
    PendingApproval, Role, Session, SessionId, SessionStatus, SessionSummary, SnapshotHostBridge, ThreadStore,
    TimelineEntry, TimelineKind, ToolRegistry, TurnHints, UsageMetrics, approval_channel, builtin_presets,
    load_presets, now_unix_ms,
};
use agent_orch::{AgentRole, SubTask};
use agent_runtime::{AgentOsConfig, AgentOsHost};
use base64::Engine;
use config::configuration::Overrides;
use futures::StreamExt;
use gpui::{
    App, AppContext, Context, FocusHandle, InteractiveElement, IntoElement, MouseButton, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Window, div, point, prelude::FluentBuilder, px, relative,
};
use search::ripgrep::Cancellation;
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use super::Workbench;
use super::agent_chat_changes::{EditCard, REVIEW_AGENT_DIFF_COMMAND};
use super::agent_chat_md;
use super::agent_chat_usage;
use super::agent_command_center::{
    AgentSidebarTab, CommandCenterFilter, OPEN_AGENT_HISTORY_COMMAND, OPEN_COMMAND_CENTER_COMMAND,
};
use super::agent_orca::{OrcaCharacterState, OrcaCharacterStateManager, OrcaSize, render_orca_activity_card, render_orca_character};
use super::agent_settings::{self, AgentSettingsForm, OPEN_AGENT_SETTINGS_COMMAND};
use super::input_box_view::{InputId, InputLook, InputView};
use super::layout::Part;
use super::panel::{NumberBadge, PanelView};
use super::view_locations::location_code;
use crate::anything_quick_access::FileEntry;
use crate::command_palette::MenuItem as PaletteItem;
use crate::commands::Outcome;
use crate::file_dialog::{FileDialog, show_open_dialog};
use crate::input_box::InputBox;
use crate::markers::{ERROR, INFO, ReadOptions as MarkerReadOptions, WARNING};
use crate::notifications::{Notification, Severity};

/// Max rows shown in the @-mention popup.
const MENTION_SUGGEST_LIMIT: usize = 12;

pub(crate) const AGENT_CONTAINER_ID: &str = "workbench.view.orcaAgent";
pub(crate) const AGENT_VIEW_ID: &str = "workbench.panel.orcaAgent.view";
pub(crate) const OPEN_AGENT_COMMAND: &str = "orr.workbench.action.openAgentChat";
pub(crate) const TOGGLE_AGENT_PANEL_COMMAND: &str = "orr.workbench.action.toggleAgentPanel";
pub(crate) const ASK_AGENT_COMMAND: &str = "orr.workbench.action.askAgent";
pub(crate) const CLEAR_AGENT_COMMAND: &str = "orr.workbench.action.clearAgentChat";
pub(crate) const NEW_AGENT_TASK_COMMAND: &str = "orr.workbench.action.newAgentTask";
pub(crate) const NEW_BACKGROUND_AGENT_COMMAND: &str = "orr.workbench.action.newBackgroundAgent";
pub(crate) const ATTACH_IMAGE_COMMAND: &str = "orr.workbench.action.attachImageToAgent";

static AGENT_RUNNING: AtomicBool = AtomicBool::new(false);

/// Clear the process-wide running latch (Stop must not wait for the worker to finish).
pub(super) fn force_agent_stopped(_workbench: &Workbench) {
    AGENT_RUNNING.store(false, Ordering::SeqCst);
}

#[derive(Clone, Debug)]
pub(crate) struct ToolTrace {
    pub id: SharedString,
    pub args_pretty: SharedString,
    pub output: SharedString,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ChatLine {
    pub role: SharedString,
    pub text: SharedString,
    /// Set on `edit` lines: the file write the line stands for.
    pub edit: Option<EditCard>,
    /// Set on `tool` / `tool_error` lines: expandable inspector payload.
    pub tool: Option<ToolTrace>,
    /// Attached image filenames shown on `you` bubbles.
    pub images: Vec<SharedString>,
    /// The parsed Markdown of `text`, made on first draw and shared by clones.
    pub md: Arc<OnceLock<Arc<Vec<agent_chat_md::Block>>>>,
}

impl ChatLine {
    fn blocks(&self) -> Arc<Vec<agent_chat_md::Block>> {
        self.md.get_or_init(|| Arc::new(agent_chat_md::parse(&self.text))).clone()
    }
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

#[derive(Clone, Copy, Debug)]
pub(crate) struct SlashCommandSpec {
    pub cmd: &'static str,
    pub description: &'static str,
}

const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec { cmd: "/agent", description: "Switch to autonomous Agent Mode (edits & commands)" },
    SlashCommandSpec { cmd: "/ask", description: "Switch to read-only Ask Mode" },
    SlashCommandSpec { cmd: "/plan", description: "Switch to structured Plan Mode" },
    SlashCommandSpec { cmd: "/debug", description: "Switch to root-cause Debug Mode" },
    SlashCommandSpec { cmd: "/new", description: "Start a fresh foreground Agent session" },
    SlashCommandSpec { cmd: "/bg", description: "Delegate prompt to an isolated Background Agent (/bg <task>)" },
    SlashCommandSpec { cmd: "/compact", description: "Summarize older turns to reclaim context window budget" },
    SlashCommandSpec { cmd: "/review", description: "Audit git diff & workspace changes in Ask Mode" },
    SlashCommandSpec { cmd: "/diff", description: "Open all pending agent edits in the native Multi-Diff Editor" },
    SlashCommandSpec { cmd: "/fix", description: "Inspect & fix active workspace diagnostics in Debug Mode" },
    SlashCommandSpec { cmd: "/center", description: "Open the full Agent Command Center tab" },
    SlashCommandSpec { cmd: "/history", description: "Open Agent History & Specialist Library in the left sidebar" },
    SlashCommandSpec { cmd: "/clear", description: "Clear the visible transcript" },
];

#[derive(Clone, Debug, Default)]
pub(crate) struct SlashSuggest {
    pub items: Vec<&'static SlashCommandSpec>,
    pub selected: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct ImageAttachment {
    pub name: String,
    pub data_url: String,
    pub size_kb: usize,
}

pub(crate) struct BackgroundTaskState {
    pub id: SessionId,
    pub execution_id: ExecutionId,
    pub title: SharedString,
    pub mode: AgentMode,
    pub model: SharedString,
    pub status: SessionStatus,
    pub run_state: AgentRunState,
    pub metrics: UsageMetrics,
    pub timeline: Vec<TimelineEntry>,
    pub changed_files: Vec<ChangeSummary>,
    pub total_tokens: usize,
    pub cancel: Option<watch::Sender<bool>>,
    pub pause: Option<PauseController>,
    pub pending_approval: Option<PendingApproval>,
}

pub(crate) struct AgentChat {
    pub session_id: SessionId,
    pub session_title: SharedString,
    pub sessions: Vec<SessionSummary>,
    pub presets: Vec<AgentPreset>,
    pub timeline: Vec<TimelineEntry>,
    pub expanded_tools: HashSet<String>,
    pub expanded_hunk_files: HashSet<String>,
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
    pub slash: Option<SlashSuggest>,
    pub attachments: Vec<ImageAttachment>,
    /// True after a Plan turn completes so the user can approve & run in 1 click.
    pub plan_ready: bool,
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
    /// Cooperative pause/resume controller for the active foreground turn.
    pub pause: Option<PauseController>,
    /// Current centralized runtime state of the foreground agent.
    pub run_state: AgentRunState,
    /// Current execution UUID for trace inspection.
    pub execution_id: Option<ExecutionId>,
    /// Cumulative token, latency, retry & cost telemetry for the foreground turn.
    pub metrics: UsageMetrics,
    /// Thread-safe snapshot bridge feeding live IDE diagnostics to `read_diagnostics` & Verification Gate.
    pub host_bridge: Arc<SnapshotHostBridge>,
    /// The code block whose Copy button was just pressed ("Copied" for a moment).
    pub copied: Option<SharedString>,
    /// The model can not call tools, so its actions are blocks in its reply; the cards show them, so the text hides them.
    pub text_mode: bool,
    /// What the last request filled of the context window (or an estimate before the first message).
    pub usage: Option<agent_core::ContextUsage>,
    /// The Context Usage popover is shown.
    pub usage_open: bool,
    /// Left sidebar container & Center Command Center state.
    pub sidebar_enabled: bool,
    pub sidebar_tab: AgentSidebarTab,
    pub sidebar_scroll: ScrollHandle,
    pub center_filter: CommandCenterFilter,
    pub selected_center_session: Option<SessionId>,
    pub selected_center_detail: Option<Session>,
    pub center_list_scroll: ScrollHandle,
    pub center_detail_scroll: ScrollHandle,
    pub background_tasks: Vec<BackgroundTaskState>,
    /// Foreground agent Orca character — driven by AgentLoop events only.
    pub orca: OrcaCharacterStateManager,
    /// Throttle transcript paints while tokens stream (avoids GIF/layout stutter).
    pub last_stream_paint: Instant,
    pub stream_paint_pending: bool,
}

impl AgentChat {
    pub fn new(cx: &mut App) -> Self {
        let mut orca = OrcaCharacterStateManager::new("foreground", "Orca Agent");
        orca.set_role("Assistant");
        orca.on_new_session();
        Self {
            session_id: SessionId::new(),
            session_title: "New Agent Task".into(),
            sessions: Vec::new(),
            presets: builtin_presets(),
            timeline: Vec::new(),
            expanded_tools: HashSet::new(),
            expanded_hunk_files: HashSet::new(),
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
            slash: None,
            attachments: Vec::new(),
            plan_ready: false,
            settings: AgentSettingsForm::new(cx),
            scroll: ScrollHandle::new(),
            stick_to_bottom: true,
            orca,
            changes: ChangeTracker::new(),
            change_list: Vec::new(),
            pending_approval: None,
            cancel: None,
            pause: None,
            run_state: AgentRunState::Idle,
            execution_id: None,
            metrics: UsageMetrics::default(),
            host_bridge: Arc::new(SnapshotHostBridge::new()),
            copied: None,
            text_mode: false,
            usage: None,
            usage_open: false,
            sidebar_enabled: false,
            sidebar_tab: AgentSidebarTab::History,
            sidebar_scroll: ScrollHandle::new(),
            center_filter: CommandCenterFilter::All,
            selected_center_session: None,
            selected_center_detail: None,
            center_list_scroll: ScrollHandle::new(),
            center_detail_scroll: ScrollHandle::new(),
            background_tasks: Vec::new(),
            last_stream_paint: Instant::now() - Duration::from_secs(1),
            stream_paint_pending: false,
        }
    }

    pub fn active_agent_count(&self) -> usize {
        let fg = usize::from(self.cancel.is_some());
        let bg = self.background_tasks.iter().filter(|t| t.status.is_active()).count();
        fg + bg
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AgentChatMode {
    Ask,
    #[default]
    Agent,
    Plan,
    Debug,
}

impl AgentChatMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Agent => "Agent",
            Self::Plan => "Plan",
            Self::Debug => "Debug",
        }
    }

    pub(crate) fn cycle(self) -> Self {
        match self {
            Self::Ask => Self::Agent,
            Self::Agent => Self::Plan,
            Self::Plan => Self::Debug,
            Self::Debug => Self::Ask,
        }
    }

    pub(crate) fn from_core(mode: AgentMode) -> Self {
        match mode {
            AgentMode::Ask => Self::Ask,
            AgentMode::Agent => Self::Agent,
            AgentMode::Plan => Self::Plan,
            AgentMode::Debug => Self::Debug,
        }
    }

    pub(super) fn to_core(self) -> AgentMode {
        match self {
            Self::Ask => AgentMode::Ask,
            Self::Agent => AgentMode::Agent,
            Self::Plan => AgentMode::Plan,
            Self::Debug => AgentMode::Debug,
        }
    }
}

/// Events from a background or foreground agent thread → UI.
pub(super) enum UiUpdate {
    Token(String),
    ToolStarted {
        name: String,
        arguments: Value,
    },
    ToolFinished {
        id: String,
        name: String,
        arguments: Value,
        content: String,
        is_error: bool,
        duration_ms: u64,
    },
    FileChanged {
        path: String,
        kind: ChangeKind,
        added: usize,
        removed: usize,
        diff: String,
    },
    Notice(String),
    Todos(Vec<agent_core::TodoItem>),
    Usage(agent_core::ContextUsage),
    StateChanged {
        execution_id: ExecutionId,
        state: AgentRunState,
        detail: Option<String>,
    },
    Metrics(UsageMetrics),
    Approval(PendingApproval),
    Timeline(Vec<TimelineEntry>),
    Done {
        summaries: Vec<SessionSummary>,
        session: Option<Session>,
    },
    Error {
        message: String,
        summaries: Vec<SessionSummary>,
        session: Option<Session>,
    },
}

/// Tools whose success is shown as an edit card instead of a tool line.
fn is_edit_tool(name: &str) -> bool {
    matches!(
        name,
        "edit_file" | "search_replace" | "reapply" | "write_file" | "apply_patch" | "move_file" | "delete_file"
    )
}

pub(super) fn summarize_tool_args(name: &str, args: &Value) -> String {
    let pick = match name {
        "read_file" | "edit_file" | "search_replace" | "reapply" | "write_file" | "delete_file" | "read_diagnostics" | "analyze_imports" => {
            args.get("target_file").or_else(|| args.get("path")).or_else(|| args.get("file")).and_then(Value::as_str)
        }
        "find_symbol" | "find_references" => args.get("symbol").and_then(Value::as_str),
        "list_dir" => args.get("relative_workspace_path").or_else(|| args.get("path")).and_then(Value::as_str),
        "grep_search" | "codebase_search" | "file_search" | "search" | "find_files" | "graphify_query" => {
            args.get("query").or_else(|| args.get("pattern")).and_then(Value::as_str)
        }
        "run_terminal_cmd" | "run_terminal" | "git" | "git_write" => args.get("command").or_else(|| args.get("args")).and_then(Value::as_str),
        "web_search" => args.get("search_term").or_else(|| args.get("query")).and_then(Value::as_str),
        "web_fetch" => args.get("url").and_then(Value::as_str),
        _ => None,
    };
    if let Some(s) = pick {
        let one_line = s.lines().next().unwrap_or("").trim();
        let clipped: String = one_line.chars().take(72).collect();
        return if one_line.chars().count() > 72 { format!("{clipped}…") } else { clipped };
    }
    if args.is_null() || args == &json!({}) {
        String::new()
    } else {
        let raw = serde_json::to_string(args).unwrap_or_default();
        let clipped: String = raw.chars().take(64).collect();
        if raw.chars().count() > 64 { format!("{clipped}…") } else { clipped }
    }
}

/// A reply as the chat shows it: the actions it holds appear as cards and tool lines of their own, so they are left out here.
fn reply_for_display(text: &str, text_mode: bool) -> String {
    static TOOLS: std::sync::OnceLock<ToolRegistry> = std::sync::OnceLock::new();
    let text = if text_mode { agent_core::strip_actions(text) } else { text.to_owned() };
    if !text.contains("\"name\"") {
        return text;
    }
    let tools = TOOLS.get_or_init(ToolRegistry::mvp);
    match agent_core::recover_tool_calls(&text, |name| tools.get(name).is_some()) {
        Some((_, rest)) => rest,
        None => text,
    }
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
            visible: |workbench| workbench.agent_chat.sidebar_enabled,
            badge: |workbench| {
                let active = workbench.agent_chat.active_agent_count();
                (active > 0).then(|| NumberBadge {
                    number: active,
                    description: format!("{active} active agent(s)"),
                })
            },
        });

        self.register_agent_command_center();

        self.commands.register(OPEN_AGENT_COMMAND, |workbench, _, window, cx| {
            workbench.open_agent_panel(window, cx);
            Outcome::done()
        });
        self.commands.register(TOGGLE_AGENT_PANEL_COMMAND, |workbench, _, window, cx| {
            if workbench.is_part_visible(Part::AuxiliaryBar) && workbench.active_container_in(Part::AuxiliaryBar) == Some(AGENT_CONTAINER_ID) {
                workbench.set_part_hidden(Part::AuxiliaryBar, true, cx);
            } else {
                workbench.focus_agent_chat_input(window, cx);
            }
            Outcome::done()
        });
        self.commands.register(ASK_AGENT_COMMAND, |workbench, _, window, cx| {
            workbench.focus_agent_chat_input(window, cx);
            Outcome::done()
        });
        self.commands.register(NEW_AGENT_TASK_COMMAND, |workbench, _, window, cx| {
            workbench.start_new_agent_session(window, cx);
            Outcome::done()
        });
        self.commands.register(NEW_BACKGROUND_AGENT_COMMAND, |workbench, _, window, cx| {
            workbench.prompt_new_background_agent(window, cx);
            Outcome::done()
        });
        self.commands.register(ATTACH_IMAGE_COMMAND, |workbench, _, window, cx| {
            workbench.prompt_attach_image_to_agent(window, cx);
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
            workbench.agent_chat.usage = None;
            workbench.agent_chat.usage_open = false;
            workbench.agent_chat.plan_ready = false;
            cx.notify();
            Outcome::done()
        });
        self.commands.register(agent_chat_usage::SHOW_CONTEXT_USAGE_COMMAND, |workbench, _, window, cx| {
            workbench.open_agent_panel(window, cx);
            workbench.toggle_agent_context_usage(window, cx);
            Outcome::done()
        });
        self.commands.register(REVIEW_AGENT_DIFF_COMMAND, |workbench, _, window, cx| {
            workbench.agent_open_multi_diff(window, cx);
            Outcome::done()
        });
        self.commands.register("orr.workbench.action.stopAgent", |workbench, _, _, cx| {
            workbench.agent_stop(cx);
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

        for item in [
            open_agent_palette_item(),
            toggle_agent_panel_palette_item(),
            ask_agent_palette_item(),
            new_agent_task_palette_item(),
            new_background_agent_palette_item(),
            attach_image_palette_item(),
            review_multi_diff_palette_item(),
            cycle_mode_palette_item(),
            agent_settings_palette_item(),
            context_usage_palette_item(),
        ] {
            if !self.quick_access.menu.iter().any(|existing| existing.id == item.id) {
                self.quick_access.menu.push(item);
            }
        }
    }

    /// Called after `restore_profile_state` + `restore_workspace_state` in `main.rs` so the Left Activity Bar
    /// Agents container, Right Auxiliary Bar Orca Agent container, persisted sessions, and presets initialize cleanly.
    pub(crate) fn init_orca_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_chat.sidebar_enabled = true;
        self.place_agent_in_auxiliary_bar();
        self.workspace_storage.lock().unwrap().set("workbench.auxiliarybar.activepanelid", AGENT_CONTAINER_ID.to_string());
        self.place_agent_sidebar_in_activity_bar();
        self.refresh_agent_sessions_and_presets(window, cx);
    }

    pub(super) fn refresh_agent_sessions_and_presets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.workspace().and_then(|w| w.folders.first().map(|f| f.path.clone()));
        cx.spawn_in(window, async move |workbench, cx| {
            let (summaries, presets) = cx
                .background_spawn(async move {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok();
                    let Some(rt) = rt else {
                        return (Vec::new(), builtin_presets());
                    };
                    rt.block_on(async move {
                        let presets = load_presets(root.as_deref()).await;
                        let summaries = match root {
                            Some(ref r) => ThreadStore::in_workspace(r).list_summaries().await.unwrap_or_default(),
                            None => Vec::new(),
                        };
                        (summaries, presets)
                    })
                })
                .await;
            let _ = workbench.update(cx, |workbench, cx| {
                workbench.agent_chat.summaries_loaded(summaries);
                workbench.agent_chat.presets = presets;
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn start_new_agent_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_chat.cancel.is_some() {
            self.agent_stop(cx);
        }
        self.agent_chat.session_id = SessionId::new();
        self.agent_chat.session_title = "New Agent Task".into();
        self.agent_chat.timeline.clear();
        self.agent_chat.expanded_tools.clear();
        self.agent_chat.lines.clear();
        self.agent_chat.streaming.clear();
        self.agent_chat.status = SharedString::default();
        self.agent_chat.attachments.clear();
        self.agent_chat.plan_ready = false;
        self.agent_chat.usage = None;
        self.agent_chat.usage_open = false;
        self.agent_chat.stick_to_bottom = true;
        self.agent_chat.scroll.set_offset(point(px(0.), px(0.)));
        self.agent_chat.run_state = AgentRunState::Idle;
        self.agent_chat.orca.on_new_session();
        let orca_gen = self.agent_chat.orca.generation();
        self.schedule_orca_settle(orca_gen, std::time::Duration::from_millis(3200), cx);
        self.focus_agent_chat_input(window, cx);
    }

    pub(super) fn load_agent_session(&mut self, id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|w| w.folders.first().map(|f| f.path.clone())) else {
            return;
        };
        if self.agent_chat.cancel.is_some() {
            self.notify(Notification::new(Severity::Info, "Stop the active foreground turn before switching sessions."));
            return;
        }
        cx.spawn_in(window, async move |workbench, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
                    rt.block_on(async move { ThreadStore::in_workspace(root).get(&id).await })
                })
                .await;
            let Some(session) = loaded else { return };
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                workbench.agent_chat.session_id = session.id;
                workbench.agent_chat.session_title = session.display_title().into();
                workbench.agent_chat.mode = AgentChatMode::from_core(session.mode);
                workbench.agent_chat.timeline = session.timeline.clone();
                workbench.agent_chat.expanded_tools.clear();
                workbench.agent_chat.lines = reconstruct_lines_from_session(&session);
                workbench.agent_chat.streaming.clear();
                workbench.agent_chat.plan_ready = session.mode == AgentMode::Plan && session.status == SessionStatus::Completed;
                workbench.agent_chat.status = session.status.label().into();
                workbench.agent_chat.stick_to_bottom = true;
                workbench.open_agent_panel(window, cx);
                workbench.scroll_agent_chat_to_bottom();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn prompt_attach_image_to_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = show_open_dialog(
            FileDialog {
                title: Some("Attach Image to Orca Agent".into()),
                files: true,
                multiple: true,
                filters: vec![("Images".into(), vec!["png".into(), "jpg".into(), "jpeg".into(), "webp".into(), "gif".into()])],
                ..Default::default()
            },
            cx,
        );
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(paths) = rx.await else { return };
            if paths.is_empty() {
                return;
            }
            let encoded = cx
                .background_spawn(async move {
                    let mut out = Vec::new();
                    for path in paths {
                        let Ok(bytes) = std::fs::read(&path) else { continue };
                        if bytes.len() > 10 * 1024 * 1024 {
                            continue;
                        }
                        let mime = match path.extension().and_then(|e| e.to_str()).unwrap_or("png").to_ascii_lowercase().as_str() {
                            "jpg" | "jpeg" => "image/jpeg",
                            "webp" => "image/webp",
                            "gif" => "image/gif",
                            _ => "image/png",
                        };
                        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("image.png").to_owned();
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        out.push(ImageAttachment {
                            name,
                            data_url: format!("data:{mime};base64,{b64}"),
                            size_kb: (bytes.len() / 1024).max(1),
                        });
                    }
                    out
                })
                .await;
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                workbench.agent_chat.attachments.extend(encoded);
                workbench.focus_agent_chat_input(window, cx);
            });
        })
        .detach();
    }

    pub(super) fn open_agent_panel(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.agent_chat.sidebar_enabled = true;
        self.place_agent_in_auxiliary_bar();
        self.workspace_storage.lock().unwrap().set("workbench.auxiliarybar.activepanelid", AGENT_CONTAINER_ID.to_string());
        self.set_part_hidden(Part::AuxiliaryBar, false, cx);
        self.show_view_container(AGENT_CONTAINER_ID, cx);
        cx.notify();
    }

    pub(super) fn place_agent_in_auxiliary_bar(&mut self) {
        let mut customizations = self.view_customizations();
        let locations = customizations["viewContainerLocations"].as_object_mut().expect("normalized");
        if locations.get(AGENT_CONTAINER_ID).and_then(|value| value.as_u64()) != Some(location_code(Part::AuxiliaryBar)) {
            locations.insert(AGENT_CONTAINER_ID.to_owned(), json!(location_code(Part::AuxiliaryBar)));
            self.save_view_customizations(&customizations);
        }
    }

    pub(super) fn agent_status_item(&self, foreground: gpui::Rgba, cx: &mut Context<Self>) -> gpui::AnyElement {
        let active = self.agent_chat.active_agent_count();
        let label: SharedString = if active > 0 {
            format!("Orca · Running ({active})").into()
        } else if self.agent_chat.use_mock {
            "Orca Agent (mock)".into()
        } else {
            "Orca Agent".into()
        };
        div()
            .id("status.orcaAgent")
            .h_full()
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .text_color(foreground)
            .hover(|style| style.bg(self.color("statusBarItem.hoverBackground")))
            .child(self.icon(if active > 0 { "pulse" } else { "hubot" }, 14., 12., foreground))
            .child(label)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if active > 1 {
                        workbench.open_agent_command_center(window, cx);
                    } else {
                        workbench.focus_agent_chat_input(window, cx);
                    }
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
        self.refresh_slash_suggest();
        self.refresh_mention_suggest(window, cx);
        cx.notify();
    }

    /// Submit the in-panel composer (Enter). Never uses QuickInput.
    /// When a `/` slash popup or `@`-mention popup is open, Enter accepts the highlighted suggestion first.
    pub(super) fn accept_agent_chat_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_chat.slash.as_ref().is_some_and(|s| !s.items.is_empty()) {
            let exact = self.agent_chat.input.value.trim();
            // If the input already has arguments after `/bg `, run it directly instead of re-inserting `/bg `.
            if !exact.starts_with("/bg ") {
                let is_complete_cmd = SLASH_COMMANDS.iter().any(|spec| spec.cmd == exact);
                if !is_complete_cmd {
                    self.accept_slash_suggest(window, cx);
                    return;
                }
            }
        }
        if self.agent_chat.mention.as_ref().is_some_and(|m| !m.items.is_empty()) {
            self.accept_mention_suggest(window, cx);
            return;
        }
        let prompt = self.agent_chat.input.value.trim().to_owned();
        if prompt.is_empty() && self.agent_chat.attachments.is_empty() {
            return;
        }
        if self.try_handle_slash_command(&prompt, window, cx) {
            return;
        }
        if self.agent_chat.cancel.is_some() {
            return;
        }
        self.agent_chat.input.set_value(String::new());
        self.agent_chat.mention = None;
        self.agent_chat.slash = None;
        cx.notify();
        let final_prompt = if prompt.is_empty() { "Inspect the attached image(s).".to_owned() } else { prompt };
        self.start_agent_run(final_prompt, window, cx);
    }

    fn try_handle_slash_command(&mut self, raw: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !raw.starts_with('/') {
            return false;
        }
        let (cmd, rest) = match raw.split_once(char::is_whitespace) {
            Some((c, r)) => (c, r.trim()),
            None => (raw, ""),
        };
        match cmd {
            "/agent" => {
                self.agent_chat.mode = AgentChatMode::Agent;
                self.agent_chat.input.set_value(rest.to_owned());
                self.agent_chat.slash = None;
                cx.notify();
                if !rest.is_empty() && self.agent_chat.cancel.is_none() {
                    self.agent_chat.input.set_value(String::new());
                    self.start_agent_run(rest.to_owned(), window, cx);
                }
                true
            }
            "/ask" => {
                self.agent_chat.mode = AgentChatMode::Ask;
                self.agent_chat.input.set_value(rest.to_owned());
                self.agent_chat.slash = None;
                cx.notify();
                if !rest.is_empty() && self.agent_chat.cancel.is_none() {
                    self.agent_chat.input.set_value(String::new());
                    self.start_agent_run(rest.to_owned(), window, cx);
                }
                true
            }
            "/plan" => {
                self.agent_chat.mode = AgentChatMode::Plan;
                self.agent_chat.input.set_value(rest.to_owned());
                self.agent_chat.slash = None;
                cx.notify();
                if !rest.is_empty() && self.agent_chat.cancel.is_none() {
                    self.agent_chat.input.set_value(String::new());
                    self.start_agent_run(rest.to_owned(), window, cx);
                }
                true
            }
            "/debug" => {
                self.agent_chat.mode = AgentChatMode::Debug;
                self.agent_chat.input.set_value(rest.to_owned());
                self.agent_chat.slash = None;
                cx.notify();
                if !rest.is_empty() && self.agent_chat.cancel.is_none() {
                    self.agent_chat.input.set_value(String::new());
                    self.start_agent_run(rest.to_owned(), window, cx);
                }
                true
            }
            "/new" => {
                self.agent_chat.input.set_value(String::new());
                self.agent_chat.slash = None;
                self.start_new_agent_session(window, cx);
                if !rest.is_empty() {
                    self.start_agent_run(rest.to_owned(), window, cx);
                }
                true
            }
            "/bg" => {
                self.agent_chat.input.set_value(String::new());
                self.agent_chat.slash = None;
                cx.notify();
                if rest.is_empty() {
                    self.prompt_new_background_agent(window, cx);
                } else {
                    self.start_background_agent_run(rest.to_owned(), AgentMode::Agent, window, cx);
                }
                true
            }
            "/compact" => {
                self.agent_chat.input.set_value(String::new());
                self.agent_chat.slash = None;
                self.compact_active_session(window, cx);
                true
            }
            "/review" => {
                self.agent_chat.input.set_value(String::new());
                self.agent_chat.slash = None;
                self.execute_command(super::agent_command_center::REVIEW_CHANGES_COMMAND, Vec::new(), window, cx);
                true
            }
            "/diff" => {
                self.agent_chat.input.set_value(String::new());
                self.agent_chat.slash = None;
                self.agent_open_multi_diff(window, cx);
                true
            }
            "/fix" => {
                self.agent_chat.input.set_value(String::new());
                self.agent_chat.slash = None;
                self.execute_command(super::agent_command_center::FIX_DIAGNOSTICS_COMMAND, Vec::new(), window, cx);
                true
            }
            "/center" => {
                self.agent_chat.input.set_value(String::new());
                self.agent_chat.slash = None;
                self.open_agent_command_center(window, cx);
                true
            }
            "/history" => {
                self.agent_chat.input.set_value(String::new());
                self.agent_chat.slash = None;
                self.open_agent_sidebar(AgentSidebarTab::History, window, cx);
                true
            }
            "/clear" => {
                self.agent_chat.slash = None;
                self.execute_command(CLEAR_AGENT_COMMAND, Vec::new(), window, cx);
                true
            }
            _ => false,
        }
    }

    fn compact_active_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|w| w.folders.first().map(|f| f.path.clone())) else {
            self.notify_error("Open a workspace folder first.");
            return;
        };
        let id = self.agent_chat.session_id;
        cx.spawn_in(window, async move |workbench, cx| {
            let compressed = cx
                .background_spawn(async move {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
                    rt.block_on(async move {
                        let store = ThreadStore::in_workspace(root);
                        let mut count = 0usize;
                        let _ = store.update(&id, |s| count = s.compact(4)).await;
                        Some(count)
                    })
                })
                .await
                .unwrap_or(0);
            let _ = workbench.update(cx, |workbench, cx| {
                let msg = if compressed > 0 {
                    format!("Compacted {compressed} older conversation messages into a summary digest.")
                } else {
                    "Session history is already compact.".to_owned()
                };
                workbench.agent_chat.lines.push(ChatLine { role: "system".into(), text: msg.into(), ..Default::default() });
                cx.notify();
            });
        })
        .detach();
    }

    /// True when either the `/` slash popup or `@`-file suggestion popup is open.
    pub(super) fn agent_mention_open(&self) -> bool {
        self.agent_chat.slash.as_ref().is_some_and(|s| !s.items.is_empty())
            || self.agent_chat.mention.as_ref().is_some_and(|m| !m.items.is_empty())
    }

    pub(super) fn move_mention_suggest(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(slash) = self.agent_chat.slash.as_mut().filter(|s| !s.items.is_empty()) {
            let len = slash.items.len() as isize;
            slash.selected = (slash.selected as isize + delta).rem_euclid(len) as usize;
            cx.notify();
            return;
        }
        let Some(mention) = self.agent_chat.mention.as_mut() else { return };
        if mention.items.is_empty() {
            return;
        }
        let len = mention.items.len() as isize;
        mention.selected = (mention.selected as isize + delta).rem_euclid(len) as usize;
        cx.notify();
    }

    pub(super) fn dismiss_mention_suggest(&mut self, cx: &mut Context<Self>) {
        self.agent_chat.slash = None;
        self.agent_chat.mention = None;
        cx.notify();
    }

    pub(super) fn accept_mention_suggest(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_chat.slash.as_ref().is_some_and(|s| !s.items.is_empty()) {
            self.accept_slash_suggest(window, cx);
            return;
        }
        let Some(mention) = self.agent_chat.mention.clone() else { return };
        let Some(path) = mention.items.get(mention.selected).cloned() else { return };
        let start = mention.token_start;
        let end = mention.token_end.min(self.agent_chat.input.len());
        let insert = format!("@{path} ");
        self.edit_agent_chat_input(|input| input.insert(Some(start..end), &insert), window, cx);
        self.agent_chat.mention = None;
        cx.notify();
    }

    fn accept_slash_suggest(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(slash) = self.agent_chat.slash.clone() else { return };
        let Some(spec) = slash.items.get(slash.selected).copied() else { return };
        if matches!(spec.cmd, "/new" | "/compact" | "/review" | "/diff" | "/fix" | "/center" | "/history" | "/clear") {
            let cmd = spec.cmd;
            self.agent_chat.slash = None;
            let _ = self.try_handle_slash_command(cmd, window, cx);
            return;
        }
        let next = format!("{} ", spec.cmd);
        self.edit_agent_chat_input(|input| input.set_value(next), window, cx);
        self.agent_chat.slash = None;
        cx.notify();
    }

    fn refresh_slash_suggest(&mut self) {
        let value = self.agent_chat.input.value.as_str();
        if !value.starts_with('/') || value.contains(char::is_whitespace) {
            self.agent_chat.slash = None;
            return;
        }
        let q = value.to_ascii_lowercase();
        let items: Vec<&'static SlashCommandSpec> = SLASH_COMMANDS
            .iter()
            .filter(|spec| spec.cmd.starts_with(&q) || spec.description.to_ascii_lowercase().contains(q.trim_start_matches('/')))
            .collect();
        if items.is_empty() {
            self.agent_chat.slash = None;
        } else {
            let prev = self.agent_chat.slash.as_ref().map(|s| s.selected).unwrap_or(0);
            self.agent_chat.slash = Some(SlashSuggest {
                selected: prev.min(items.len().saturating_sub(1)),
                items,
            });
        }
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
            .and_then(|prev| items.iter().position(|item| prev.items.get(prev.selected) == Some(item)))
            .unwrap_or(0);
        self.agent_chat.mention = Some(MentionSuggest { query, token_start, token_end, items, selected });
    }

    fn ensure_mention_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_chat.mention_files_loading || !self.agent_chat.mention_files.is_empty() {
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
                            files.push(FileEntry { relative_path: relative_path.replace('\\', "/"), path: PathBuf::new() });
                        });
                    }
                    files
                })
                .await;
            let _ = workbench.update(cx, |workbench, cx| {
                let mut paths: Vec<String> = files.into_iter().map(|f| f.relative_path).collect();
                let mut merged = std::mem::take(&mut workbench.agent_chat.mention_files);
                for path in paths.drain(..) {
                    if !merged.iter().any(|existing| existing == &path) {
                        merged.push(path);
                    }
                }
                workbench.agent_chat.mention_files = merged;
                workbench.agent_chat.mention_files_loading = false;
                if workbench.agent_chat.mention.is_some() {
                    let value = workbench.agent_chat.input.value.clone();
                    let caret = workbench.agent_chat.input.selection.1.min(value.chars().count());
                    if let Some((token_start, query, token_end)) = active_at_token(&value, caret) {
                        let items = filter_mention_files(&workbench.agent_chat.mention_files, &query, MENTION_SUGGEST_LIMIT);
                        workbench.agent_chat.mention = Some(MentionSuggest { query, token_start, token_end, items, selected: 0 });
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

    pub(super) fn collect_turn_hints(&self, send_prompt: &mut String, attach_active_editor: bool) -> TurnHints {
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
        if attach_active_editor {
            if let Some(editor_ctx) = self.agent_editor_context() {
                hints.active_file = Some(editor_ctx.relative.clone());
                if !send_prompt.contains(&format!("@{}", editor_ctx.relative)) {
                    *send_prompt = format!("@{} {send_prompt}", editor_ctx.relative);
                }
                if !editor_ctx.selected_text.is_empty() {
                    hints.selection_path = Some(editor_ctx.relative.clone());
                    hints.selection_text = Some(editor_ctx.selected_text.clone());
                }
            }
        } else if let Some(editor_ctx) = self.agent_editor_context() {
            hints.active_file = Some(editor_ctx.relative);
        }
        let diag_markers = self.diagnostics.service.read(MarkerReadOptions {
            severities: Some(ERROR | WARNING),
            take: Some(10),
            ..MarkerReadOptions::default()
        });
        if !diag_markers.is_empty() {
            let mut lines = Vec::with_capacity(diag_markers.len());
            for m in diag_markers {
                let sev = if m.severity == ERROR { "ERROR" } else { "WARN" };
                let file = self
                    .diagnostics
                    .uris
                    .get(&m.resource)
                    .and_then(|u| u["path"].as_str())
                    .map(PathBuf::from)
                    .map(|p| {
                        roots
                            .iter()
                            .find_map(|r| p.strip_prefix(r).ok())
                            .unwrap_or(&p)
                            .display()
                            .to_string()
                            .replace('\\', "/")
                    })
                    .unwrap_or_else(|| m.resource.clone());
                lines.push(format!("  - [{sev}] {file}:{} — {}", m.start_line.max(1), m.message));
            }
            hints.diagnostics_summary = Some(lines.join("\n"));
        }
        hints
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
            self.notify(Notification::new(Severity::Info, "A foreground agent turn is already running. Use /bg <task> to delegate in parallel."));
            return;
        }

        let display = prompt.clone();
        let mut send_prompt = prompt;
        let mut hints = self.collect_turn_hints(&mut send_prompt, true);
        let attached = std::mem::take(&mut self.agent_chat.attachments);
        let image_names: Vec<SharedString> = attached.iter().map(|a| SharedString::from(a.name.clone())).collect();
        let image_urls: Vec<String> = attached.into_iter().map(|a| a.data_url).collect();

        if self.agent_chat.lines.is_empty() {
            let short: String = display.lines().next().unwrap_or("Agent Task").chars().take(64).collect();
            if !short.trim().is_empty() {
                self.agent_chat.session_title = short.into();
            }
        }
        self.agent_chat.plan_ready = false;
        self.agent_chat.lines.push(ChatLine {
            role: "you".into(),
            text: display.into(),
            images: image_names,
            ..Default::default()
        });
        self.agent_chat.streaming.clear();
        self.agent_chat.text_mode = false;
        self.agent_chat.status = "Thinking…".into();
        self.agent_chat.run_state = AgentRunState::Thinking;
        self.agent_chat.orca.set_model(self.agent_chat.settings.model.value.clone());
        self.agent_chat.orca.set_role(self.agent_chat.mode.label());
        self.agent_chat.orca.on_user_submitted();
        self.agent_chat.stick_to_bottom = true;
        self.sync_agent_host_bridge();
        self.scroll_agent_chat_to_bottom();
        cx.notify();

        let mode = self.agent_chat.mode.to_core();
        hints.mode = Some(mode);
        let session_id = self.agent_chat.session_id;
        let exec_id = ExecutionId::new();
        self.agent_chat.execution_id = Some(exec_id);
        let root = root.to_path_buf();
        let (ui_tx, ui_rx) = futures::channel::mpsc::unbounded::<UiUpdate>();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (pause_ctrl, pause_rx) = PauseController::new();
        self.agent_chat.cancel = Some(cancel_tx);
        self.agent_chat.pause = Some(pause_ctrl);
        let changes = self.agent_chat.changes.clone();
        let host_bridge = self.agent_chat.host_bridge.clone();

        thread::Builder::new()
            .name("orca-agent-loop".into())
            .spawn(move || {
                run_agent_thread(
                    root,
                    user_home,
                    session_id,
                    exec_id,
                    false,
                    mode,
                    send_prompt,
                    image_urls,
                    hints,
                    changes,
                    host_bridge,
                    cancel_rx,
                    pause_rx,
                    ui_tx,
                )
            })
            .expect("spawn agent thread");

        cx.spawn_in(window, async move |workbench, cx| {
            let mut ui_rx = ui_rx;
            while let Some(update) = ui_rx.next().await {
                let _ = workbench.update(cx, |workbench, cx| {
                    let mut paint = true;
                    match update {
                        UiUpdate::Token(text) => {
                            workbench.agent_chat.streaming.push_str(&text);
                            workbench.agent_chat.status = "Streaming…".into();
                            // Keep header Orca on a thinking/coding loop without thrashing layout every token.
                            if !matches!(
                                workbench.agent_chat.orca.state(),
                                OrcaCharacterState::ToolRunning
                                    | OrcaCharacterState::Coding
                                    | OrcaCharacterState::Executing
                                    | OrcaCharacterState::WaitingApproval
                            ) {
                                workbench.agent_chat.orca.on_run_state(AgentRunState::Thinking, Some("Streaming reply…"));
                            }
                            const STREAM_PAINT_MS: u64 = 64;
                            if workbench.agent_chat.last_stream_paint.elapsed() < Duration::from_millis(STREAM_PAINT_MS) {
                                paint = false;
                                if !workbench.agent_chat.stream_paint_pending {
                                    workbench.agent_chat.stream_paint_pending = true;
                                    cx.spawn(async move |workbench, cx| {
                                        cx.background_executor().timer(Duration::from_millis(STREAM_PAINT_MS)).await;
                                        let _ = workbench.update(cx, |workbench, cx| {
                                            workbench.agent_chat.stream_paint_pending = false;
                                            workbench.agent_chat.last_stream_paint = Instant::now();
                                            workbench.scroll_agent_chat_to_bottom();
                                            cx.notify();
                                        });
                                    })
                                    .detach();
                                }
                            } else {
                                workbench.agent_chat.last_stream_paint = Instant::now();
                                workbench.scroll_agent_chat_to_bottom();
                            }
                        }
                        UiUpdate::ToolStarted { name, arguments, .. } => {
                            workbench.flush_streaming_assistant();
                            workbench.sync_agent_host_bridge();
                            let summary = summarize_tool_args(&name, &arguments);
                            workbench.agent_chat.status = if summary.is_empty() {
                                format!("Running {name}…").into()
                            } else {
                                format!("Running {name} ({summary})…").into()
                            };
                            workbench.agent_chat.orca.on_tool_started(&name, &summary);
                        }
                        UiUpdate::ToolFinished { id, name, arguments, content, is_error, duration_ms } => {
                            workbench.agent_chat.orca.on_tool_finished(&name);
                            let quiet = is_edit_tool(&name) && !is_error && !content.contains("no net change");
                            if !quiet {
                                let args_summary = summarize_tool_args(&name, &arguments);
                                let first_line = content.lines().next().unwrap_or("");
                                let preview: String = first_line.chars().take(100).collect();
                                let label = if !args_summary.is_empty() {
                                    format!("{name} · {args_summary}")
                                } else if !preview.is_empty() {
                                    format!("{name} · {preview}")
                                } else {
                                    name.clone()
                                };
                                let role = if is_error { "tool_error" } else { "tool" };
                                let args_pretty = serde_json::to_string_pretty(&arguments).unwrap_or_default();
                                workbench.agent_chat.lines.push(ChatLine {
                                    role: role.into(),
                                    text: label.into(),
                                    tool: Some(ToolTrace {
                                        id: id.into(),
                                        args_pretty: args_pretty.into(),
                                        output: content.into(),
                                        duration_ms,
                                    }),
                                    ..Default::default()
                                });
                            }
                            workbench.agent_chat.status = "Thinking…".into();
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::FileChanged { path, kind, added, removed, diff } => {
                            workbench.flush_streaming_assistant();
                            workbench.agent_chat.orca.on_file_changed(&path);
                            let card = EditCard { path: path.clone().into(), kind, added, removed, diff: diff.into() };
                            workbench.agent_chat.lines.push(ChatLine { role: "edit".into(), text: path.into(), edit: Some(card), ..Default::default() });
                            workbench.agent_refresh_changes();
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::Usage(usage) => {
                            workbench.agent_chat.usage = Some(usage);
                        }
                        UiUpdate::StateChanged { execution_id, state, detail } => {
                            workbench.agent_chat.execution_id = Some(execution_id);
                            workbench.agent_chat.run_state = state;
                            let detail_ref = detail.as_deref().filter(|s| !s.is_empty());
                            if let Some(d) = detail_ref {
                                workbench.agent_chat.status = format!("{} · {d}", state.label()).into();
                            } else if state.is_active() {
                                workbench.agent_chat.status = state.label().into();
                            }
                            workbench.sync_orca_from_run_state(state, detail_ref, cx);
                            if state == AgentRunState::Reviewing {
                                workbench.sync_agent_host_bridge();
                            }
                        }
                        UiUpdate::Metrics(metrics) => {
                            workbench.agent_chat.metrics = metrics;
                        }
                        UiUpdate::Todos(items) => {
                            workbench.flush_streaming_assistant();
                            let line = ChatLine { role: "todos".into(), text: agent_core::todo_markdown(&items).into(), ..Default::default() };
                            match workbench.agent_chat.lines.iter_mut().rev().find(|line| line.role.as_ref() == "todos") {
                                Some(existing) => *existing = line,
                                None => workbench.agent_chat.lines.push(line),
                            }
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::Notice(text) => {
                            workbench.agent_chat.text_mode = true;
                            let text: SharedString = text.into();
                            if !workbench.agent_chat.lines.iter().any(|line| line.role.as_ref() == "system" && line.text == text) {
                                workbench.agent_chat.lines.push(ChatLine { role: "system".into(), text, ..Default::default() });
                            }
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::Approval(pending) => {
                            workbench.flush_streaming_assistant();
                            workbench.agent_chat.status = "Waiting for your approval…".into();
                            workbench.agent_chat.orca.on_waiting_approval(&pending.request.summary);
                            workbench.agent_chat.pending_approval = Some(pending);
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::Timeline(entries) => {
                            workbench.agent_chat.timeline = entries;
                        }
                        UiUpdate::Done { summaries, session } => {
                            workbench.flush_streaming_assistant();
                            let already_stopped = workbench.agent_chat.status.as_ref() == "Stopped"
                                || workbench.agent_chat.status.as_ref() == "Stopping…"
                                || workbench.agent_chat.run_state == AgentRunState::Cancelled;
                            if already_stopped {
                                workbench.agent_chat.status = "Stopped".into();
                                workbench.agent_chat.run_state = AgentRunState::Cancelled;
                            } else {
                                workbench.agent_chat.status = "Done".into();
                                workbench.agent_chat.orca.on_completed();
                                let orca_gen = workbench.agent_chat.orca.generation();
                                workbench.schedule_orca_settle(orca_gen, std::time::Duration::from_millis(2800), cx);
                                if workbench.agent_chat.mode == AgentChatMode::Plan
                                    && workbench.agent_chat.lines.iter().any(|l| l.role.as_ref() == "agent")
                                {
                                    workbench.agent_chat.plan_ready = true;
                                }
                            }
                            if let Some(sess) = session {
                                workbench.agent_chat.timeline = sess.timeline.clone();
                                workbench.agent_chat.session_title = sess.display_title().into();
                                if workbench.agent_chat.selected_center_session == Some(sess.id) {
                                    workbench.agent_chat.selected_center_detail = Some(sess);
                                }
                            }
                            workbench.agent_chat.summaries_loaded(summaries);
                            workbench.finish_agent_turn();
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::Error { message, summaries, session } => {
                            workbench.flush_streaming_assistant();
                            workbench.agent_chat.orca.on_failed(&message);
                            let orca_gen = workbench.agent_chat.orca.generation();
                            workbench.schedule_orca_settle(orca_gen, std::time::Duration::from_millis(4200), cx);
                            workbench.agent_chat.lines.push(ChatLine { role: "error".into(), text: message.into(), ..Default::default() });
                            workbench.agent_chat.status = "Failed".into();
                            if let Some(sess) = session {
                                workbench.agent_chat.timeline = sess.timeline.clone();
                                if workbench.agent_chat.selected_center_session == Some(sess.id) {
                                    workbench.agent_chat.selected_center_detail = Some(sess);
                                }
                            }
                            workbench.agent_chat.summaries_loaded(summaries);
                            workbench.finish_agent_turn();
                            workbench.scroll_agent_chat_to_bottom();
                        }
                    }
                    if paint {
                        cx.notify();
                    }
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

    /// One live Orca + status for the in-progress turn (not repeated on past replies).
    fn render_orca_live_status(&self, muted: gpui::Rgba, _cx: &mut Context<Self>) -> gpui::AnyElement {
        let reduced_motion = self.is_motion_reduced();
        let label = if !self.agent_chat.status.is_empty() {
            self.agent_chat.status.clone()
        } else if !self.agent_chat.orca.detail().is_empty() {
            SharedString::from(self.agent_chat.orca.detail().to_owned())
        } else {
            SharedString::from(self.agent_chat.orca.state().status_label())
        };
        div()
            .id("orca-live-status")
            .w_full()
            .mt(px(4.))
            .px(px(6.))
            .py(px(6.))
            .rounded(px(10.))
            .bg(gpui::Rgba { r: 0.05, g: 0.28, b: 0.42, a: 0.16 })
            .flex()
            .items_center()
            .gap(px(10.))
            .child(render_orca_character(&self.agent_chat.orca, OrcaSize::Compact, false, reduced_motion, true))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(px(11.)).font_weight(gpui::FontWeight::MEDIUM).text_color(muted).child(self.agent_chat.orca.state().status_label()))
                    .child(div().truncate().text_size(px(11.5)).text_color(muted).child(label)),
            )
            .into_any_element()
    }

    /// Spawns an isolated Background Agent task with its own `SessionId`, `ChangeTracker`, and cancellation handle.
    pub(super) fn start_background_agent_run(
        &mut self,
        prompt: String,
        mode: AgentMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a workspace folder before launching a Background Agent.");
            return;
        };
        let user_home = self.agent_user_home(cx);
        let (settings, _) = match agent_settings::resolve_agent_runtime(&user_home) {
            Ok(rt) => rt,
            Err(message) => {
                self.notify_error(&message);
                self.open_agent_settings(window, cx);
                return;
            }
        };

        let session_id = SessionId::new();
        let exec_id = ExecutionId::new();
        let title: String = prompt.lines().next().unwrap_or("Background Task").trim().chars().take(68).collect();
        let mut send_prompt = prompt;
        let mut hints = self.collect_turn_hints(&mut send_prompt, false);
        hints.mode = Some(mode);
        self.sync_agent_host_bridge();

        let (ui_tx, ui_rx) = futures::channel::mpsc::unbounded::<UiUpdate>();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (pause_ctrl, pause_rx) = PauseController::new();
        let bg_changes = ChangeTracker::new();
        let host_bridge = self.agent_chat.host_bridge.clone();

        self.agent_chat.background_tasks.insert(
            0,
            BackgroundTaskState {
                id: session_id,
                execution_id: exec_id,
                title: title.clone().into(),
                mode,
                model: settings.model.clone().into(),
                status: SessionStatus::Running,
                run_state: AgentRunState::Thinking,
                metrics: UsageMetrics::default(),
                timeline: Vec::new(),
                changed_files: Vec::new(),
                total_tokens: 0,
                cancel: Some(cancel_tx),
                pause: Some(pause_ctrl),
                pending_approval: None,
            },
        );
        self.agent_chat.selected_center_session = Some(session_id);
        self.notify(Notification::new(Severity::Info, format!("Started Background Agent: {title}")));
        cx.notify();

        let root_bg = root.to_path_buf();
        let changes_for_thread = bg_changes.clone();
        thread::Builder::new()
            .name(format!("orca-bg-{session_id}"))
            .spawn(move || {
                run_agent_thread(
                    root_bg,
                    user_home,
                    session_id,
                    exec_id,
                    true,
                    mode,
                    send_prompt,
                    Vec::new(),
                    hints,
                    changes_for_thread,
                    host_bridge,
                    cancel_rx,
                    pause_rx,
                    ui_tx,
                )
            })
            .expect("spawn background agent thread");

        cx.spawn_in(window, async move |workbench, cx| {
            let mut ui_rx = ui_rx;
            while let Some(update) = ui_rx.next().await {
                let _ = workbench.update(cx, |workbench, cx| {
                    match update {
                        UiUpdate::Timeline(entries) => {
                            if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|t| t.id == session_id) {
                                bg.timeline = entries;
                            }
                        }
                        UiUpdate::Usage(usage) => {
                            if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|t| t.id == session_id) {
                                bg.total_tokens = usage.used();
                            }
                        }
                        UiUpdate::StateChanged { state, .. } => {
                            if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|t| t.id == session_id) {
                                bg.run_state = state;
                            }
                            if state == AgentRunState::Reviewing {
                                workbench.sync_agent_host_bridge();
                            }
                        }
                        UiUpdate::Metrics(metrics) => {
                            if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|t| t.id == session_id) {
                                bg.total_tokens = metrics.total_tokens;
                                bg.metrics = metrics;
                            }
                        }
                        UiUpdate::FileChanged { .. } => {
                            if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|t| t.id == session_id) {
                                bg.changed_files = bg_changes.list();
                            }
                        }
                        UiUpdate::Approval(pending) => {
                            if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|t| t.id == session_id) {
                                bg.status = SessionStatus::WaitingApproval;
                                bg.pending_approval = Some(pending);
                            }
                        }
                        UiUpdate::Done { summaries, session } => {
                            if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|t| t.id == session_id) {
                                bg.cancel = None;
                                bg.pause = None;
                                bg.pending_approval = None;
                                bg.changed_files = bg_changes.list();
                                if let Some(ref s) = session {
                                    bg.status = s.status;
                                    bg.run_state = if s.status == SessionStatus::Cancelled {
                                        AgentRunState::Cancelled
                                    } else {
                                        AgentRunState::Completed
                                    };
                                    bg.timeline = s.timeline.clone();
                                    bg.total_tokens = s.total_tokens;
                                } else {
                                    bg.status = SessionStatus::Completed;
                                    bg.run_state = AgentRunState::Completed;
                                }
                            }
                            if let Some(sess) = session {
                                if workbench.agent_chat.selected_center_session == Some(sess.id) {
                                    workbench.agent_chat.selected_center_detail = Some(sess);
                                }
                            }
                            workbench.agent_chat.summaries_loaded(summaries);
                            workbench.notify(Notification::new(Severity::Info, format!("Background Agent finished: {title}")));
                        }
                        UiUpdate::Error { message, summaries, session } => {
                            if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|t| t.id == session_id) {
                                bg.cancel = None;
                                bg.pause = None;
                                bg.pending_approval = None;
                                bg.status = SessionStatus::Failed;
                                bg.run_state = AgentRunState::Failed;
                                if let Some(ref s) = session {
                                    bg.timeline = s.timeline.clone();
                                }
                            }
                            if let Some(sess) = session {
                                if workbench.agent_chat.selected_center_session == Some(sess.id) {
                                    workbench.agent_chat.selected_center_detail = Some(sess);
                                }
                            }
                            workbench.agent_chat.summaries_loaded(summaries);
                            workbench.notify_error(format!("Background Agent failed ({title}): {message}"));
                        }
                        _ => {}
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Snapshots live IDE diagnostics from `MarkerService` into the thread-safe `SnapshotHostBridge`
    /// so `read_diagnostics` and the Post-Edit Verification Gate inspect real LSP markers off the UI thread.
    pub(super) fn sync_agent_host_bridge(&self) {
        let root = self.workspace().and_then(|w| w.folders.first().map(|f| f.path.clone()));
        let markers = self.diagnostics.service.read(MarkerReadOptions {
            take: Some(128),
            ..MarkerReadOptions::default()
        });
        let mut out = Vec::with_capacity(markers.len());
        for m in markers {
            let severity = match m.severity {
                s if s == ERROR => DiagnosticSeverity::Error,
                s if s == WARNING => DiagnosticSeverity::Warning,
                s if s == INFO => DiagnosticSeverity::Info,
                _ => DiagnosticSeverity::Hint,
            };
            let raw_path = self
                .diagnostics
                .uris
                .get(&m.resource)
                .and_then(|u| u["path"].as_str())
                .map(PathBuf::from);
            let file = match (&root, raw_path) {
                (Some(r), Some(p)) => p
                    .strip_prefix(r)
                    .unwrap_or(&p)
                    .display()
                    .to_string()
                    .replace('\\', "/"),
                (_, Some(p)) => p.display().to_string().replace('\\', "/"),
                _ => m.resource.clone(),
            };
            out.push(HostDiagnostic {
                file,
                line: m.start_line.max(1) as usize,
                column: m.start_column.max(1) as usize,
                severity,
                message: m.message.clone(),
                source: m.source.clone(),
            });
        }
        self.agent_chat.host_bridge.set_diagnostics(out);
    }

    fn finish_agent_turn(&mut self) {
        AGENT_RUNNING.store(false, Ordering::SeqCst);
        self.agent_chat.cancel = None;
        self.agent_chat.pause = None;
        if self.agent_chat.run_state == AgentRunState::Cancelled {
            // Keep cancelled — Stop already settled the UI.
        } else if self.agent_chat.run_state.is_active() {
            self.agent_chat.run_state = AgentRunState::Completed;
        }
        if let Some(pending) = self.agent_chat.pending_approval.take() {
            pending.resolve(agent_core::Decision::Deny);
        }
        self.agent_refresh_changes();
    }

    pub(super) fn flush_streaming_assistant(&mut self) {
        if !self.agent_chat.streaming.is_empty() {
            let text = std::mem::take(&mut self.agent_chat.streaming);
            let text = reply_for_display(&text, self.agent_chat.text_mode);
            if !text.trim().is_empty() {
                self.agent_chat.lines.push(ChatLine { role: "agent".into(), text: text.into(), ..Default::default() });
            }
        }
    }

    pub(super) fn scroll_agent_chat_to_bottom(&mut self) {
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

        let pal = self.md_palette();
        let (muted, fg) = (pal.muted, pal.fg);
        let side = self.color("sideBar.background");
        let bubble = self.color("input.background");
        let error_fg = self.color("errorForeground");
        let border = self.color("input.border");
        let running = self.agent_chat.cancel.is_some();

        let top_bar = self.render_agent_session_bar(fg, muted, border, cx);

        let mut transcript = Vec::new();
        if self.agent_chat.lines.is_empty() && self.agent_chat.streaming.is_empty() {
            transcript.push(self.render_agent_empty_state(fg, muted, border, cx));
        } else {
            for (index, line) in self.agent_chat.lines.iter().enumerate() {
                transcript.push(self.render_chat_line(Some(index), line, &pal, bubble, error_fg, cx));
            }
            let streaming_text = reply_for_display(&self.agent_chat.streaming, self.agent_chat.text_mode);
            if !streaming_text.trim().is_empty() {
                let streaming = ChatLine { role: "agent".into(), text: streaming_text.into(), ..Default::default() };
                transcript.push(self.render_chat_line(None, &streaming, &pal, bubble, error_fg, cx));
            }
            if running && self.agent_chat.pending_approval.is_none() {
                // Single live Orca for the current turn only (never per historical message).
                transcript.push(self.render_orca_live_status(muted, cx));
            }
        }

        let focused = self.agent_chat.input_focus.is_focused(window);
        let look = InputLook {
            password: false,
            placeholder: Some(if running {
                "Orca is working… Esc or Stop to cancel"
            } else {
                "Message Orca…  (@file, /command, images)"
            }.into()),
            focused,
        };
        let attachment_row = self.render_attachment_chips(fg, muted, border, cx);
        let focus_border = self.color("focusBorder");
        let composer_border = if focused {
            focus_border
        } else if running {
            gpui::Rgba { r: 0.15, g: 0.55, b: 0.75, a: 0.55 }
        } else {
            self.color("input.border")
        };
        let input_row = div()
            .w_full()
            .min_h(px(52.))
            .px(px(12.))
            .pt(px(10.))
            .pb(px(6.))
            .flex()
            .items_start()
            .cursor_text()
            .child(div().flex_1().min_w_0().min_h(px(36.)).flex().child(self.input_text(InputId::AgentChat, look, cx)));
        let toolbar = self.render_agent_toolbar(&pal, error_fg, running, cx);
        let status_chip = if running {
            Some(
                div()
                    .mx(px(10.))
                    .mt(px(8.))
                    .mb(px(0.))
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(6.))
                    .bg(gpui::Rgba { r: 0.08, g: 0.35, b: 0.5, a: 0.22 })
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().size(px(6.)).rounded_full().bg(gpui::Rgba { r: 0.25, g: 0.85, b: 1., a: 1. }))
                    .child(div().text_size(px(10.5)).text_color(muted).child(self.agent_chat.status.clone()))
                    .into_any_element(),
            )
        } else {
            None
        };
        let composer = div()
            .id("orca-agent-composer")
            .flex_none()
            .mx(px(10.))
            .mb(px(10.))
            .mt(px(4.))
            .rounded(px(14.))
            .border_1()
            .border_color(composer_border)
            .bg(gpui::Rgba { a: 0.92, ..self.color("input.background") })
            .flex()
            .flex_col()
            .children(status_chip)
            .children(attachment_row)
            .child(input_row)
            .child(toolbar);

        let slash_popup = self.render_slash_suggest(muted, fg, cx);
        let mention_popup = self.render_mention_suggest(muted, fg, cx);
        let usage_popover = self.render_agent_context_usage(fg, muted, cx);
        let plan_banner = self.render_plan_ready_banner(fg, muted, cx);
        let approval = self.render_agent_approval(fg, muted, pal.code_bg, cx);
        let changes_bar = self.render_agent_changes(fg, muted, cx);
        let scroll = self.agent_chat.scroll.clone();
        let transcript_body = div()
            .id("orca-agent-transcript")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.))
            .px(px(12.))
            .py(px(12.))
            .children(transcript);
        let transcript_scroll = self.scrollable("orca-agent-transcript-scroll", Some(&scroll), transcript_body, cx).flex_1().min_h_0().w_full();

        div()
            .id("orca-agent-chat")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .bg(side)
            .child(top_bar)
            .child(transcript_scroll)
            .children(slash_popup)
            .children(mention_popup)
            .children(usage_popover)
            .children(plan_banner)
            .children(approval)
            .children(changes_bar)
            .child(composer)
            .into_any_element()
    }

    fn render_agent_session_bar(&self, fg: gpui::Rgba, muted: gpui::Rgba, border: gpui::Rgba, cx: &mut Context<Self>) -> gpui::AnyElement {
        let bg_running = self.agent_chat.background_tasks.iter().filter(|t| t.status.is_active()).count();
        let running_turn = self.agent_chat.cancel.is_some();
        // Animate only the live status row during a turn; keep header as a still to avoid dual-GIF stutter.
        let reduced_motion = self.is_motion_reduced() || running_turn;
        let online = running_turn || self.agent_chat.orca.state().priority() > 0;
        let mut right = div().flex().items_center().gap(px(4.));
        if self.agent_chat.run_state != AgentRunState::Idle || self.agent_chat.orca.state() != OrcaCharacterState::Idle {
            right = right.child(
                div()
                    .px(px(6.))
                    .py(px(1.5))
                    .rounded(px(99.))
                    .border_1()
                    .border_color(gpui::Rgba { a: 0.45, ..border })
                    .text_size(px(10.))
                    .text_color(muted)
                    .child(self.agent_chat.orca.state().status_label()),
            );
        }
        if self.agent_chat.metrics.estimated_cost_usd > 0.0 {
            right = right.child(
                div()
                    .id("agent-cost-pill")
                    .px(px(5.))
                    .py(px(1.5))
                    .rounded(px(4.))
                    .text_size(px(10.))
                    .text_color(muted)
                    .tooltip(self.title_tooltip(format!(
                        "Prompt: {} tok · Completion: {} tok · Tools: {} · Retries: {}",
                        self.agent_chat.metrics.prompt_tokens,
                        self.agent_chat.metrics.completion_tokens,
                        self.agent_chat.metrics.tool_calls,
                        self.agent_chat.metrics.retries
                    )))
                    .child(format!("~${:.4}", self.agent_chat.metrics.estimated_cost_usd)),
            );
        }
        if bg_running > 0 {
            right = right.child(
                div()
                    .id("orca-agent-bg-pill")
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(99.))
                    .bg(gpui::Rgba { a: 0.18, ..self.color("button.background") })
                    .text_size(px(10.))
                    .text_color(fg)
                    .cursor_pointer()
                    .tooltip(self.title_tooltip("Running Background Agents — open Command Center".to_owned()))
                    .child(format!("{bg_running} bg"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            workbench.open_agent_command_center(window, cx);
                        }),
                    ),
            );
        }
        right = right
            .child(self.agent_icon_button("agent-bar-new", "add", "New Agent Task (/new)", cx, |workbench, window, cx| {
                workbench.start_new_agent_session(window, cx);
            }))
            .child(self.agent_icon_button("agent-bar-history", "history", "Agent History & Library (/history)", cx, |workbench, window, cx| {
                workbench.execute_command(OPEN_AGENT_HISTORY_COMMAND, Vec::new(), window, cx);
            }))
            .child(self.agent_icon_button("agent-bar-center", "layers", "Open Agent Command Center (/center)", cx, |workbench, window, cx| {
                workbench.execute_command(OPEN_COMMAND_CENTER_COMMAND, Vec::new(), window, cx);
            }));

        let model_label = {
            let m = self.agent_chat.settings.model.value.trim();
            if m.is_empty() { "Model unset".to_owned() } else { m.to_owned() }
        };
        let status_detail = if self.agent_chat.orca.detail().is_empty() {
            SharedString::from(self.agent_chat.orca.state().status_label())
        } else {
            SharedString::from(self.agent_chat.orca.detail().to_owned())
        };
        let orca = render_orca_character(&self.agent_chat.orca, OrcaSize::Header, false, reduced_motion, true);
        let identity = div()
            .id("orca-agent-header")
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(10.))
            .cursor_pointer()
            .tooltip(self.title_tooltip(format!(
                "{} · {} · {}",
                self.agent_chat.orca.agent_name(),
                self.agent_chat.orca.state().status_label(),
                model_label
            )))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if workbench.agent_chat.pending_approval.is_some() {
                        workbench.scroll_agent_chat_to_bottom();
                    } else {
                        workbench.open_agent_command_center(window, cx);
                    }
                    cx.notify();
                }),
            )
            .child(orca)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(self.agent_chat.orca.agent_name().to_owned()),
                            )
                            .child(
                                div()
                                    .size(px(7.))
                                    .rounded_full()
                                    .bg(if online {
                                        gpui::Rgba { r: 0.2, g: 0.85, b: 0.55, a: 1. }
                                    } else {
                                        gpui::Rgba { r: 0.45, g: 0.5, b: 0.55, a: 1. }
                                    }),
                            )
                            .child(div().text_size(px(10.)).text_color(muted).child(if online { "Active" } else { "Ready" })),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(muted)
                            .child(format!("{} · {}", self.agent_chat.mode.label(), model_label)),
                    )
                    .child(div().truncate().text_size(px(10.5)).text_color(muted).child(status_detail)),
            );

        let mut column = div()
            .w_full()
            .px(px(10.))
            .py(px(8.))
            .border_b_1()
            .border_color(gpui::Rgba { a: 0.45, ..border })
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(div().w_full().flex().items_start().justify_between().gap(px(6.)).child(identity).child(right));

        if bg_running > 0 {
            let mut cards = Vec::new();
            for task in self.agent_chat.background_tasks.iter().filter(|t| t.status.is_active()).take(4) {
                let mut mgr = OrcaCharacterStateManager::new(task.id.to_string(), task.title.clone());
                mgr.set_role(task.mode.as_str());
                mgr.set_model(task.model.clone());
                mgr.on_run_state(task.run_state, None);
                cards.push(render_orca_activity_card(&mgr, muted, fg, border, reduced_motion));
            }
            if !cards.is_empty() {
                column = column.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(div().text_size(px(10.)).text_color(muted).child("Multi-agent activity"))
                        .children(cards),
                );
            }
        }

        column.into_any_element()
    }

    fn render_agent_empty_state(&self, fg: gpui::Rgba, muted: gpui::Rgba, border: gpui::Rgba, cx: &mut Context<Self>) -> gpui::AnyElement {
        let quick_chip = |id: &'static str, icon: &'static str, label: &'static str, cmd: &'static str, cx: &mut Context<Self>| {
            div()
                .id(id)
                .px(px(9.))
                .py(px(5.))
                .rounded(px(6.))
                .border_1()
                .border_color(gpui::Rgba { a: 0.55, ..border })
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(11.5))
                .text_color(fg)
                .cursor_pointer()
                .hover(|style| style.bg(self.color("list.hoverBackground")))
                .child(self.icon(icon, 14., 12., muted))
                .child(label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        workbench.execute_command(cmd, Vec::new(), window, cx);
                    }),
                )
                .into_any_element()
        };

        let reduced_motion = self.is_motion_reduced();
        let greeting = render_orca_character(&self.agent_chat.orca, OrcaSize::Expanded, true, reduced_motion, true);
        div()
            .px(px(4.))
            .py(px(14.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(10.))
            .child(greeting)
            .child(div().text_size(px(15.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(fg).child("Orca Agent Harness"))
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(muted)
                    .text_center()
                    .child("Delegate multi-file tasks across the repository. Reference files with @path, attach screenshots, or type / for commands (/plan, /debug, /bg, /review, /compact)."),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .child(quick_chip("empty-cmd-center", "layers", "Agent Command Center", OPEN_COMMAND_CENTER_COMMAND, cx))
                    .child(quick_chip("empty-bg-agent", "rocket", "New Background Agent", NEW_BACKGROUND_AGENT_COMMAND, cx))
                    .child(quick_chip("empty-fix-diag", "bug", "Fix Diagnostics", super::agent_command_center::FIX_DIAGNOSTICS_COMMAND, cx))
                    .child(quick_chip("empty-review", "diff", "Review Changes", super::agent_command_center::REVIEW_CHANGES_COMMAND, cx)),
            )
            .into_any_element()
    }

    fn render_attachment_chips(&self, fg: gpui::Rgba, muted: gpui::Rgba, border: gpui::Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.agent_chat.attachments.is_empty() {
            return None;
        }
        let chips: Vec<_> = self
            .agent_chat
            .attachments
            .iter()
            .enumerate()
            .map(|(idx, att)| {
                div()
                    .id(("orca-img-chip", idx))
                    .px(px(7.))
                    .py(px(2.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(gpui::Rgba { a: 0.6, ..border })
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(11.))
                    .text_color(fg)
                    .child(self.icon("file-media", 12., 11., muted))
                    .child(format!("{} ({} KB)", att.name, att.size_kb))
                    .child(
                        div()
                            .id(("orca-img-rm", idx))
                            .cursor_pointer()
                            .text_color(muted)
                            .hover(|s| s.text_color(fg))
                            .child("×")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    if idx < workbench.agent_chat.attachments.len() {
                                        workbench.agent_chat.attachments.remove(idx);
                                        cx.notify();
                                    }
                                }),
                            ),
                    )
                    .into_any_element()
            })
            .collect();
        Some(div().w_full().px(px(8.)).pt(px(6.)).flex().flex_wrap().gap(px(4.)).children(chips).into_any_element())
    }

    fn render_plan_ready_banner(&self, fg: gpui::Rgba, muted: gpui::Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.agent_chat.plan_ready || self.agent_chat.cancel.is_some() {
            return None;
        }
        let accent = self.color("button.background");
        Some(
            div()
                .id("orca-plan-ready-banner")
                .mx(px(10.))
                .mt(px(4.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(8.))
                .border_1()
                .border_color(gpui::Rgba { a: 0.55, ..accent })
                .bg(gpui::Rgba { a: 0.1, ..accent })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(fg)
                        .child("Implementation plan ready. Approve to execute in Agent Mode."),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .id("orca-plan-dismiss")
                                .px(px(7.))
                                .py(px(3.))
                                .rounded(px(5.))
                                .text_size(px(11.))
                                .text_color(muted)
                                .cursor_pointer()
                                .hover(|s| s.text_color(fg))
                                .child("Dismiss")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        workbench.agent_chat.plan_ready = false;
                                        cx.notify();
                                    }),
                                ),
                        )
                        .child(
                            div()
                                .id("orca-plan-approve-run")
                                .px(px(9.))
                                .py(px(3.))
                                .rounded(px(5.))
                                .bg(accent)
                                .text_size(px(11.))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(self.color("button.foreground"))
                                .cursor_pointer()
                                .child("Approve & Execute")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        workbench.agent_chat.plan_ready = false;
                                        workbench.agent_chat.mode = AgentChatMode::Agent;
                                        workbench.start_agent_run(
                                            "Execute the approved implementation plan step by step, and verify all changes.".to_owned(),
                                            window,
                                            cx,
                                        );
                                    }),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_agent_toolbar(&self, pal: &agent_chat_md::MdPalette, error_fg: gpui::Rgba, running: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        let fg = pal.fg;
        let muted = pal.muted;
        let hover_bg = self.color("toolbar.hoverBackground");

        let mode_segment = |mode: AgentChatMode, hint: &'static str, cx: &mut Context<Self>| {
            let active = self.agent_chat.mode == mode;
            div()
                .id(SharedString::from(format!("agent-mode-{}", mode.label())))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(6.))
                .text_size(px(11.))
                .cursor_pointer()
                .when(active, |segment| {
                    segment
                        .bg(gpui::Rgba { r: 0.12, g: 0.45, b: 0.7, a: 0.35 })
                        .text_color(fg)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                })
                .when(!active, |segment| segment.text_color(muted).hover(|style| style.bg(hover_bg).text_color(fg)))
                .tooltip(self.title_tooltip(hint.to_owned()))
                .child(mode.label())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        workbench.agent_chat.mode = mode;
                        cx.notify();
                    }),
                )
        };
        let modes = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(2.))
            .rounded(px(8.))
            .bg(gpui::Rgba { a: 0.08, ..fg })
            .child(mode_segment(AgentChatMode::Ask, "Ask: read-only answers & exploration", cx))
            .child(mode_segment(AgentChatMode::Agent, "Agent: autonomous edits & commands", cx))
            .child(mode_segment(AgentChatMode::Plan, "Plan: architecture & step-by-step plan", cx))
            .child(mode_segment(AgentChatMode::Debug, "Debug: root-cause investigation, fix & verification", cx));

        let model = self.agent_chat.settings.model.value.trim().to_owned();
        let model_label = if self.agent_chat.use_mock {
            "mock".to_owned()
        } else if model.is_empty() {
            self.agent_chat.settings.provider.label().to_owned()
        } else {
            format!("{} · {}", self.agent_chat.settings.provider.label(), model)
        };
        let model_pill = div()
            .id("agent-model")
            .flex_1()
            .min_w_0()
            .px(px(6.))
            .py(px(3.))
            .rounded(px(5.))
            .text_size(px(11.))
            .text_color(muted)
            .truncate()
            .cursor_pointer()
            .hover(|style| style.bg(hover_bg).text_color(fg))
            .tooltip(self.title_tooltip("Provider and model (open settings)".to_owned()))
            .child(SharedString::from(model_label))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    workbench.open_agent_settings(window, cx);
                }),
            );

        let can_send = !self.agent_chat.input.value.trim().is_empty() || !self.agent_chat.attachments.is_empty();
        let is_paused = self.agent_chat.pause.as_ref().is_some_and(PauseController::is_paused);
        let send = if running {
            div()
                .id("agent-run-controls")
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .id("agent-pause")
                        .h(px(30.))
                        .px(px(10.))
                        .rounded(px(8.))
                        .bg(self.color("toolbar.hoverBackground"))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .cursor_pointer()
                        .tooltip(self.title_tooltip(if is_paused { "Resume Agent".to_owned() } else { "Pause Agent".to_owned() }))
                        .child(self.icon(if is_paused { "debug-continue" } else { "debug-pause" }, 16., 13., fg))
                        .child(div().text_size(px(11.)).text_color(fg).child(if is_paused { "Resume" } else { "Pause" }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                workbench.agent_toggle_pause(cx);
                            }),
                        ),
                )
                .child(
                    div()
                        .id("agent-stop")
                        .h(px(30.))
                        .px(px(12.))
                        .rounded(px(8.))
                        .bg(error_fg)
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .cursor_pointer()
                        .tooltip(self.title_tooltip("Stop immediately (Esc)".to_owned()))
                        .child(self.icon("debug-stop", 16., 13., gpui::rgb(0xffffff)))
                        .child(div().text_size(px(11.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(gpui::rgb(0xffffff)).child("Stop"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                workbench.agent_stop(cx);
                            }),
                        ),
                )
        } else {
            div()
                .id("agent-send")
                .flex_none()
                .h(px(30.))
                .px(px(12.))
                .rounded(px(8.))
                .bg(gpui::Rgba { a: if can_send { 1.0 } else { 0.35 }, ..self.color("button.background") })
                .flex()
                .items_center()
                .gap(px(5.))
                .when(can_send, |button| button.cursor_pointer())
                .tooltip(self.title_tooltip("Send (Enter)".to_owned()))
                .child(self.icon("arrow-up", 16., 13., self.color("button.foreground")))
                .child(div().text_size(px(11.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(self.color("button.foreground")).child("Send"))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        workbench.accept_agent_chat_input(window, cx);
                    }),
                )
        };

        let mut actions = div().flex_none().flex().items_center().gap(px(2.));
        actions = actions.child(self.agent_icon_button("agent-attach", "mention", "Mention a file (@)", cx, |workbench, window, cx| {
            workbench.edit_agent_chat_input(|input| input.insert(None, "@"), window, cx);
            window.focus(&workbench.agent_chat.input_focus.clone(), cx);
        }));
        actions = actions.child(self.agent_icon_button("agent-attach-img", "file-media", "Attach image", cx, |workbench, window, cx| {
            workbench.prompt_attach_image_to_agent(window, cx);
        }));
        if !running {
            actions = actions.child(self.agent_icon_button("agent-clear", "clear-all", "Clear chat", cx, |workbench, window, cx| {
                workbench.execute_command(CLEAR_AGENT_COMMAND, Vec::new(), window, cx);
            }));
        }
        if self.agent_chat.use_mock {
            actions = actions.child(self.agent_icon_button("agent-mock", "beaker", "Mock provider is on (turn off)", cx, |workbench, window, cx| {
                workbench.execute_command("orr.workbench.action.toggleAgentMock", Vec::new(), window, cx);
            }));
        }
        actions = actions.child(self.render_agent_usage_button(fg, muted, cx));
        actions = actions.child(self.agent_icon_button("agent-settings", "gear", "Agent settings", cx, |workbench, window, cx| workbench.open_agent_settings(window, cx)));

        div()
            .w_full()
            .px(px(6.))
            .pb(px(6.))
            .flex()
            .items_center()
            .gap(px(4.))
            .child(modes)
            .child(model_pill)
            .child(actions)
            .child(send)
            .into_any_element()
    }

    pub(super) fn agent_icon_button(
        &self,
        id: &'static str,
        icon: &str,
        hint: &'static str,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static,
    ) -> gpui::AnyElement {
        let hover_bg = self.color("toolbar.hoverBackground");
        self.icon(icon, 24., 14., self.foreground_or("icon.foreground"))
            .id(id)
            .rounded(px(5.))
            .cursor_pointer()
            .hover(|style| style.bg(hover_bg))
            .tooltip(self.title_tooltip(hint.to_owned()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    on_click(workbench, window, cx);
                }),
            )
            .into_any_element()
    }

    fn render_chat_line(
        &self,
        index: Option<usize>,
        line: &ChatLine,
        pal: &agent_chat_md::MdPalette,
        bubble: gpui::Rgba,
        error_fg: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (fg, muted, code_bg) = (pal.fg, pal.muted, pal.code_bg);
        let scope = index.map_or_else(|| "stream".to_owned(), |index| format!("m{index}"));
        match line.role.as_ref() {
            "you" => {
                let mut inner = div()
                    .max_w(relative(0.92))
                    .min_w_0()
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(10.))
                    .bg(bubble)
                    .flex()
                    .flex_col()
                    .gap(px(4.));
                if !line.images.is_empty() {
                    let tags: Vec<_> = line
                        .images
                        .iter()
                        .map(|img| div().text_size(px(10.5)).text_color(muted).child(format!("🖼 {img}")).into_any_element())
                        .collect();
                    inner = inner.child(div().flex().flex_wrap().gap(px(6.)).children(tags));
                }
                inner = inner.child(self.render_markdown(&line.blocks(), pal, &scope, cx));
                div().w_full().flex().justify_end().child(inner).into_any_element()
            }
            "agent" => {
                let copy_id = SharedString::from(format!("{scope}-copy"));
                let text = line.text.to_string();
                let copied = self.agent_chat.copied.as_ref().is_some_and(|copied| *copied == copy_id);
                let mut header = div().w_full().flex().items_center().justify_between().child(
                    div().text_size(px(11.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(muted).child("Orca"),
                );
                if index.is_some() {
                    let click_id = copy_id.clone();
                    header = header.child(
                        div()
                            .id(copy_id)
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .text_size(px(11.))
                            .text_color(if copied { pal.added } else { muted })
                            .hover(|style| style.bg(gpui::Rgba { a: 0.1, ..fg }))
                            .child(self.icon(if copied { "check" } else { "copy" }, 14., 12., if copied { pal.added } else { muted }))
                            .child(if copied { "Copied" } else { "Copy" })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    workbench.agent_copy_text(click_id.clone(), text.clone(), window, cx);
                                }),
                            ),
                    );
                }
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(header)
                    .child(self.render_markdown(&line.blocks(), pal, &scope, cx))
                    .into_any_element()
            }
            "edit" => match &line.edit {
                Some(card) => self.render_edit_card(card, fg, muted, code_bg, cx),
                None => div().w_full().text_size(px(11.)).text_color(muted).child(line.text.clone()).into_any_element(),
            },
            "todos" => div()
                .w_full()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(8.))
                .border_1()
                .border_color(gpui::Rgba { a: 0.25, ..muted })
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_size(px(11.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(muted).child("To-dos"))
                .child(self.render_markdown(&line.blocks(), pal, &scope, cx))
                .into_any_element(),
            "tool" | "tool_error" => self.render_expandable_tool_line(&scope, line, fg, muted, code_bg, error_fg, cx),
            "error" => div()
                .w_full()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(8.))
                .border_1()
                .border_color(error_fg)
                .child(div().text_size(px(12.)).line_height(px(17.)).text_color(error_fg).child(line.text.clone()))
                .into_any_element(),
            _ => div().w_full().px(px(2.)).text_size(px(11.)).line_height(px(16.)).text_color(muted).child(line.text.clone()).into_any_element(),
        }
    }

    fn render_expandable_tool_line(
        &self,
        scope: &str,
        line: &ChatLine,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        code_bg: gpui::Rgba,
        error_fg: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let is_err = line.role.as_ref() == "tool_error";
        let color = if is_err { error_fg } else { muted };
        let Some(trace) = &line.tool else {
            return div().w_full().px(px(2.)).text_size(px(11.)).text_color(color).child(format!("› {}", line.text)).into_any_element();
        };
        let key = format!("chat-{}", trace.id);
        let expanded = self.agent_chat.expanded_tools.contains(&key);
        let toggle_key = key.clone();
        let header = div()
            .id(SharedString::from(format!("{scope}-tool-hdr")))
            .w_full()
            .px(px(4.))
            .py(px(2.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .cursor_pointer()
            .hover(|s| s.bg(self.color("list.hoverBackground")))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(self.icon(if expanded { "chevron-down" } else { "chevron-right" }, 12., 11., color))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(11.)).text_color(color).child(line.text.clone())),
            )
            .child(div().flex_none().text_size(px(10.5)).text_color(muted).child(format!("{}ms", trace.duration_ms)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    if !workbench.agent_chat.expanded_tools.remove(&toggle_key) {
                        workbench.agent_chat.expanded_tools.insert(toggle_key.clone());
                    }
                    cx.notify();
                }),
            );

        if !expanded {
            return header.into_any_element();
        }

        let output_snippet: String = trace.output.lines().take(24).collect::<Vec<_>>().join("\n");
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(header)
            .child(
                div()
                    .w_full()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .bg(code_bg)
                    .border_1()
                    .border_color(gpui::Rgba { a: 0.25, ..muted })
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(div().text_size(px(10.5)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(muted).child("Input"))
                    .child(div().text_size(px(11.)).text_color(fg).child(trace.args_pretty.clone()))
                    .child(div().pt(px(2.)).text_size(px(10.5)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(muted).child("Output"))
                    .child(div().text_size(px(11.)).text_color(if is_err { error_fg } else { fg }).child(output_snippet)),
            )
            .into_any_element()
    }

    fn render_slash_suggest(&self, muted: gpui::Rgba, fg: gpui::Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let slash = self.agent_chat.slash.as_ref()?;
        if slash.items.is_empty() {
            return None;
        }
        let selected = slash.selected;
        let rows: Vec<_> = slash
            .items
            .iter()
            .enumerate()
            .map(|(idx, spec)| {
                let active = idx == selected;
                div()
                    .id(("orca-slash-item", idx))
                    .w_full()
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(3.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .cursor_pointer()
                    .when(active, |row| row.bg(self.color("list.activeSelectionBackground")).text_color(self.foreground_or("list.activeSelectionForeground")))
                    .when(!active, |row| row.text_color(fg).hover(|style| style.bg(self.color("list.hoverBackground"))))
                    .child(div().font_weight(gpui::FontWeight::MEDIUM).text_size(px(12.)).child(spec.cmd))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(11.)).text_color(if active { fg } else { muted }).child(spec.description))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            if let Some(s) = workbench.agent_chat.slash.as_mut() {
                                s.selected = idx;
                            }
                            workbench.accept_slash_suggest(window, cx);
                        }),
                    )
                    .into_any_element()
            })
            .collect();

        Some(
            div()
                .id("orca-agent-slash-popup")
                .mx(px(10.))
                .mb(px(4.))
                .py(px(4.))
                .rounded(px(6.))
                .border_1()
                .border_color(self.color("input.border"))
                .bg(self.color("menu.background"))
                .flex()
                .flex_col()
                .child(div().px(px(8.)).pb(px(2.)).text_size(px(11.)).text_color(muted).child("Slash Commands · ↑↓ Tab/Enter"))
                .children(rows)
                .into_any_element(),
        )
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

    fn agent_chat_actions(&self, _window: &mut Window, _cx: &mut Context<Self>) -> gpui::AnyElement {
        div().into_any_element()
    }
}

impl AgentChat {
    pub(super) fn summaries_loaded(&mut self, summaries: Vec<SessionSummary>) {
        self.sessions = summaries;
        if self.selected_center_session.is_none() {
            self.selected_center_session = self.sessions.first().map(|s| s.id);
        }
    }
}

fn reconstruct_lines_from_session(session: &Session) -> Vec<ChatLine> {
    let mut out = Vec::new();
    for msg in &session.messages {
        match msg.role {
            Role::User => {
                let raw = msg.plain_text();
                let clean = raw.split("\n\n# Attached context\n").next().unwrap_or(&raw).trim();
                if !clean.is_empty() && !clean.starts_with("Your last reply") {
                    out.push(ChatLine { role: "you".into(), text: clean.to_owned().into(), ..Default::default() });
                }
            }
            Role::Assistant => {
                let text = reply_for_display(&msg.plain_text(), false);
                if !text.trim().is_empty() {
                    out.push(ChatLine { role: "agent".into(), text: text.into(), ..Default::default() });
                }
            }
            Role::System | Role::Tool => {}
        }
    }
    out
}

/// `@token` under the caret: `(start_of_@, query_after_@, end_of_token)` in char offsets.
fn active_at_token(value: &str, caret: usize) -> Option<(usize, String, usize)> {
    let chars: Vec<char> = value.chars().collect();
    let caret = caret.min(chars.len());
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
    let mut end = caret;
    while end < chars.len() {
        let c = chars[end];
        if !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\')) {
            break;
        }
        end += 1;
    }
    if caret < start || caret > end {
        return None;
    }
    let query: String = chars[start + 1..end].iter().collect();
    Some((start, query, end))
}

fn filter_mention_files(files: &[String], query: &str, limit: usize) -> Vec<String> {
    let q = query.to_ascii_lowercase().replace('\\', "/");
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
            } else if path.rsplit('/').next().is_some_and(|name| name.to_ascii_lowercase().starts_with(&q)) {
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

fn toggle_agent_panel_palette_item() -> PaletteItem {
    PaletteItem {
        id: TOGGLE_AGENT_PANEL_COMMAND.into(),
        title: "Toggle Agent Panel".into(),
        category: Some("Orca".into()),
        description: Some("Show or hide the right-side Orca Agent panel".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn new_agent_task_palette_item() -> PaletteItem {
    PaletteItem {
        id: NEW_AGENT_TASK_COMMAND.into(),
        title: "New Agent Task".into(),
        category: Some("Orca".into()),
        description: Some("Start a fresh foreground Orca Agent session".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn new_background_agent_palette_item() -> PaletteItem {
    PaletteItem {
        id: NEW_BACKGROUND_AGENT_COMMAND.into(),
        title: "New Background Agent".into(),
        category: Some("Orca".into()),
        description: Some("Delegate a parallel task to an isolated Background Agent".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn attach_image_palette_item() -> PaletteItem {
    PaletteItem {
        id: ATTACH_IMAGE_COMMAND.into(),
        title: "Attach Image to Agent".into(),
        category: Some("Orca".into()),
        description: Some("Attach screenshots or images to the Orca Agent composer".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn review_multi_diff_palette_item() -> PaletteItem {
    PaletteItem {
        id: REVIEW_AGENT_DIFF_COMMAND.into(),
        title: "Review Agent Changes in Multi-Diff Editor".into(),
        category: Some("Orca".into()),
        description: Some("Open all pending Orca Agent file edits together in the native Multi-Diff Editor (/diff)".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn cycle_mode_palette_item() -> PaletteItem {
    PaletteItem {
        id: "orr.workbench.action.cycleAgentMode".into(),
        title: "Switch Agent Mode".into(),
        category: Some("Orca".into()),
        description: Some("Cycle between Ask, Agent, Plan, and Debug modes".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn context_usage_palette_item() -> PaletteItem {
    PaletteItem {
        id: agent_chat_usage::SHOW_CONTEXT_USAGE_COMMAND.into(),
        title: "Show Context Usage".into(),
        category: Some("Orca".into()),
        description: Some("How much of the model's context window the agent chat fills, by kind".into()),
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

/// The tools one turn starts with: the built-in set, the memory tools, and every tool an MCP server in the settings offers.
/// MCP servers are started for the turn and stop when its registry is dropped.
async fn agent_tools(root: &std::path::Path, user_home: &std::path::Path, session_id: SessionId) -> ToolRegistry {
    let mut registry = ToolRegistry::mvp();
    agent_memory::register_memory_tools(&mut registry, Some(user_home.to_path_buf()), Some(session_id.to_string()));
    let config = agent_mcp::load_config(root, Some(user_home));
    agent_mcp::connect_all(&config, agent_mcp::CONNECT_TIMEOUT).await.register_into(&mut registry);
    registry
}

/// Thin Agent OS integration: durable host boot + orchestrated submit when `ORR_AGENT_OS` is set.
async fn run_agent_os_ui_turn(
    root: &std::path::Path,
    prompt: &str,
    cancel_rx: watch::Receiver<bool>,
    ui_tx: &futures::channel::mpsc::UnboundedSender<UiUpdate>,
) {
    let _ = ui_tx.unbounded_send(UiUpdate::Notice(
        "Agent OS mode (ORR_AGENT_OS): durable orchestrator + recovery host".into(),
    ));
    let mut cfg = AgentOsConfig::new(root);
    cfg.use_mock_provider = std::env::var_os("ORR_AGENT_OS_MOCK").is_some();
    cfg.record_traces = true;

    let mut host = AgentOsHost::new(cfg);
    if let Err(err) = host.boot().await {
        let _ = ui_tx.unbounded_send(UiUpdate::Error {
            message: format!("Agent OS boot failed: {err}"),
            summaries: Vec::new(),
            session: None,
        });
        return;
    }

    let approvals = host.approvals().ok().cloned();
    let project_id = host.project_id().ok();
    let resolver = if let (Some(approvals), Some(project_id)) = (approvals, project_id) {
        Some(tokio::spawn(async move {
            for _ in 0..400 {
                if let Ok(pending) = approvals.list_pending(&project_id, 20).await {
                    for p in pending {
                        let _ = approvals
                            .resolve(
                                &p.id,
                                agent_approval::ApprovalDecision::ApproveOnce,
                                Some("ide".into()),
                            )
                            .await;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            }
        }))
    } else {
        None
    };

    let plan = vec![
        SubTask {
            id: "research".into(),
            role: AgentRole::Research,
            title: "Understand".into(),
            instruction: format!("Summarize: {prompt}"),
            depends_on: vec![],
            write_paths: vec![],
            model: None,
        },
        SubTask {
            id: "act".into(),
            role: AgentRole::Testing,
            title: "Act".into(),
            instruction: prompt.to_owned(),
            depends_on: vec!["research".into()],
            write_paths: vec![],
            model: None,
        },
    ];

    let result = host
        .submit_user_task(prompt, plan, std::time::Duration::from_secs(90))
        .await;
    if let Some(handle) = resolver {
        handle.abort();
    }

    match result {
        Ok(report) if report.succeeded => {
            if let Some(summary) = report.verified_summary {
                let _ = ui_tx.unbounded_send(UiUpdate::Token(summary));
            }
            let _ = ui_tx.unbounded_send(UiUpdate::Notice(format!(
                "Agent OS completed root={} corr={}",
                report.root_task_id, report.correlation_id
            )));
            let _ = ui_tx.unbounded_send(UiUpdate::Done {
                summaries: Vec::new(),
                session: None,
            });
        }
        Ok(report) => {
            let _ = ui_tx.unbounded_send(UiUpdate::Error {
                message: format!(
                    "Agent OS task did not verify success (cancelled={})",
                    *cancel_rx.borrow()
                ),
                summaries: Vec::new(),
                session: None,
            });
            let _ = report;
        }
        Err(err) => {
            let _ = ui_tx.unbounded_send(UiUpdate::Error {
                message: format!("Agent OS submit failed: {err}"),
                summaries: Vec::new(),
                session: None,
            });
        }
    }
    let _ = host.shutdown().await;
}

#[allow(clippy::too_many_arguments)]
fn run_agent_thread(
    root: PathBuf,
    user_home: PathBuf,
    session_id: SessionId,
    execution_id: ExecutionId,
    background: bool,
    mode: AgentMode,
    prompt: String,
    image_urls: Vec<String>,
    hints: TurnHints,
    changes: ChangeTracker,
    host_bridge: Arc<SnapshotHostBridge>,
    cancel_rx: watch::Receiver<bool>,
    pause_rx: watch::Receiver<bool>,
    ui_tx: futures::channel::mpsc::UnboundedSender<UiUpdate>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).thread_name("orca-agent-rt").build() {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ui_tx.unbounded_send(UiUpdate::Error {
                message: format!("tokio runtime: {error}"),
                summaries: Vec::new(),
                session: None,
            });
            return;
        }
    };

    runtime.block_on(async move {
        // Opt-in Agent OS host path (Phases 1–10 wired). Default remains AgentLoop-only.
        if std::env::var_os("ORR_AGENT_OS").is_some() {
            run_agent_os_ui_turn(&root, &prompt, cancel_rx, &ui_tx).await;
            return;
        }

        let store = ThreadStore::in_workspace(&root);
        let (settings, provider) = match agent_settings::resolve_agent_runtime(&user_home) {
            Ok(runtime) => runtime,
            Err(message) => {
                let summaries = store.list_summaries().await.unwrap_or_default();
                let _ = ui_tx.unbounded_send(UiUpdate::Error { message, summaries, session: None });
                return;
            }
        };

        let mut session = match store.get(&session_id).await {
            Some(existing) => existing,
            None => {
                let mut s = Session::new(mode, settings.model.clone());
                s.id = session_id;
                s.background = background;
                s
            }
        };
        session.mode = mode;
        session.model = settings.model.clone();
        session.background = background;
        session.status = SessionStatus::Running;

        let mut config = LoopConfig::new(&root);
        config.execution_id = execution_id;
        config.mode = mode;
        config.model = settings.model.clone();
        config.max_steps = settings.max_steps;
        config.context_window = settings.effective_context_window();
        config.path_policy = settings.path_policy.clone();
        config.permissions = settings.permissions.clone();
        config.changes = changes.clone();
        config.pause = Some(pause_rx);
        config.host_bridge = Some(host_bridge);
        config.verify_edits = true;
        config.record_traces = true;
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
            Err(_) => (String::new(), prompt.clone()),
        };

        let user_msg = if image_urls.is_empty() {
            Message::text(Role::User, user_prompt)
        } else {
            Message::user_with_images(user_prompt, image_urls)
        };
        session.push(user_msg.clone());
        session.timeline.push(TimelineEntry {
            id: format!("turn-{}", session.timeline.len() + 1),
            kind: TimelineKind::TurnStarted,
            label: format!("Turn started ({})", mode.as_str()),
            detail: prompt.lines().next().unwrap_or("").chars().take(160).collect(),
            duration_ms: None,
            is_error: false,
            timestamp_ms: now_unix_ms(),
        });
        let _ = store.insert(session.clone()).await;
        let _ = ui_tx.unbounded_send(UiUpdate::Timeline(session.timeline.clone()));

        let mut messages = Vec::new();
        if !system.is_empty() {
            messages.push(Message::text(Role::System, system));
        }
        // Replay multi-turn conversation history (excluding any stale prior System messages).
        for msg in &session.messages {
            if msg.role != Role::System {
                messages.push(msg.clone());
            }
        }

        let tools = agent_tools(&root, &user_home, session_id).await;
        let agent = AgentLoop::new(provider, tools, config);
        let (events_tx, mut events_rx) = broadcast::channel(256);

        let timeline_shared = Arc::new(tokio::sync::Mutex::new(session.timeline.clone()));
        let timeline_for_forward = timeline_shared.clone();

        let forward = {
            let ui_tx = ui_tx.clone();
            async move {
                let mut started_args: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
                while let Ok(event) = events_rx.recv().await {
                    match event {
                        AgentEvent::Token { text } => {
                            if ui_tx.unbounded_send(UiUpdate::Token(text)).is_err() {
                                break;
                            }
                        }
                        AgentEvent::ToolStarted { name, id, arguments } => {
                            started_args.insert(id, arguments.clone());
                            let _ = ui_tx.unbounded_send(UiUpdate::ToolStarted { name, arguments });
                        }
                        AgentEvent::ToolFinished { name, id, content, is_error, duration_ms } => {
                            let arguments = started_args.remove(&id).unwrap_or(Value::Null);
                            let summary = summarize_tool_args(&name, &arguments);
                            let label = if summary.is_empty() { name.clone() } else { format!("{name} ({summary})") };
                            let detail = format!(
                                "Input:\n{}\n\nOutput:\n{}",
                                serde_json::to_string_pretty(&arguments).unwrap_or_default(),
                                content.lines().take(25).collect::<Vec<_>>().join("\n")
                            );
                            {
                                let mut tl = timeline_for_forward.lock().await;
                                tl.push(TimelineEntry {
                                    id: id.clone(),
                                    kind: TimelineKind::ToolCall,
                                    label,
                                    detail,
                                    duration_ms: Some(duration_ms),
                                    is_error,
                                    timestamp_ms: now_unix_ms(),
                                });
                                let _ = ui_tx.unbounded_send(UiUpdate::Timeline(tl.clone()));
                            }
                            let _ = ui_tx.unbounded_send(UiUpdate::ToolFinished {
                                id,
                                name,
                                arguments,
                                content,
                                is_error,
                                duration_ms,
                            });
                        }
                        AgentEvent::FileChanged { path, kind, added, removed, diff } => {
                            {
                                let mut tl = timeline_for_forward.lock().await;
                                let edit_id = format!("edit-{}", tl.len() + 1);
                                tl.push(TimelineEntry {
                                    id: edit_id,
                                    kind: TimelineKind::FileEdit,
                                    label: format!("{} {path} (+{added} -{removed})", kind.label()),
                                    detail: diff.lines().take(24).collect::<Vec<_>>().join("\n"),
                                    duration_ms: None,
                                    is_error: false,
                                    timestamp_ms: now_unix_ms(),
                                });
                                let _ = ui_tx.unbounded_send(UiUpdate::Timeline(tl.clone()));
                            }
                            let _ = ui_tx.unbounded_send(UiUpdate::FileChanged { path, kind, added, removed, diff });
                        }
                        AgentEvent::Notice { text } => {
                            let _ = ui_tx.unbounded_send(UiUpdate::Notice(text));
                        }
                        AgentEvent::Todos { items } => {
                            let _ = ui_tx.unbounded_send(UiUpdate::Todos(items));
                        }
                        AgentEvent::ContextUsage { usage } => {
                            let _ = ui_tx.unbounded_send(UiUpdate::Usage(usage));
                        }
                        AgentEvent::StateChanged { execution_id, state, detail } => {
                            let _ = ui_tx.unbounded_send(UiUpdate::StateChanged { execution_id, state, detail });
                        }
                        AgentEvent::Metrics { metrics } => {
                            let _ = ui_tx.unbounded_send(UiUpdate::Metrics(metrics));
                        }
                        AgentEvent::ApprovalRequested { id, name, summary } => {
                            let mut tl = timeline_for_forward.lock().await;
                            tl.push(TimelineEntry {
                                id,
                                kind: TimelineKind::Approval,
                                label: format!("Approval requested: {name}"),
                                detail: summary,
                                duration_ms: None,
                                is_error: false,
                                timestamp_ms: now_unix_ms(),
                            });
                            let _ = ui_tx.unbounded_send(UiUpdate::Timeline(tl.clone()));
                        }
                        AgentEvent::Done { .. } | AgentEvent::Error { .. } => break,
                        AgentEvent::Assistant { .. } => continue,
                    }
                }
            }
        };

        let run = agent.run(messages, cancel_rx, events_tx);
        let (result, _) = tokio::join!(run, forward);
        let mut final_tl = timeline_shared.lock().await.clone();
        match result {
            Ok(outcome) => {
                session.messages = outcome.messages.into_iter().filter(|m| m.role != Role::System).collect();
                session.changed_files = changes.list();
                session.status = if outcome.cancelled { SessionStatus::Cancelled } else { SessionStatus::Completed };
                let done_id = format!("done-{}", final_tl.len() + 1);
                final_tl.push(TimelineEntry {
                    id: done_id,
                    kind: if outcome.cancelled { TimelineKind::Cancelled } else { TimelineKind::Completed },
                    label: if outcome.cancelled { "Cancelled by user".into() } else { format!("Completed in {} step(s)", outcome.steps) },
                    detail: String::new(),
                    duration_ms: None,
                    is_error: false,
                    timestamp_ms: now_unix_ms(),
                });
                session.timeline = final_tl;
                session.recompute_tokens();
                let _ = store.insert(session.clone()).await;
                let summaries = store.list_summaries().await.unwrap_or_default();
                let _ = ui_tx.unbounded_send(UiUpdate::Done { summaries, session: Some(session) });
            }
            Err(error) => {
                let message = error.to_string();
                session.changed_files = changes.list();
                session.status = SessionStatus::Failed;
                let err_id = format!("err-{}", final_tl.len() + 1);
                final_tl.push(TimelineEntry {
                    id: err_id,
                    kind: TimelineKind::Failed,
                    label: "Execution failed".into(),
                    detail: message.clone(),
                    duration_ms: None,
                    is_error: true,
                    timestamp_ms: now_unix_ms(),
                });
                session.timeline = final_tl;
                let _ = store.insert(session.clone()).await;
                let summaries = store.list_summaries().await.unwrap_or_default();
                let _ = ui_tx.unbounded_send(UiUpdate::Error { message, summaries, session: Some(session) });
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
        assert_eq!(new_agent_task_palette_item().id, NEW_AGENT_TASK_COMMAND);
        assert_eq!(new_background_agent_palette_item().id, NEW_BACKGROUND_AGENT_COMMAND);
        assert!(open_agent_palette_item().title.contains("Agent"));
    }

    #[test]
    fn writes_are_edit_cards_and_reads_are_tool_lines() {
        for name in ["edit_file", "search_replace", "reapply", "write_file", "apply_patch", "delete_file"] {
            assert!(is_edit_tool(name), "{name}");
        }
        for name in ["read_file", "list_dir", "grep_search", "codebase_search", "run_terminal_cmd", "todo_write"] {
            assert!(!is_edit_tool(name), "{name}");
        }
    }

    #[test]
    fn tool_calls_written_as_json_are_not_shown_as_text() {
        let reply = "I'll fix the title.\n{\"name\": \"edit_file\", \"arguments\": {\"target_file\": \"a.html\", \"code_edit\": \"x\"}}";
        assert_eq!(reply_for_display(reply, false), "I'll fix the title.");
        assert_eq!(
            reply_for_display("```json\n{\"name\": \"my-app\"}\n```", false),
            "```json\n{\"name\": \"my-app\"}\n```"
        );
    }

    #[test]
    fn mode_cycles_through_debug() {
        assert_eq!(AgentChatMode::Ask.cycle(), AgentChatMode::Agent);
        assert_eq!(AgentChatMode::Agent.cycle(), AgentChatMode::Plan);
        assert_eq!(AgentChatMode::Plan.cycle(), AgentChatMode::Debug);
        assert_eq!(AgentChatMode::Debug.cycle(), AgentChatMode::Ask);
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

    #[test]
    fn slash_commands_filter_cleanly() {
        assert!(SLASH_COMMANDS.iter().any(|s| s.cmd == "/debug"));
        assert!(SLASH_COMMANDS.iter().any(|s| s.cmd == "/bg"));
        assert!(SLASH_COMMANDS.iter().any(|s| s.cmd == "/compact"));
    }
}
