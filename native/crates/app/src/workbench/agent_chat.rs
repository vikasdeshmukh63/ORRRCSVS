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
    ModeSuggestion,
    ContextAssembler, DiagnosticSeverity, ExecutionId, HostDiagnostic, LoopConfig, Message, PauseController,
    PendingApproval, Role, Session, SessionId, SessionStatus, SessionSummary, SnapshotHostBridge, ThreadStore,
    TimelineEntry, TimelineKind, ToolRegistry, TurnHints, UsageMetrics, approval_channel, builtin_presets,
    load_presets, now_unix_ms,
};
use agent_orch::{AgentRole, ModelRouter, SubTask, Supervisor, SupervisorConfig, SupervisorEvent};
use crate::quick_input::{Kind, QuickInput};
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

/// Process-wide foreground-turn latch (Stop / Esc / new-run guards).
pub(super) fn agent_running_latch() -> bool {
    AGENT_RUNNING.load(Ordering::SeqCst)
}

/// Clear the process-wide running latch (Stop must not wait for the worker to finish).
pub(super) fn force_agent_stopped(workbench: &mut Workbench) {
    AGENT_RUNNING.store(false, Ordering::SeqCst);
    workbench.agent_chat.cancel = None;
    workbench.agent_chat.pause = None;
    if workbench.agent_chat.run_state.is_active() {
        workbench.agent_chat.run_state = AgentRunState::Cancelled;
    }
    if workbench.agent_chat.status.as_ref().contains('…')
        || workbench.agent_chat.status.as_ref().ends_with("...")
        || matches!(
            workbench.agent_chat.status.as_ref(),
            "Thinking…" | "Streaming…" | "Running…" | "Orchestrating…" | "Resuming…" | "Inline edit…" | "Inline complete…"
        )
    {
        workbench.agent_chat.status = "Stopped".into();
    }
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

#[derive(Clone, Debug)]
pub(crate) struct SlashSuggestItem {
    pub cmd: String,
    pub description: String,
    pub is_skill: bool,
}

const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/agent", "Switch to autonomous Agent Mode (edits & commands)"),
    ("/ask", "Switch to read-only Ask Mode"),
    ("/plan", "Switch to structured Plan Mode"),
    ("/debug", "Switch to root-cause Debug Mode"),
    ("/port", "Switch to VSRustium/ORRRCSVS Port Maintainer Mode"),
    ("/new", "Start a fresh foreground Agent session"),
    ("/bg", "Delegate prompt to an isolated Background Agent (/bg <task>)"),
    ("/orch", "Plan & run a multi-specialist Supervisor team (/orch <goal>)"),
    ("/skills", "Browse always-on Agent Skills (bundled + awesome-agent-skills)"),
    ("/skill", "Apply a skill to this turn (/skill <id> [task])"),
    ("/import-cursor", "Import Cursor rules, MCP, hooks, permissions, and skills into .orca/"),
    ("/compact", "Summarize older turns to reclaim context window budget"),
    ("/review", "Audit git diff & workspace changes in Ask Mode"),
    ("/diff", "Open all pending agent edits in the native Multi-Diff Editor"),
    ("/fix", "Inspect & fix active workspace diagnostics in Debug Mode"),
    ("/center", "Open the full Agent Command Center tab"),
    ("/history", "Open Agent History & Specialist Library in the left sidebar"),
    ("/clear", "Clear the visible transcript"),
];

const RESERVED_SLASH_CMDS: &[&str] = &[
    "agent", "ask", "plan", "debug", "port", "new", "bg", "orch", "skills", "skill", "import-cursor", "compact",
    "review", "diff", "fix", "center", "history", "clear",
];

#[derive(Clone, Debug, Default)]
pub(crate) struct SlashSuggest {
    pub items: Vec<SlashSuggestItem>,
    pub selected: usize,
    /// Char offsets of the `/…` token under the caret (may be mid-sentence).
    pub token_start: usize,
    pub token_end: usize,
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

/// Pending agent inline completion shown as editor ghost text (B2).
#[derive(Clone, Debug)]
pub(crate) struct PendingInlineGhost {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
    pub text: String,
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
    /// Skill ids queued by `/skill` / `/<id>` for the next agent turn.
    pub pending_skills: Vec<String>,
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
    /// File-changes bar above the composer — collapsed by default so it does not cover the transcript.
    pub changes_expanded: bool,
    /// Compact mode dropdown in the Cursor-like composer footer.
    pub mode_menu_open: bool,
    /// Compact model dropdown in the composer footer (does not open full settings).
    pub model_menu_open: bool,
    /// Scroll for the composer model picker list.
    pub model_menu_scroll: ScrollHandle,
    /// Scroll for the expanded file-changes option list.
    pub changes_scroll: ScrollHandle,
    /// Scroll for the @-mention suggestion list.
    pub mention_scroll: ScrollHandle,
    /// Scroll for the `/` slash command + skills suggestion list.
    pub slash_scroll: ScrollHandle,
    /// A command the loop is waiting to run; answered from the approval card.
    pub pending_approval: Option<PendingApproval>,
    /// Ghost-text preview from Inline Complete (Tab accepts, Escape dismisses).
    pub pending_inline_ghost: Option<PendingInlineGhost>,
    /// Pending pre-submit mode suggestion (user must confirm before the turn starts).
    pub pending_mode_suggest: Option<PendingModeSuggest>,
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
    /// Monotonic foreground turn id — ignore late worker events after Stop / Done.
    pub turn_epoch: u64,
    /// Last UI event from the active turn (watchdog uses this to surface stalls).
    pub last_event_at: Instant,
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
            pending_skills: Vec::new(),
            attachments: Vec::new(),
            plan_ready: false,
            settings: AgentSettingsForm::new(cx),
            scroll: ScrollHandle::new(),
            stick_to_bottom: true,
            orca,
            changes: ChangeTracker::new(),
            change_list: Vec::new(),
            changes_expanded: false,
            mode_menu_open: false,
            model_menu_open: false,
            model_menu_scroll: ScrollHandle::new(),
            changes_scroll: ScrollHandle::new(),
            mention_scroll: ScrollHandle::new(),
            slash_scroll: ScrollHandle::new(),
            pending_approval: None,
            pending_inline_ghost: None,
            pending_mode_suggest: None,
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
            turn_epoch: 0,
            last_event_at: Instant::now(),
        }
    }

    pub fn turn_active(&self) -> bool {
        // Terminal states must hide live "working" chrome even before cancel is cleared.
        if self.run_state.is_terminal() {
            return false;
        }
        // Prefer the cancel handle (Stop can take effect immediately). Also treat the
        // process latch as active so a stuck worker still shows Stop / Esc.
        self.cancel.is_some() || (AGENT_RUNNING.load(Ordering::SeqCst) && self.run_state.is_active())
    }

    pub fn active_agent_count(&self) -> usize {
        let fg = usize::from(self.turn_active());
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
    Port,
}

impl AgentChatMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Agent => "Agent",
            Self::Plan => "Plan",
            Self::Debug => "Debug",
            Self::Port => "Port",
        }
    }

    pub(crate) fn cycle(self) -> Self {
        match self {
            Self::Ask => Self::Agent,
            Self::Agent => Self::Plan,
            Self::Plan => Self::Debug,
            Self::Debug => Self::Port,
            Self::Port => Self::Ask,
        }
    }

    pub(crate) fn from_core(mode: AgentMode) -> Self {
        match mode {
            AgentMode::Ask => Self::Ask,
            AgentMode::Agent => Self::Agent,
            AgentMode::Plan => Self::Plan,
            AgentMode::Debug => Self::Debug,
            AgentMode::Port => Self::Port,
        }
    }

    pub(super) fn to_core(self) -> AgentMode {
        match self {
            Self::Ask => AgentMode::Ask,
            Self::Agent => AgentMode::Agent,
            Self::Plan => AgentMode::Plan,
            Self::Debug => AgentMode::Debug,
            Self::Port => AgentMode::Port,
        }
    }
}

/// Held prompt waiting for the user to accept/reject a mode switch.
#[derive(Clone, Debug)]
pub(crate) struct PendingModeSuggest {
    pub prompt: String,
    pub suggestion: ModeSuggestion,
}

/// Events from a background or foreground agent thread → UI.
pub(super) enum UiUpdate {
    Token(String),
    ToolStarted {
        id: String,
        name: String,
        arguments: Value,
    },
    ModeChanged {
        mode: AgentMode,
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
        // Dev-only: force live providers by default. Turning mock on is still possible via this
        // command, but Settings no longer offers Offline mock as a normal option.
        self.commands.register("orr.workbench.action.toggleAgentMock", |workbench, _, _, cx| {
            workbench.agent_chat.use_mock = !workbench.agent_chat.use_mock;
            workbench.agent_chat.settings.use_mock = workbench.agent_chat.use_mock;
            let home = workbench.agent_user_home(cx);
            let mut settings = agent_core::AgentSettings::load(&home);
            settings.use_mock = workbench.agent_chat.use_mock;
            let _ = settings.save(&home);
            if workbench.agent_chat.use_mock {
                workbench.notify(Notification::new(
                    Severity::Warning,
                    "Offline mock ON — replies are fake. Toggle again or open Agent Settings to go live.",
                ));
            }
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
        super::agent_secrets::load_dotenv();
        if let Some(root) = self.workspace().and_then(|w| w.folders.first().map(|f| f.path.clone())) {
            super::agent_secrets::load_dotenv_from_workspace(&root);
        }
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
            let value = self.agent_chat.input.value.clone();
            let exact = value.trim();
            let token_start = self.agent_chat.slash.as_ref().map(|s| s.token_start).unwrap_or(0);
            let at_line_start = token_start == 0;
            let has_args = exact.contains(char::is_whitespace);
            let is_complete_cmd = SLASH_COMMANDS.iter().any(|(cmd, _)| *cmd == exact)
                || self
                    .agent_chat
                    .slash
                    .as_ref()
                    .is_some_and(|s| s.items.iter().any(|item| item.cmd == exact));
            // Mid-sentence `/…` always accepts the popup first (same as @-mentions).
            // At line start, accept unless the line is already a complete command (optionally with args).
            if !at_line_start || !(is_complete_cmd || has_args) {
                self.accept_slash_suggest(window, cx);
                return;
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
        // Pull mid-sentence `/skill` / `/frontend-design` tokens into pending_skills.
        let (cleaned, inline_skills) = extract_inline_skill_tokens(&prompt);
        for id in inline_skills {
            if !self.agent_chat.pending_skills.iter().any(|s| s == &id) {
                self.agent_chat.pending_skills.push(id);
            }
        }
        let prompt = cleaned.trim().to_owned();
        self.agent_chat.input.set_value(String::new());
        self.agent_chat.mention = None;
        self.agent_chat.slash = None;
        self.agent_chat.mode_menu_open = false;
        self.agent_chat.model_menu_open = false;
        cx.notify();
        let final_prompt = if prompt.is_empty() {
            if self.agent_chat.pending_skills.is_empty() {
                "Inspect the attached image(s).".to_owned()
            } else {
                format!("Follow the armed skill(s): {}", self.agent_chat.pending_skills.join(", "))
            }
        } else {
            prompt
        };
        // Mode assist: if intent disagrees with the current mode, ask before starting.
        let home = self.agent_user_home(cx);
        let settings = agent_core::AgentSettings::load(&home);
        if settings.suggest_mode {
            let current = self.agent_chat.mode.to_core();
            if let Some(suggestion) = agent_core::suggest_mode(&final_prompt, current) {
                self.agent_chat.pending_mode_suggest = Some(PendingModeSuggest {
                    prompt: final_prompt,
                    suggestion,
                });
                self.agent_chat.status = "Confirm mode switch…".into();
                cx.notify();
                return;
            }
        }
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
            "/port" => {
                self.agent_chat.mode = AgentChatMode::Port;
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
            "/orch" => {
                self.agent_chat.input.set_value(String::new());
                self.agent_chat.slash = None;
                cx.notify();
                if rest.is_empty() {
                    let mut input = QuickInput::new(0, Kind::InputBox);
                    input.prompt = Some("Orchestrate specialists".into());
                    input.placeholder = Some("Goal for the multi-agent supervisor…".into());
                    let reply = self.ask_input(input, window, cx);
                    cx.spawn_in(window, async move |workbench, cx| {
                        let Ok(Ok(Value::String(goal))) = reply.await else { return };
                        if goal.trim().is_empty() {
                            return;
                        }
                        let _ = workbench.update_in(cx, |wb, win, cx| wb.start_supervisor_run(goal, win, cx));
                    })
                    .detach();
                } else {
                    self.start_supervisor_run(rest.to_owned(), window, cx);
                }
                true
            }
            "/import-cursor" => {
                self.agent_chat.input.set_value(String::new());
                self.agent_chat.slash = None;
                self.import_cursor_agent_config(window, cx);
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
            "/skills" => {
                self.agent_chat.slash = None;
                self.agent_chat.input.set_value(String::new());
                self.show_skills_directory(cx);
                true
            }
            "/skill" => {
                self.agent_chat.slash = None;
                if rest.is_empty() {
                    self.agent_chat.input.set_value("/skill ".into());
                    self.show_skills_directory(cx);
                    true
                } else {
                    let (skill_id, task) = split_skill_invocation(rest);
                    self.apply_skill_slash(&skill_id, task, window, cx)
                }
            }
            other => {
                let id = other.trim_start_matches('/');
                if id.is_empty() || RESERVED_SLASH_CMDS.iter().any(|cmd| cmd.eq_ignore_ascii_case(id)) {
                    return false;
                }
                if agent_core::SkillLibraries::global().find_any(id).is_some() {
                    self.agent_chat.slash = None;
                    self.apply_skill_slash(id, rest, window, cx)
                } else {
                    false
                }
            }
        }
    }

    fn show_skills_directory(&mut self, cx: &mut Context<Self>) {
        let libs = agent_core::SkillLibraries::global();
        let mut lines = Vec::new();
        lines.push("## Agent Skills (always on)".into());
        lines.push(format!(
            "{} bundled offline · {} from [awesome-agent-skills](https://github.com/heilcheng/awesome-agent-skills).",
            libs.bundled.len(),
            libs.catalog.len()
        ));
        lines.push(String::new());
        lines.push("**Use:** `/skill <id> your task` · or `/frontend-design your task` for bundled ids.".into());
        lines.push("Type `/` then a few letters to search skills in the slash popup.".into());
        lines.push(String::new());
        lines.push("### Bundled".into());
        for skill in libs.bundled.iter().take(28) {
            let short: String = skill.description.chars().take(90).collect();
            lines.push(format!("- `/{}` — {short}", skill.id));
        }
        lines.push(String::new());
        lines.push("### Catalog sample (search with `/skill …`)".into());
        for skill in libs.catalog.iter().take(16) {
            let short: String = skill.description.chars().take(80).collect();
            lines.push(format!("- `/skill {}` — {short}", skill.id));
        }
        self.agent_chat.lines.push(ChatLine {
            role: "agent".into(),
            text: lines.join("\n").into(),
            ..Default::default()
        });
        self.agent_chat.status = format!("Skills ready · {} catalog entries", libs.catalog.len()).into();
        self.scroll_agent_chat_to_bottom();
        cx.notify();
    }

    fn apply_skill_slash(&mut self, skill_id: &str, task: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let id = skill_id.trim().trim_start_matches('/').to_owned();
        if id.is_empty() {
            self.show_skills_directory(cx);
            return true;
        }
        let Some(entry) = agent_core::SkillLibraries::global().find_any(&id) else {
            self.agent_chat.lines.push(ChatLine {
                role: "agent".into(),
                text: format!("Unknown skill `{id}`. Try `/skills` or type `/skill ` and pick from the slash list.").into(),
                ..Default::default()
            });
            self.scroll_agent_chat_to_bottom();
            cx.notify();
            return true;
        };
        let resolved = entry.id.clone();
        if !self.agent_chat.pending_skills.iter().any(|s| s == &resolved) {
            self.agent_chat.pending_skills.push(resolved.clone());
        }
        self.agent_chat.input.set_value(String::new());
        self.agent_chat.status = format!("Skill `{}` armed", resolved).into();
        if task.trim().is_empty() {
            self.agent_chat.lines.push(ChatLine {
                role: "agent".into(),
                text: format!(
                    "Skill **`{}`** is ready for the next message.\n\n{}",
                    resolved,
                    if entry.description.is_empty() {
                        "Describe the task and send.".to_owned()
                    } else {
                        entry.description.clone()
                    }
                )
                .into(),
                ..Default::default()
            });
            self.scroll_agent_chat_to_bottom();
            cx.notify();
            true
        } else {
            self.agent_chat.lines.push(ChatLine {
                role: "agent".into(),
                text: format!("Using skill **`{resolved}`**…").into(),
                ..Default::default()
            });
            self.start_agent_run(task.trim().to_owned(), window, cx);
            true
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
        let Some(spec) = slash.items.get(slash.selected).cloned() else { return };
        let at_line_start = slash.token_start == 0;
        let immediate = matches!(
            spec.cmd.as_str(),
            "/new" | "/compact" | "/review" | "/diff" | "/fix" | "/center" | "/history" | "/clear" | "/skills"
        );
        if immediate && at_line_start {
            let cmd = spec.cmd.clone();
            self.agent_chat.slash = None;
            let _ = self.try_handle_slash_command(&cmd, window, cx);
            return;
        }
        let start = slash.token_start;
        let end = slash.token_end.min(self.agent_chat.input.len());
        if spec.is_skill {
            let id = spec
                .cmd
                .trim_start_matches("/skill ")
                .trim_start_matches('/')
                .trim()
                .to_owned();
            if id.is_empty() {
                self.agent_chat.slash = None;
                cx.notify();
                return;
            }
            if !self.agent_chat.pending_skills.iter().any(|s| s == &id) {
                self.agent_chat.pending_skills.push(id.clone());
            }
            // Cursor-style: keep a highlighted `/skill-id` token in the composer.
            let insert = if RESERVED_SLASH_CMDS.iter().any(|cmd| cmd.eq_ignore_ascii_case(&id)) {
                format!("/skill {id} ")
            } else {
                format!("/{id} ")
            };
            self.edit_agent_chat_input(
                |input| {
                    input.insert(Some(start..end), &insert);
                },
                window,
                cx,
            );
            self.agent_chat.slash = None;
            self.agent_chat.status = format!("Skill `/{id}` selected").into();
            cx.notify();
            return;
        }
        let insert = format!("{} ", spec.cmd);
        self.edit_agent_chat_input(
            |input| {
                if at_line_start && end >= input.len() {
                    input.set_value(insert);
                } else {
                    input.insert(Some(start..end), &insert);
                }
            },
            window,
            cx,
        );
        self.agent_chat.slash = None;
        cx.notify();
    }

    fn refresh_slash_suggest(&mut self) {
        let value = self.agent_chat.input.value.clone();
        let caret = self.agent_chat.input.selection.1.min(value.chars().count());
        let Some((token_start, query, token_end)) = active_slash_token(&value, caret) else {
            self.agent_chat.slash = None;
            return;
        };

        let q_full = format!("/{}", query).to_ascii_lowercase();
        let skill_filter_mode = query.eq_ignore_ascii_case("skill")
            || query.to_ascii_lowercase().starts_with("skill ");
        let filter = if skill_filter_mode {
            query["skill".len()..].trim().to_ascii_lowercase()
        } else {
            query.to_ascii_lowercase()
        };
        let mut items: Vec<SlashSuggestItem> = Vec::new();

        if !skill_filter_mode {
            for &(cmd, description) in SLASH_COMMANDS {
                if cmd.to_ascii_lowercase().starts_with(&q_full)
                    || description.to_ascii_lowercase().contains(filter.as_str())
                    || cmd.trim_start_matches('/').to_ascii_lowercase().starts_with(&filter)
                {
                    items.push(SlashSuggestItem {
                        cmd: cmd.to_owned(),
                        description: description.to_owned(),
                        is_skill: false,
                    });
                }
            }
        } else if filter.is_empty() {
            items.push(SlashSuggestItem {
                cmd: "/skill".into(),
                description: "Apply a skill · type an id to filter".into(),
                is_skill: false,
            });
            items.push(SlashSuggestItem {
                cmd: "/skills".into(),
                description: "Browse always-on Agent Skills".into(),
                is_skill: false,
            });
        }

        for (cmd, description, _source) in agent_core::SkillLibraries::global().slash_suggestions(&filter, 40) {
            // Keep Cursor-style `/<id>` tokens (slash_suggestions already avoids reserved collisions).
            if items.iter().any(|item| item.cmd == cmd) {
                continue;
            }
            items.push(SlashSuggestItem {
                cmd,
                description,
                is_skill: true,
            });
        }

        if items.is_empty() {
            self.agent_chat.slash = None;
        } else {
            let prev = self.agent_chat.slash.as_ref().map(|s| s.selected).unwrap_or(0);
            self.agent_chat.slash = Some(SlashSuggest {
                selected: prev.min(items.len().saturating_sub(1)),
                items,
                token_start,
                token_end,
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
        self.agent_chat.mode_menu_open = false;
        self.agent_chat.model_menu_open = false;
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
        // Recover from a stuck running latch (worker died without Done/Error).
        if self.agent_chat.cancel.is_none() {
            AGENT_RUNNING.store(false, Ordering::SeqCst);
        }
        if AGENT_RUNNING.swap(true, Ordering::SeqCst) {
            self.notify(Notification::new(Severity::Info, "A foreground agent turn is already running. Use /bg <task> to delegate in parallel."));
            return;
        }

        let display = prompt.clone();
        let mut send_prompt = prompt;
        let mut hints = self.collect_turn_hints(&mut send_prompt, true);
        hints.active_skills = std::mem::take(&mut self.agent_chat.pending_skills);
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
        self.agent_chat.turn_epoch = self.agent_chat.turn_epoch.wrapping_add(1);
        let turn_epoch = self.agent_chat.turn_epoch;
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
        self.agent_chat.last_event_at = Instant::now();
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

        if thread::Builder::new()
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
            .is_err()
        {
            AGENT_RUNNING.store(false, Ordering::SeqCst);
            self.agent_chat.cancel = None;
            self.agent_chat.pause = None;
            self.agent_chat.run_state = AgentRunState::Failed;
            self.agent_chat.status = "Failed to start".into();
            self.notify_error("Could not start the agent worker thread.");
            cx.notify();
            return;
        }

        // Surface stalls: if the worker goes quiet while the turn is still active, tell the user.
        cx.spawn_in(window, async move |workbench, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(8)).await;
                let cont = workbench.update(cx, |workbench, cx| {
                    if workbench.agent_chat.turn_epoch != turn_epoch || !workbench.agent_chat.turn_active() {
                        return false;
                    }
                    let idle = workbench.agent_chat.last_event_at.elapsed();
                    if idle >= Duration::from_secs(90) {
                        let secs = idle.as_secs();
                        workbench.agent_chat.status = format!("No update for {secs}s — agent may be stuck. Esc to stop.").into();
                        // One stall banner only (replace prior stall text via push_turn_end_once).
                        workbench.push_turn_end_once(
                            "Still waiting on the model/tools with no update. Press Esc to stop, or keep waiting.",
                        );
                        cx.notify();
                    } else if idle >= Duration::from_secs(25) {
                        workbench.agent_chat.status = format!("Still working… ({}s quiet)", idle.as_secs()).into();
                        cx.notify();
                    }
                    true
                });
                if !cont.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();

        cx.spawn_in(window, async move |workbench, cx| {
            let mut ui_rx = ui_rx;
            while let Some(update) = ui_rx.next().await {
                let _ = workbench.update_in(cx, |workbench, window, cx| {
                    // Drop stale events from a stopped or superseded turn.
                    if workbench.agent_chat.turn_epoch != turn_epoch {
                        return;
                    }
                    workbench.agent_chat.last_event_at = Instant::now();
                    let turn_live = workbench.agent_chat.cancel.is_some()
                        || matches!(
                            &update,
                            UiUpdate::Done { .. } | UiUpdate::Error { .. }
                        );
                    if !turn_live {
                        return;
                    }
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
                        UiUpdate::ToolStarted { id, name, arguments, .. } => {
                            workbench.flush_streaming_assistant();
                            workbench.sync_agent_host_bridge();
                            let summary = summarize_tool_args(&name, &arguments);
                            workbench.agent_chat.status = if summary.is_empty() {
                                format!("Running {name}…").into()
                            } else {
                                format!("Running {name} ({summary})…").into()
                            };
                            workbench.agent_chat.orca.on_tool_started(&name, &summary);
                            if !is_edit_tool(&name) {
                                let label = if summary.is_empty() {
                                    format!("{name} · running…")
                                } else {
                                    format!("{name} · {summary} · running…")
                                };
                                let args_pretty = serde_json::to_string_pretty(&arguments).unwrap_or_default();
                                // Update in place if a running card for this id already exists.
                                let mut updated = false;
                                for line in workbench.agent_chat.lines.iter_mut().rev() {
                                    if line.tool.as_ref().is_some_and(|t| t.id.as_ref() == id) {
                                        line.role = "tool_running".into();
                                        line.text = label.clone().into();
                                        line.tool = Some(ToolTrace {
                                            id: id.clone().into(),
                                            args_pretty: args_pretty.clone().into(),
                                            output: "…".into(),
                                            duration_ms: 0,
                                        });
                                        updated = true;
                                        break;
                                    }
                                }
                                if !updated {
                                    workbench.agent_chat.lines.push(ChatLine {
                                        role: "tool_running".into(),
                                        text: label.into(),
                                        tool: Some(ToolTrace {
                                            id: id.into(),
                                            args_pretty: args_pretty.into(),
                                            output: "…".into(),
                                            duration_ms: 0,
                                        }),
                                        ..Default::default()
                                    });
                                }
                                workbench.scroll_agent_chat_to_bottom();
                            }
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
                                let mut updated = false;
                                for line in workbench.agent_chat.lines.iter_mut().rev() {
                                    if line.tool.as_ref().is_some_and(|t| t.id.as_ref() == id) {
                                        line.role = role.into();
                                        line.text = label.clone().into();
                                        line.tool = Some(ToolTrace {
                                            id: id.clone().into(),
                                            args_pretty: args_pretty.clone().into(),
                                            output: content.clone().into(),
                                            duration_ms,
                                        });
                                        updated = true;
                                        break;
                                    }
                                }
                                if !updated {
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
                            } else {
                                // Drop any running placeholder for quiet edit tools.
                                workbench.agent_chat.lines.retain(|line| {
                                    !(line.role.as_ref() == "tool_running"
                                        && line.tool.as_ref().is_some_and(|t| t.id.as_ref() == id))
                                });
                            }
                            workbench.agent_chat.status = "Thinking…".into();
                            workbench.scroll_agent_chat_to_bottom();
                        }
                        UiUpdate::ModeChanged { mode } => {
                            workbench.agent_chat.mode = AgentChatMode::from_core(mode);
                            workbench.agent_chat.orca.set_role(workbench.agent_chat.mode.label());
                        }
                        UiUpdate::FileChanged { path, kind, added, removed, diff } => {
                            workbench.flush_streaming_assistant();
                            workbench.agent_chat.orca.on_file_changed(&path);
                            let card = EditCard { path: path.clone().into(), kind, added, removed, diff: diff.into() };
                            workbench.agent_chat.lines.push(ChatLine { role: "edit".into(), text: path.clone().into(), edit: Some(card), ..Default::default() });
                            workbench.agent_refresh_changes();
                            workbench.scroll_agent_chat_to_bottom();
                            if matches!(kind, ChangeKind::Created | ChangeKind::Modified) {
                                workbench.agent_format_after_write(&path, window, cx);
                            }
                        }
                        UiUpdate::Usage(usage) => {
                            workbench.agent_chat.usage = Some(usage);
                        }
                        UiUpdate::StateChanged { execution_id, state, detail } => {
                            workbench.agent_chat.execution_id = Some(execution_id);
                            workbench.agent_chat.run_state = state;
                            let detail_ref = detail.as_deref().filter(|s| !s.is_empty());
                            if state.is_terminal() {
                                // Hide live chrome immediately; Done/Error will add the transcript banner.
                                workbench.agent_chat.status = match state {
                                    AgentRunState::Cancelled => "Stopped".into(),
                                    AgentRunState::Failed => "Failed".into(),
                                    _ => "Done".into(),
                                };
                            } else if let Some(d) = detail_ref {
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
                            let stop_like = text.to_ascii_lowercase().contains("step budget")
                                || text.to_ascii_lowercase().contains("progress is kept")
                                || text.to_ascii_lowercase().contains("send another message");
                            if stop_like {
                                workbench.push_turn_end_once(text);
                            } else {
                                let text: SharedString = text.into();
                                if !workbench.agent_chat.lines.iter().any(|line| {
                                    matches!(line.role.as_ref(), "system" | "turn_end") && line.text == text
                                }) {
                                    workbench.agent_chat.lines.push(ChatLine { role: "system".into(), text, ..Default::default() });
                                }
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
                            let steps = session
                                .as_ref()
                                .and_then(|sess| {
                                    sess.timeline.iter().rev().find_map(|entry| {
                                        if entry.kind == TimelineKind::Completed {
                                            Some(entry.label.clone())
                                        } else {
                                            None
                                        }
                                    })
                                })
                                .unwrap_or_else(|| "Completed".into());
                            if already_stopped {
                                workbench.agent_chat.status = "Stopped".into();
                                workbench.agent_chat.run_state = AgentRunState::Cancelled;
                                workbench.push_turn_end_once("Turn stopped. Send another message to continue.");
                            } else {
                                workbench.agent_chat.status = "Done".into();
                                workbench.agent_chat.run_state = AgentRunState::Completed;
                                workbench.agent_chat.orca.on_completed();
                                let orca_gen = workbench.agent_chat.orca.generation();
                                workbench.schedule_orca_settle(orca_gen, std::time::Duration::from_millis(2800), cx);
                                // Always show/replace an end banner so silent completes are obvious.
                                workbench.push_turn_end_once(format!(
                                    "{steps}. The agent is idle — send another message to continue."
                                ));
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
                            workbench.agent_chat.lines.push(ChatLine { role: "error".into(), text: message.clone().into(), ..Default::default() });
                            workbench.push_turn_end_once(format!("Turn failed: {message}"));
                            workbench.agent_chat.status = "Failed".into();
                            workbench.agent_chat.run_state = AgentRunState::Failed;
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
                if workbench.agent_chat.turn_epoch != turn_epoch {
                    return;
                }
                // Worker channel closed without a settled Done/Error — force a clean terminal UI.
                if workbench.agent_chat.cancel.is_some() || AGENT_RUNNING.load(Ordering::SeqCst) || workbench.agent_chat.run_state.is_active() {
                    workbench.flush_streaming_assistant();
                    let cancelled = workbench.agent_chat.run_state == AgentRunState::Cancelled
                        || workbench.agent_chat.status.as_ref() == "Stopped"
                        || workbench.agent_chat.status.as_ref() == "Stopping…";
                    if cancelled {
                        workbench.agent_chat.status = "Stopped".into();
                        workbench.agent_chat.run_state = AgentRunState::Cancelled;
                        workbench.agent_chat.orca.force_idle();
                        workbench.push_turn_end_once("Turn stopped unexpectedly. Send another message to continue.");
                    } else if workbench.agent_chat.run_state == AgentRunState::Failed {
                        workbench.agent_chat.status = "Failed".into();
                        workbench.push_turn_end_once("Turn ended after a failure. See the error above, then retry.");
                    } else {
                        workbench.agent_chat.status = "Done".into();
                        workbench.agent_chat.run_state = AgentRunState::Completed;
                        workbench.agent_chat.orca.on_completed();
                        let orca_gen = workbench.agent_chat.orca.generation();
                        workbench.schedule_orca_settle(orca_gen, Duration::from_millis(1800), cx);
                        workbench.push_turn_end_once(
                            "Agent turn ended with no final reply. Progress is kept — send another message to continue.",
                        );
                    }
                    workbench.finish_agent_turn();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// One live Orca + status for the in-progress turn (not repeated on past replies).
    fn render_orca_live_status(&self, muted: gpui::Rgba, _cx: &mut Context<Self>) -> gpui::AnyElement {
        let reduced_motion = self.is_motion_reduced();
        let pal = self.md_palette();
        let phase = self.agent_chat.run_state.label();
        let detail = if !self.agent_chat.status.is_empty() {
            self.agent_chat.status.clone()
        } else {
            SharedString::from(self.agent_chat.orca.state().status_label())
        };
        let tip = match self.agent_chat.run_state {
            AgentRunState::Thinking => "Reading your request and planning the next step…",
            AgentRunState::Planning => "Building a plan before making changes…",
            AgentRunState::RunningTools | AgentRunState::Executing => "Calling tools (read/edit/terminal) — this can take a moment…",
            AgentRunState::WaitingForApproval => "Waiting for you to approve a sensitive action…",
            AgentRunState::Reviewing => "Checking edits against the workspace…",
            AgentRunState::Paused => "Paused — press Resume to continue.",
            _ => "Working on your task… Esc stops the turn.",
        };
        // Compact live row: one line of status, no card chrome (tips stay in the detail truncate).
        let _ = tip;
        div()
            .id("orca-live-status")
            .w_full()
            .py(px(4.))
            .flex()
            .items_center()
            .gap(px(8.))
            .child(render_orca_character(&self.agent_chat.orca, OrcaSize::Compact, false, reduced_motion, false))
            .child(div().size(px(5.)).rounded_full().bg(pal.status_accent))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap(px(6.))
                    .child(div().flex_none().text_size(px(12.)).font_weight(gpui::FontWeight::MEDIUM).text_color(pal.fg).child(phase))
                    .child(div().min_w_0().truncate().text_size(px(11.)).text_color(muted).child(detail)),
            )
            .child(div().flex_none().text_size(px(10.5)).text_color(muted).child("Esc"))
            .into_any_element()
    }

    /// Plans with the Research/Planner roles then runs leased specialist subtasks (`/orch`).
    pub(super) fn start_supervisor_run(&mut self, goal: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a workspace folder before orchestrating specialists.");
            return;
        };
        let user_home = self.agent_user_home(cx);
        let (settings, provider) = match agent_settings::resolve_agent_runtime(&user_home) {
            Ok(rt) => rt,
            Err(message) => {
                self.notify_error(&message);
                self.open_agent_settings(window, cx);
                return;
            }
        };

        let title: String = goal.lines().next().unwrap_or("Orchestration").trim().chars().take(68).collect();
        self.agent_chat.lines.push(ChatLine {
            role: "you".into(),
            text: format!("/orch {goal}").into(),
            ..Default::default()
        });
        self.agent_chat.lines.push(ChatLine {
            role: "system".into(),
            text: format!("Supervisor planning specialists for: {title}").into(),
            ..Default::default()
        });
        if self.agent_chat.cancel.is_none() {
            AGENT_RUNNING.store(false, Ordering::SeqCst);
        }
        if AGENT_RUNNING.swap(true, Ordering::SeqCst) {
            self.notify(Notification::new(Severity::Info, "An agent turn is already running."));
            return;
        }
        self.agent_chat.turn_epoch = self.agent_chat.turn_epoch.wrapping_add(1);
        let turn_epoch = self.agent_chat.turn_epoch;
        self.agent_chat.status = "Orchestrating…".into();
        self.agent_chat.run_state = AgentRunState::Planning;
        self.notify(Notification::new(Severity::Info, format!("Supervisor started: {title}")));
        cx.notify();

        let (ui_tx, mut ui_rx) = futures::channel::mpsc::unbounded::<Result<String, String>>();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.agent_chat.cancel = Some(cancel_tx);

        let root_run = root.clone();
        let home_run = user_home.clone();
        if thread::Builder::new()
            .name("orca-supervisor".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build() {
                    Ok(rt) => rt,
                    Err(error) => {
                        let _ = ui_tx.unbounded_send(Err(error.to_string()));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let router = ModelRouter::from_settings(&settings, provider);
                    let mut config = SupervisorConfig::new(&root_run);
                    config.max_parallel = 3;
                    config.record_traces = true;
                    let home_for_tools = home_run.clone();
                    let root_for_tools = root_run.clone();
                    let supervisor = Supervisor::new(router, config).with_tools(Arc::new(move || {
                        let mut registry = ToolRegistry::mvp();
                        agent_memory::register_memory_tools(&mut registry, Some(home_for_tools.clone()), None);
                        let yep_key = super::agent_secrets::get("yepapi")
                            .or_else(|| std::env::var("YEP_API_KEY").ok().filter(|v| !v.is_empty()));
                        // Sync bridge: optional providers must not fail supervisor startup.
                        if let Ok(rt) = tokio::runtime::Handle::try_current() {
                            let root = root_for_tools.clone();
                            let _ = tokio::task::block_in_place(|| {
                                rt.block_on(agent_provider_yepapi::register_yepapi_into(&mut registry, &root, yep_key))
                            });
                        }
                        registry
                    }));
                    let mut events = supervisor.subscribe();
                    let ui = ui_tx.clone();
                    tokio::spawn(async move {
                        while let Ok(event) = events.recv().await {
                            let line = match event {
                                SupervisorEvent::Started { tasks } => format!("Plan ready: {tasks} specialist tasks"),
                                SupervisorEvent::TaskWaiting { id, path, held_by } => {
                                    format!("`{id}` waiting on `{path}` (held by `{held_by}`)")
                                }
                                SupervisorEvent::TaskStarted { id, role } => format!("Started `{id}` ({})", role.id()),
                                SupervisorEvent::TaskFinished(report) => format!(
                                    "Finished `{}` [{}]: {}",
                                    report.id,
                                    report.status.label(),
                                    report.output.chars().take(240).collect::<String>()
                                ),
                                SupervisorEvent::Finished { succeeded } => {
                                    if succeeded {
                                        "Supervisor finished successfully".into()
                                    } else {
                                        "Supervisor finished with failures".into()
                                    }
                                }
                            };
                            if ui.unbounded_send(Ok(line)).is_err() {
                                break;
                            }
                        }
                    });
                    match supervisor.run_goal(&goal, cancel_rx).await {
                        Ok(report) => {
                            let summary = report
                                .tasks
                                .iter()
                                .map(|t| format!("- {} [{}] {}", t.id, t.status.label(), t.title))
                                .collect::<Vec<_>>()
                                .join("\n");
                            let _ = ui_tx.unbounded_send(Ok(format!(
                                "Supervisor report ({} tasks):\n{summary}",
                                report.tasks.len()
                            )));
                        }
                        Err(error) => {
                            let _ = ui_tx.unbounded_send(Err(error.to_string()));
                        }
                    }
                });
            })
            .is_err()
        {
            AGENT_RUNNING.store(false, Ordering::SeqCst);
            self.agent_chat.cancel = None;
            self.agent_chat.run_state = AgentRunState::Failed;
            self.agent_chat.status = "Failed to start".into();
            self.notify_error("Could not start the supervisor worker thread.");
            cx.notify();
            return;
        }

        cx.spawn_in(window, async move |workbench, cx| {
            while let Some(update) = ui_rx.next().await {
                let _ = workbench.update(cx, |workbench, cx| {
                    if workbench.agent_chat.turn_epoch != turn_epoch {
                        return;
                    }
                    match update {
                        Ok(text) => {
                            workbench.agent_chat.lines.push(ChatLine {
                                role: "agent".into(),
                                text: text.into(),
                                ..Default::default()
                            });
                            if workbench.agent_chat.cancel.is_some() {
                                workbench.agent_chat.status = "Orchestrating…".into();
                                workbench.agent_chat.run_state = AgentRunState::RunningTools;
                            }
                        }
                        Err(error) => {
                            workbench.agent_chat.lines.push(ChatLine {
                                role: "error".into(),
                                text: error.into(),
                                ..Default::default()
                            });
                            workbench.agent_chat.status = "Failed".into();
                            workbench.agent_chat.run_state = AgentRunState::Failed;
                            workbench.finish_agent_turn();
                        }
                    }
                    workbench.scroll_agent_chat_to_bottom();
                    cx.notify();
                });
            }
            let _ = workbench.update(cx, |workbench, cx| {
                if workbench.agent_chat.turn_epoch != turn_epoch {
                    return;
                }
                if workbench.agent_chat.run_state != AgentRunState::Failed
                    && workbench.agent_chat.run_state != AgentRunState::Cancelled
                {
                    workbench.agent_chat.status = "Done".into();
                    workbench.agent_chat.run_state = AgentRunState::Completed;
                }
                workbench.finish_agent_turn();
                cx.notify();
            });
        })
        .detach();
    }

    /// Copy Cursor user/project agent config into `.orca/` (rules, MCP, hooks).
    pub(super) fn import_cursor_agent_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a workspace folder before importing Cursor config.");
            return;
        };
        let user_home = self.agent_user_home(cx);
        match import_from_cursor(&root, &user_home) {
            Ok(report) => {
                self.agent_chat.lines.push(ChatLine {
                    role: "system".into(),
                    text: report.clone().into(),
                    ..Default::default()
                });
                self.notify(Notification::new(Severity::Info, "Imported Cursor agent config into .orca/"));
                self.open_agent_settings(window, cx);
            }
            Err(error) => self.notify_error(&error),
        }
        cx.notify();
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
            self.agent_chat.orca.force_idle();
        } else if self.agent_chat.run_state.is_active() {
            self.agent_chat.run_state = AgentRunState::Completed;
        }
        if let Some(pending) = self.agent_chat.pending_approval.take() {
            pending.resolve(agent_core::Decision::Deny);
        }
        // Never leave spinning tool cards after the turn ends.
        for line in self.agent_chat.lines.iter_mut() {
            if line.role.as_ref() == "tool_running" {
                line.role = "tool_error".into();
                let base = line.text.to_string();
                let base = base.trim_end_matches(" · running…").trim_end_matches(" running…");
                line.text = format!("{base} · interrupted").into();
                if let Some(tool) = line.tool.as_mut() {
                    if tool.output.as_ref() == "…" || tool.output.is_empty() {
                        tool.output = "Tool did not finish before the turn ended.".into();
                    }
                }
            }
        }
        // Never leave a mid-tool "Running…" status after the turn ends.
        let status = self.agent_chat.status.as_ref();
        if status.contains('…')
            || status.ends_with("...")
            || status.starts_with("Running ")
            || status.starts_with("Still working")
            || status.starts_with("No update for")
            || matches!(status, "Thinking…" | "Streaming…" | "Orchestrating…" | "Resuming…" | "Waiting for your approval…")
        {
            self.agent_chat.status = match self.agent_chat.run_state {
                AgentRunState::Cancelled => "Stopped".into(),
                AgentRunState::Failed => "Failed".into(),
                _ => "Done".into(),
            };
        }
        self.agent_refresh_changes();
    }

    /// Prominent end-of-turn banner (deduped) so silent stops are visible in the transcript.
    fn push_turn_end_once(&mut self, text: impl Into<String>) {
        let text = text.into();
        if self.agent_chat.lines.iter().any(|line| line.role.as_ref() == "turn_end" && line.text.as_ref() == text) {
            return;
        }
        // Prefer one end banner: replace a previous soft/stall notice if present.
        if let Some(line) = self.agent_chat.lines.iter_mut().rev().find(|line| line.role.as_ref() == "turn_end") {
            line.text = text.into();
            return;
        }
        self.agent_chat.lines.push(ChatLine { role: "turn_end".into(), text: text.into(), ..Default::default() });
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

    /// Clear stick-to-bottom when the user scrolls away; re-enable near the bottom.
    fn agent_chat_note_user_scroll(&mut self) {
        let max_y = f32::from(self.agent_chat.scroll.max_offset().y);
        let top = -f32::from(self.agent_chat.scroll.offset().y);
        self.agent_chat.stick_to_bottom = max_y <= 8.0 || (max_y - top) <= 48.0;
    }

    fn render_agent_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.agent_chat.settings.open {
            return self.render_agent_settings_panel(window, cx);
        }

        let pal = self.md_palette();
        let (muted, fg) = (pal.muted, pal.fg);
        let side = self.color("sideBar.background");
        let bubble = self.color("editor.background");
        let error_fg = self.color("errorForeground");
        let border = self.color("panel.border");
        let running = self.agent_chat.turn_active();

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
                transcript.push(self.render_orca_live_status(muted, cx));
            }
        }

        let focused = self.agent_chat.input_focus.is_focused(window);
        let look = InputLook {
            password: false,
            placeholder: Some(
                if running {
                    "Agent is working… Esc to stop"
                } else {
                    "Message Orca — / skills, @ files"
                }
                .into(),
            ),
            focused,
        };
        let attachment_row = self.render_attachment_chips(fg, muted, border, cx);
        // Multiline + soft-wrap composer: grow with hard newlines and wrapped rows (Shift+Enter for newline).
        let hard_lines = self.agent_chat.input.value.lines().count().max(1);
        let soft_estimate = self
            .agent_chat
            .input
            .value
            .lines()
            .map(|line| (line.chars().count() / 34).max(1))
            .sum::<usize>()
            .max(1);
        let painted = self.agent_chat.input_view.visual_line_count();
        let composer_lines = painted.max(soft_estimate).max(hard_lines).clamp(2, 12);
        let composer_text_h = px(19. * composer_lines as f32 + 4.);
        let input_row = div()
            .w_full()
            .min_h(composer_text_h + px(6.))
            .px(px(10.))
            .pt(px(8.))
            .pb(px(2.))
            .flex()
            .items_start()
            .cursor_text()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(composer_text_h)
                    .flex()
                    .child(self.input_text(InputId::AgentChat, look, cx)),
            );
        let toolbar = self.render_agent_toolbar(&pal, error_fg, running, cx);
        let mode_menu = self.render_agent_mode_menu(fg, muted, border, cx);
        let model_menu = self.render_agent_model_menu(fg, muted, border, cx);
        let status_chip = if running {
            let phase = self.agent_chat.run_state.label();
            Some(
                div()
                    .w_full()
                    .px(px(10.))
                    .pt(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().size(px(5.)).rounded_full().bg(pal.status_accent))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(pal.status_accent)
                            .child(phase),
                    )
                    .child(div().flex_1().min_w_0().truncate().text_size(px(11.)).text_color(muted).child(self.agent_chat.status.clone()))
                    .child(div().flex_none().text_size(px(10.5)).text_color(muted).child("Esc"))
                    .into_any_element(),
            )
        } else if !self.agent_chat.status.is_empty()
            && matches!(self.agent_chat.status.as_ref(), "Done" | "Stopped" | "Failed")
        {
            Some(
                div()
                    .w_full()
                    .px(px(10.))
                    .pt(px(4.))
                    .text_size(px(11.))
                    .text_color(muted)
                    .child(self.agent_chat.status.clone())
                    .into_any_element(),
            )
        } else {
            None
        };
        // Docked composer: hairline top seam, no floating card inset.
        let composer_card = div()
            .id("orca-agent-composer")
            .w_full()
            .border_t_1()
            .border_color(if focused {
                self.color("focusBorder")
            } else {
                gpui::Rgba { a: 0.55, ..border }
            })
            .bg(self.color("input.background"))
            .flex()
            .flex_col()
            .children(status_chip)
            .children(attachment_row)
            .child(input_row)
            .child(toolbar);
        let composer = div()
            .id("orca-agent-composer-shell")
            .flex_none()
            .w_full()
            .bg(side)
            .flex()
            .flex_col()
            .gap(px(0.))
            .children(mode_menu)
            .children(model_menu)
            .child(composer_card);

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
            .gap(px(6.))
            .px(px(10.))
            .pt(px(8.))
            .pb(px(6.))
            .children(transcript);
        let transcript_scroll = self
            .scrollable("orca-agent-transcript-scroll", Some(&scroll), transcript_body, cx)
            .flex_1()
            .min_h_0()
            .w_full()
            .on_scroll_wheel(cx.listener(|workbench, _: &gpui::ScrollWheelEvent, _, cx| {
                workbench.agent_chat_note_user_scroll();
                cx.notify();
            }));

        let mode_suggest = self.render_agent_mode_suggest(fg, muted, pal.code_bg, cx);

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
            .children(mode_suggest)
            .children(approval)
            .children(changes_bar)
            .child(composer)
            .into_any_element()
    }

    fn render_agent_session_bar(&self, fg: gpui::Rgba, muted: gpui::Rgba, border: gpui::Rgba, cx: &mut Context<Self>) -> gpui::AnyElement {
        let bg_running = self.agent_chat.background_tasks.iter().filter(|t| t.status.is_active()).count();
        let running_turn = self.agent_chat.turn_active();
        let reduced_motion = self.is_motion_reduced() || running_turn;
        let model_label = {
            let m = self.agent_chat.settings.model.value.trim();
            if m.is_empty() {
                self.agent_chat.settings.provider.label().to_owned()
            } else {
                m.to_owned()
            }
        };
        let title = if self.agent_chat.session_title.trim().is_empty() {
            "Agent".to_owned()
        } else {
            self.agent_chat.session_title.to_string()
        };
        let subtitle = if running_turn {
            if self.agent_chat.status.is_empty() {
                format!("{} · {}", self.agent_chat.mode.label(), model_label)
            } else {
                format!("{} · {}", self.agent_chat.mode.label(), self.agent_chat.status)
            }
        } else {
            format!("{} · {}", self.agent_chat.mode.label(), model_label)
        };

        let mut right = div().flex().items_center().gap(px(2.));
        if bg_running > 0 {
            right = right.child(
                div()
                    .id("orca-agent-bg-pill")
                    .px(px(7.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .bg(self.color("badge.background"))
                    .text_size(px(10.))
                    .text_color(self.color("badge.foreground"))
                    .cursor_pointer()
                    .tooltip(self.title_tooltip("Open background agents".to_owned()))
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
        if self.agent_chat.metrics.estimated_cost_usd > 0.0 {
            right = right.child(
                div()
                    .id("agent-cost-pill")
                    .px(px(6.))
                    .py(px(2.))
                    .text_size(px(10.))
                    .text_color(muted)
                    .tooltip(self.title_tooltip(format!(
                        "Prompt {} · Completion {} · Tools {} · Retries {}",
                        self.agent_chat.metrics.prompt_tokens,
                        self.agent_chat.metrics.completion_tokens,
                        self.agent_chat.metrics.tool_calls,
                        self.agent_chat.metrics.retries
                    )))
                    .child(format!("${:.3}", self.agent_chat.metrics.estimated_cost_usd)),
            );
        }
        right = right
            .child(self.agent_icon_button("agent-bar-new", "add", "New chat", cx, |workbench, window, cx| {
                workbench.start_new_agent_session(window, cx);
            }))
            .child(self.agent_icon_button("agent-bar-history", "history", "History", cx, |workbench, window, cx| {
                workbench.execute_command(OPEN_AGENT_HISTORY_COMMAND, Vec::new(), window, cx);
            }))
            .child(self.agent_icon_button("agent-bar-center", "layers", "Command Center", cx, |workbench, window, cx| {
                workbench.execute_command(OPEN_COMMAND_CENTER_COMMAND, Vec::new(), window, cx);
            }));

        let orca = render_orca_character(&self.agent_chat.orca, OrcaSize::Compact, false, reduced_motion, true);
        let identity = div()
            .id("orca-agent-header")
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(8.))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    workbench.open_agent_command_center(window, cx);
                }),
            )
            .child(orca)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .child(title),
                            )
                            .when(running_turn, |row| {
                                row.child(div().size(px(5.)).rounded_full().bg(self.color("focusBorder")))
                            }),
                    )
                    .child(div().truncate().text_size(px(10.5)).text_color(muted).child(subtitle)),
            );

        let mut column = div()
            .w_full()
            .px(px(8.))
            .py(px(4.))
            .border_b_1()
            .border_color(gpui::Rgba { a: 0.4, ..border })
            .bg(self.color("sideBar.background"))
            .flex()
            .flex_col()
            .gap(px(3.))
            .child(div().w_full().flex().items_center().justify_between().gap(px(6.)).child(identity).child(right));

        if bg_running > 0 {
            let mut cards = Vec::new();
            for task in self.agent_chat.background_tasks.iter().filter(|t| t.status.is_active()).take(3) {
                let mut mgr = OrcaCharacterStateManager::new(task.id.to_string(), task.title.clone());
                mgr.set_role(task.mode.as_str());
                mgr.set_model(task.model.clone());
                mgr.on_run_state(task.run_state, None);
                cards.push(render_orca_activity_card(&mgr, muted, fg, border, reduced_motion));
            }
            if !cards.is_empty() {
                column = column.child(div().w_full().flex().flex_col().gap(px(4.)).children(cards));
            }
        }

        column.into_any_element()
    }

    fn render_agent_empty_state(&self, fg: gpui::Rgba, muted: gpui::Rgba, border: gpui::Rgba, cx: &mut Context<Self>) -> gpui::AnyElement {
        let _ = border;
        let quick = |id: &'static str, label: &'static str, cmd: &'static str, cx: &mut Context<Self>| {
            div()
                .id(id)
                .px(px(6.))
                .py(px(3.))
                .text_size(px(12.))
                .text_color(fg)
                .cursor_pointer()
                .hover(|style| style.bg(self.color("list.hoverBackground")))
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

        // Left-aligned invitation — matches the rail, not a centered marketing empty state.
        div()
            .w_full()
            .pt(px(20.))
            .px(px(4.))
            .flex()
            .flex_col()
            .items_start()
            .gap(px(8.))
            .child(div().text_size(px(14.)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child("Ask Orca"))
            .child(
                div()
                    .max_w(px(340.))
                    .text_size(px(12.))
                    .line_height(px(17.))
                    .text_color(muted)
                    .child("Plan or edit in this workspace. @ mentions a file, / opens a skill."),
            )
            .child(
                div()
                    .pt(px(4.))
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(2.))
                    .child(quick("empty-review", "Review changes", super::agent_command_center::REVIEW_CHANGES_COMMAND, cx))
                    .child(quick("empty-fix-diag", "Fix diagnostics", super::agent_command_center::FIX_DIAGNOSTICS_COMMAND, cx))
                    .child(quick("empty-bg-agent", "Start a background agent", NEW_BACKGROUND_AGENT_COMMAND, cx)),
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

    fn render_agent_mode_menu(&self, fg: gpui::Rgba, muted: gpui::Rgba, border: gpui::Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.agent_chat.mode_menu_open {
            return None;
        }
        let hover_bg = self.color("toolbar.hoverBackground");
        let modes = [
            (AgentChatMode::Ask, "Ask — read-only answers"),
            (AgentChatMode::Agent, "Agent — edit and run tools"),
            (AgentChatMode::Plan, "Plan — propose steps first"),
            (AgentChatMode::Debug, "Debug — diagnose and fix"),
            (AgentChatMode::Port, "Port — VSRustium port work"),
        ];
        let mut items = div().id("orca-agent-mode-menu-items").flex().flex_col().gap(px(1.)).p(px(4.));
        for (mode, hint) in modes {
            let active = self.agent_chat.mode == mode;
            items = items.child(
                div()
                    .id(SharedString::from(format!("agent-mode-menu-{}", mode.label())))
                    .w_full()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(active, |row| row.bg(self.color("list.activeSelectionBackground")))
                    .hover(|s| s.bg(hover_bg))
                    .tooltip(self.title_tooltip(hint.to_owned()))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(if active { gpui::FontWeight::MEDIUM } else { gpui::FontWeight::NORMAL })
                            .text_color(if active { self.color("list.activeSelectionForeground") } else { fg })
                            .child(mode.label()),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            workbench.agent_chat.mode = mode;
                            workbench.agent_chat.mode_menu_open = false;
                            workbench.agent_chat.model_menu_open = false;
                            cx.notify();
                        }),
                    ),
            );
        }
        Some(
            div()
                .id("orca-agent-mode-menu")
                .mx(px(8.))
                .mb(px(4.))
                .w(px(220.))
                .max_h(px(220.))
                .min_h_0()
                .rounded(px(8.))
                .border_1()
                .border_color(border)
                .bg(self.color("editor.background"))
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(10.))
                        .pt(px(6.))
                        .pb(px(2.))
                        .text_size(px(10.5))
                        .text_color(muted)
                        .child("Mode"),
                )
                .child({
                    let scroll = self.agent_chat.model_menu_scroll.clone();
                    // Short list; reuse model scroll handle only while mode menu is open (mutually exclusive).
                    div()
                        .id("orca-agent-mode-menu-scroll")
                        .w_full()
                        .min_h_0()
                        .max_h(px(160.))
                        .overflow_y_scroll()
                        .track_scroll(&scroll)
                        .on_scroll(cx.listener(|_, _: &gpui::ScrollEvent, _, cx| cx.stop_propagation()))
                        .child(items)
                })
                .child(
                    div()
                        .px(px(10.))
                        .py(px(6.))
                        .border_t_1()
                        .border_color(border)
                        .text_size(px(10.5))
                        .text_color(muted)
                        .child("Controls which tools the model may use"),
                )
                .into_any_element(),
        )
    }

    fn composer_model_choices(&self) -> Vec<String> {
        let mut models = self.agent_chat.settings.fetched_models.clone();
        if models.is_empty() {
            models = self
                .agent_chat
                .settings
                .provider
                .preset_models()
                .iter()
                .map(|model| (*model).to_owned())
                .collect();
        }
        let current = self.agent_chat.settings.model.value.trim().to_owned();
        if !current.is_empty() && !models.iter().any(|model| model == &current) {
            models.insert(0, current);
        }
        models
    }

    fn render_agent_model_menu(&self, fg: gpui::Rgba, muted: gpui::Rgba, border: gpui::Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.agent_chat.model_menu_open {
            return None;
        }
        let hover_bg = self.color("toolbar.hoverBackground");
        let selected = self.agent_chat.settings.model.value.trim().to_owned();
        let models = self.composer_model_choices();
        let provider = self.agent_chat.settings.provider.label();
        let scroll = self.agent_chat.model_menu_scroll.clone();
        let mut items = div().id("orca-agent-composer-model-items").flex().flex_col().gap(px(1.)).p(px(4.));
        if models.is_empty() {
            items = items.child(
                div()
                    .px(px(8.))
                    .py(px(8.))
                    .text_size(px(11.))
                    .text_color(muted)
                    .child("No models yet — open Agent settings to refresh the catalog"),
            );
        } else {
            for (index, model) in models.into_iter().enumerate() {
                let active = model == selected;
                let model_id = model.clone();
                items = items.child(
                    div()
                        .id(("orca-agent-composer-model", index))
                        .w_full()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .when(active, |row| row.bg(self.color("list.activeSelectionBackground")))
                        .hover(|s| s.bg(hover_bg))
                        .child(
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .font_weight(if active { gpui::FontWeight::MEDIUM } else { gpui::FontWeight::NORMAL })
                                .text_color(if active { self.color("list.activeSelectionForeground") } else { fg })
                                .child(model),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                workbench.agent_chat.settings.model.set_value(model_id.clone());
                                workbench.agent_chat.model_menu_open = false;
                                workbench.agent_chat.settings.context_window = 0;
                                workbench.detect_agent_context_window(cx);
                                cx.notify();
                            }),
                        ),
                );
            }
        }
        let list = div()
            .id("orca-agent-composer-model-scroll")
            .w_full()
            .min_h_0()
            .max_h(px(220.))
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .on_scroll(cx.listener(|_, _: &gpui::ScrollEvent, _, cx| cx.stop_propagation()))
            .child(items);
        Some(
            div()
                .id("orca-agent-composer-model-menu")
                .mx(px(8.))
                .mb(px(4.))
                .w(px(280.))
                .max_h(px(280.))
                .min_h_0()
                .rounded(px(8.))
                .border_1()
                .border_color(border)
                .bg(self.color("editor.background"))
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(10.))
                        .pt(px(6.))
                        .pb(px(2.))
                        .text_size(px(10.5))
                        .text_color(muted)
                        .child(format!("Model · {provider}")),
                )
                .child(list)
                .child(
                    div()
                        .px(px(10.))
                        .py(px(6.))
                        .border_t_1()
                        .border_color(border)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(10.5)).text_color(muted).child("Scroll for more"))
                        .child(
                            div()
                                .id("orca-agent-composer-model-more")
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .hover(|s| s.bg(hover_bg))
                                .text_size(px(10.5))
                                .text_color(fg)
                                .child("Provider settings")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        workbench.agent_chat.model_menu_open = false;
                                        workbench.agent_chat.settings.section = super::agent_settings::AgentSettingsSection::Connection;
                                        workbench.open_agent_settings(window, cx);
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

        let mode_label = match self.agent_chat.mode {
            AgentChatMode::Agent => "∞ Agent".to_owned(),
            other => other.label().to_owned(),
        };
        let mode_pill = div()
            .id("agent-mode")
            .flex_none()
            .h(px(26.))
            .px(px(8.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .gap(px(4.))
            .cursor_pointer()
            .when(self.agent_chat.mode_menu_open, |pill| pill.bg(hover_bg))
            .hover(|style| style.bg(hover_bg))
            .tooltip(self.title_tooltip("Switch mode".to_owned()))
            .child(div().text_size(px(12.)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(mode_label))
            .child(self.icon("chevron-down", 12., 10., muted))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    workbench.agent_chat.mode_menu_open = !workbench.agent_chat.mode_menu_open;
                    workbench.agent_chat.model_menu_open = false;
                    cx.notify();
                }),
            );

        let model = self.agent_chat.settings.model.value.trim().to_owned();
        let model_label = if self.agent_chat.use_mock {
            "mock".to_owned()
        } else if model.is_empty() {
            "Model".to_owned()
        } else {
            let mut truncated = String::new();
            for (count, ch) in model.chars().enumerate() {
                if count >= 18 {
                    truncated.push('…');
                    break;
                }
                truncated.push(ch);
            }
            truncated
        };
        let model_pill = div()
            .id("agent-model")
            .flex_none()
            .h(px(26.))
            .px(px(8.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .gap(px(4.))
            .cursor_pointer()
            .when(self.agent_chat.model_menu_open, |pill| pill.bg(hover_bg))
            .hover(|style| style.bg(hover_bg))
            .tooltip(self.title_tooltip("Switch model".to_owned()))
            .child(div().max_w(px(140.)).truncate().text_size(px(12.)).text_color(muted).child(SharedString::from(model_label)))
            .child(self.icon("chevron-down", 12., 10., muted))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let opening = !workbench.agent_chat.model_menu_open;
                    workbench.agent_chat.model_menu_open = opening;
                    workbench.agent_chat.mode_menu_open = false;
                    if opening
                        && workbench.agent_chat.settings.fetched_models.is_empty()
                        && !matches!(
                            workbench.agent_chat.settings.fetch_state,
                            super::agent_settings::ModelsFetchState::Checking
                        )
                    {
                        workbench.probe_agent_provider(window, cx);
                    }
                    cx.notify();
                }),
            );

        let can_send = !self.agent_chat.input.value.trim().is_empty() || !self.agent_chat.attachments.is_empty();
        let is_paused = self.agent_chat.pause.as_ref().is_some_and(PauseController::is_paused);
        let primary = if running {
            div()
                .id("agent-run-controls")
                .flex_none()
                .flex()
                .items_center()
                .gap(px(2.))
                .child(self.agent_icon_button(
                    "agent-pause",
                    if is_paused { "debug-continue" } else { "debug-pause" },
                    if is_paused { "Resume" } else { "Pause" },
                    cx,
                    |workbench, _, cx| workbench.agent_toggle_pause(cx),
                ))
                .child(
                    div()
                        .id("agent-stop")
                        .size(px(28.))
                        .rounded(px(6.))
                        .bg(error_fg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .tooltip(self.title_tooltip("Stop (Esc)".to_owned()))
                        .child(self.icon("debug-stop", 14., 12., gpui::rgb(0xffffff)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                workbench.agent_stop(cx);
                            }),
                        )
                        .on_click(cx.listener(|workbench, _: &gpui::ClickEvent, _, cx| {
                            cx.stop_propagation();
                            workbench.agent_stop(cx);
                        })),
                )
        } else {
            div()
                .id("agent-send")
                .flex_none()
                .size(px(28.))
                .rounded(px(6.))
                .bg(gpui::Rgba {
                    a: if can_send { 1.0 } else { 0.35 },
                    ..self.color("button.background")
                })
                .flex()
                .items_center()
                .justify_center()
                .when(can_send, |button| button.cursor_pointer())
                .tooltip(self.title_tooltip("Send (Enter)".to_owned()))
                .child(self.icon("arrow-up", 14., 12., self.color("button.foreground")))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        workbench.accept_agent_chat_input(window, cx);
                    }),
                )
        };

        let left = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(2.))
            .child(mode_pill)
            .child(model_pill);

        let right = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(1.))
            .child(self.render_agent_usage_button(fg, muted, cx))
            .child(self.agent_icon_button("agent-attach", "mention", "Mention a file (@)", cx, |workbench, window, cx| {
                workbench.edit_agent_chat_input(|input| input.insert(None, "@"), window, cx);
                window.focus(&workbench.agent_chat.input_focus.clone(), cx);
            }))
            .child(self.agent_icon_button("agent-attach-img", "file-media", "Attach image", cx, |workbench, window, cx| {
                workbench.prompt_attach_image_to_agent(window, cx);
            }))
            .child(self.agent_icon_button("agent-settings", "gear", "Agent settings", cx, |workbench, window, cx| {
                workbench.agent_chat.mode_menu_open = false;
                workbench.agent_chat.model_menu_open = false;
                workbench.open_agent_settings(window, cx);
            }))
            .child(primary);

        div()
            .w_full()
            .px(px(8.))
            .pb(px(8.))
            .pt(px(4.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(left)
            .child(right)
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
                // Quiet right-rail wash — no "You" eyebrow, no bubble chrome.
                let mut inner = div()
                    .max_w(relative(0.94))
                    .min_w_0()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .bg(pal.user_bubble)
                    .flex()
                    .flex_col()
                    .gap(px(4.));
                if !line.images.is_empty() {
                    let tags: Vec<_> = line
                        .images
                        .iter()
                        .map(|img| div().text_size(px(10.5)).text_color(muted).child(format!("Image: {img}")).into_any_element())
                        .collect();
                    inner = inner.child(div().flex().flex_wrap().gap(px(4.)).children(tags));
                }
                inner = inner.child(self.render_markdown(&line.blocks(), pal, &scope, cx));
                div().w_full().flex().justify_end().child(inner).into_any_element()
            }
            "agent" => {
                let _ = bubble;
                let copy_id = SharedString::from(format!("{scope}-copy"));
                let text = line.text.to_string();
                let copied = self.agent_chat.copied.as_ref().is_some_and(|copied| *copied == copy_id);
                // Signal rail only: left accent rule, flush body, copy as trailing icon.
                let body = {
                    let blocks = if index.is_none() {
                        std::sync::Arc::new(agent_chat_md::parse_streaming(&line.text))
                    } else {
                        line.blocks()
                    };
                    self.render_markdown(&blocks, pal, &scope, cx)
                };
                let mut column = div().flex_1().min_w_0().flex().flex_col().gap(px(4.)).child(body);
                if index.is_some() {
                    let click_id = copy_id.clone();
                    column = column.child(
                        div()
                            .w_full()
                            .flex()
                            .justify_end()
                            .child(
                                div()
                                    .id(copy_id)
                                    .flex()
                                    .items_center()
                                    .gap(px(3.))
                                    .px(px(3.))
                                    .py(px(1.))
                                    .cursor_pointer()
                                    .text_size(px(10.5))
                                    .text_color(if copied { pal.added } else { muted })
                                    .hover(|style| style.bg(self.color("toolbar.hoverBackground")))
                                    .child(self.icon(if copied { "check" } else { "copy" }, 12., 10., if copied { pal.added } else { muted }))
                                    .child(if copied { "Copied" } else { "Copy" })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                                            cx.stop_propagation();
                                            workbench.agent_copy_text(click_id.clone(), text.clone(), window, cx);
                                        }),
                                    ),
                            ),
                    );
                }
                div()
                    .w_full()
                    .min_w_0()
                    .pl(px(8.))
                    .border_l(px(2.))
                    .border_color(pal.agent_accent)
                    .flex()
                    .flex_col()
                    .child(column)
                    .into_any_element()
            }
            "edit" => match &line.edit {
                Some(card) => self.render_edit_card(card, fg, muted, code_bg, cx),
                None => div().w_full().text_size(px(11.)).text_color(muted).child(line.text.clone()).into_any_element(),
            },
            "todos" => div()
                .w_full()
                .pl(px(8.))
                .py(px(4.))
                .border_l(px(2.))
                .border_color(gpui::Rgba { a: 0.45, ..muted })
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().text_size(px(11.)).font_weight(gpui::FontWeight::MEDIUM).text_color(muted).child("To-dos"))
                .child(self.render_markdown(&line.blocks(), pal, &scope, cx))
                .into_any_element(),
            "tool" | "tool_error" | "tool_running" => self.render_expandable_tool_line(&scope, line, fg, muted, code_bg, error_fg, cx),
            "error" => div()
                .w_full()
                .pl(px(8.))
                .py(px(4.))
                .border_l(px(2.))
                .border_color(error_fg)
                .child(div().text_size(px(12.)).line_height(px(17.)).text_color(error_fg).child(line.text.clone()))
                .into_any_element(),
            "turn_end" => {
                let accent = pal.status_accent;
                div()
                    .id(SharedString::from(format!("orca-turn-end-{scope}")))
                    .w_full()
                    .py(px(4.))
                    .flex()
                    .items_baseline()
                    .gap(px(8.))
                    .child(div().flex_none().text_size(px(11.)).font_weight(gpui::FontWeight::MEDIUM).text_color(accent).child("Ended"))
                    .child(div().min_w_0().text_size(px(12.)).line_height(px(16.)).text_color(muted).child(line.text.clone()))
                    .into_any_element()
            }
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
        let running = line.role.as_ref() == "tool_running";
        let color = if is_err {
            error_fg
        } else if running {
            self.md_palette().status_accent
        } else {
            muted
        };
        let Some(trace) = &line.tool else {
            return div().w_full().px(px(2.)).text_size(px(11.)).text_color(color).child(format!("› {}", line.text)).into_any_element();
        };
        let key = format!("chat-{}", trace.id);
        let expanded = self.agent_chat.expanded_tools.contains(&key);
        let toggle_key = key.clone();
        let timing = if running {
            "…".to_owned()
        } else {
            format!("{}ms", trace.duration_ms)
        };
        let header = div()
            .id(SharedString::from(format!("{scope}-tool-hdr")))
            .w_full()
            .px(px(2.))
            .py(px(1.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.))
            .cursor_pointer()
            .hover(|s| s.bg(self.color("list.hoverBackground")))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(3.))
                    .child(self.icon(if expanded { "chevron-down" } else { "chevron-right" }, 11., 10., color))
                    .when(running, |row| row.child(div().size(px(5.)).rounded_full().bg(color)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(if cfg!(target_os = "macos") { "Menlo" } else if cfg!(target_os = "windows") { "Consolas" } else { "monospace" })
                            .text_size(px(11.))
                            .text_color(color)
                            .child(line.text.clone()),
                    ),
            )
            .child(div().flex_none().text_size(px(10.)).text_color(muted).child(timing))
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
            .gap(px(2.))
            .child(header)
            .child(
                div()
                    .w_full()
                    .ml(px(14.))
                    .px(px(6.))
                    .py(px(4.))
                    .bg(code_bg)
                    .border_l(px(2.))
                    .border_color(gpui::Rgba { a: 0.35, ..muted })
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(px(10.)).text_color(muted).child("Input"))
                    .child(div().text_size(px(11.)).text_color(fg).child(trace.args_pretty.clone()))
                    .child(div().pt(px(2.)).text_size(px(10.)).text_color(muted).child("Output"))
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
        let count = slash.items.len();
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
                    .child(div().font_weight(gpui::FontWeight::MEDIUM).text_size(px(12.)).child(spec.cmd.clone()))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(11.)).text_color(if active { fg } else { muted }).child(spec.description.clone()))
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

        let scroll = self.agent_chat.slash_scroll.clone();
        let list = div()
            .id("orca-agent-slash-list")
            .w_full()
            .max_h(px(240.))
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .on_scroll(cx.listener(|_, _: &gpui::ScrollEvent, _, cx| {
                cx.stop_propagation();
            }))
            .flex()
            .flex_col()
            .children(rows);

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
                .child(
                    div()
                        .px(px(8.))
                        .pb(px(2.))
                        .text_size(px(11.))
                        .text_color(muted)
                        .child(format!("Slash · commands & skills ({count}) · scroll · ↑↓ Tab/Enter")),
                )
                .child(list)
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
        let scroll = self.agent_chat.mention_scroll.clone();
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
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&scroll)
                .on_scroll(cx.listener(|_, _: &gpui::ScrollEvent, _, cx| {
                    cx.stop_propagation();
                }))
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

/// `/token` under the caret anywhere in the sentence: `(start_of_/, query_after_/, end)` in char offsets.
/// Supports `/skill <id>` spanning one space after `skill`.
fn active_slash_token(value: &str, caret: usize) -> Option<(usize, String, usize)> {
    let chars: Vec<char> = value.chars().collect();
    let caret = caret.min(chars.len());

    // Current non-whitespace run containing (or just after) the caret.
    let mut start = caret;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    let mut end = caret;
    while end < chars.len() && !chars[end].is_whitespace() {
        end += 1;
    }

    if start < chars.len() && chars[start] == '/' {
        // Must begin a token (start of input or after whitespace).
        if start > 0 && !chars[start - 1].is_whitespace() {
            return None;
        }
        let token: String = chars[start..end].iter().collect();
        return Some((start, token[1..].to_owned(), end));
    }

    // Caret in the id after `/skill `.
    if start > 0 && chars[start - 1] == ' ' {
        let mut prev_end = start - 1;
        while prev_end > 0 && chars[prev_end - 1].is_whitespace() {
            prev_end -= 1;
        }
        let mut prev_start = prev_end;
        while prev_start > 0 && !chars[prev_start - 1].is_whitespace() {
            prev_start -= 1;
        }
        if prev_start < prev_end && chars[prev_start] == '/' {
            let prev: String = chars[prev_start..prev_end].iter().collect();
            if prev.eq_ignore_ascii_case("/skill") {
                let id: String = chars[start..end].iter().collect();
                return Some((prev_start, format!("skill {id}"), end));
            }
        }
    }

    // Just typed `/` with caret after it.
    if caret > 0 && chars[caret - 1] == '/' && (caret == 1 || chars[caret - 2].is_whitespace()) {
        return Some((caret - 1, String::new(), caret));
    }

    None
}

/// Remove mid-sentence skill slash tokens and return cleaned prompt + skill ids.
fn extract_inline_skill_tokens(prompt: &str) -> (String, Vec<String>) {
    let libs = agent_core::SkillLibraries::global();
    let mut skills = Vec::new();
    let mut out = Vec::new();
    let mut words = prompt.split_whitespace().peekable();
    while let Some(word) = words.next() {
        if word.eq_ignore_ascii_case("/skill") {
            if let Some(id) = words.next() {
                let id = id.trim_start_matches('/').to_owned();
                if libs.find_any(&id).is_some() {
                    if !skills.iter().any(|s| s == &id) {
                        skills.push(libs.find_any(&id).map(|e| e.id.clone()).unwrap_or(id));
                    }
                    continue;
                }
                out.push(word.to_owned());
                out.push(id);
            } else {
                out.push(word.to_owned());
            }
            continue;
        }
        if let Some(id) = word.strip_prefix('/') {
            if !id.is_empty()
                && !RESERVED_SLASH_CMDS.iter().any(|cmd| cmd.eq_ignore_ascii_case(id))
                && libs.find_any(id).is_some()
            {
                let resolved = libs.find_any(id).map(|e| e.id.clone()).unwrap_or_else(|| id.to_owned());
                if !skills.iter().any(|s| s == &resolved) {
                    skills.push(resolved);
                }
                continue;
            }
        }
        out.push(word.to_owned());
    }
    (out.join(" "), skills)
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

/// The tools one turn starts with: the built-in set, the memory tools, MCP servers, and optional providers (YepAPI).
/// MCP / provider child processes are started for the turn and stop when its registry is dropped.
async fn agent_tools(root: &std::path::Path, user_home: &std::path::Path, session_id: SessionId) -> ToolRegistry {
    let mut registry = ToolRegistry::mvp();
    agent_memory::register_memory_tools(&mut registry, Some(user_home.to_path_buf()), Some(session_id.to_string()));
    let config = agent_mcp::load_config(root, Some(user_home));
    agent_mcp::connect_all(&config, agent_mcp::CONNECT_TIMEOUT).await.register_into(&mut registry);
    let yep_key = super::agent_secrets::get("yepapi").or_else(|| std::env::var("YEP_API_KEY").ok().filter(|v| !v.is_empty()));
    let _ = agent_provider_yepapi::register_yepapi_into(&mut registry, root, yep_key).await;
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
        config.set_mode(mode);
        config.model = settings.model.clone();
        config.max_steps = settings.effective_max_steps(&root);
        config.context_window = settings.effective_context_window();
        config.path_policy = settings.path_policy.clone();
        config.permissions = settings.clone().with_workspace_permissions(&root).permissions;
        config.changes = changes.clone();
        config.pause = Some(pause_rx);
        config.host_bridge = Some(host_bridge);
        config.verify_edits = true;
        config.record_traces = true;
        config.hooks = agent_core::HookRunner::load(&root, Some(user_home.as_path()));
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
                            started_args.insert(id.clone(), arguments.clone());
                            let _ = ui_tx.unbounded_send(UiUpdate::ToolStarted { id, name, arguments });
                        }
                        AgentEvent::ModeChanged { mode } => {
                            let _ = ui_tx.unbounded_send(UiUpdate::ModeChanged { mode });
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
    fn active_slash_token_works_mid_sentence() {
        assert_eq!(active_slash_token("/front", 6), Some((0, "front".into(), 6)));
        assert_eq!(active_slash_token("redesign this /front", 20), Some((14, "front".into(), 20)));
        assert_eq!(active_slash_token("hello ", 6), None);
        assert_eq!(active_slash_token("use /skill front", 16), Some((4, "skill front".into(), 16)));
        assert_eq!(active_slash_token("say /", 5), Some((4, String::new(), 5)));
    }

    #[test]
    fn extract_inline_skills_from_sentence() {
        let (clean, skills) = extract_inline_skill_tokens("please /frontend-design this landing page");
        assert!(skills.iter().any(|s| s == "frontend-design"), "{skills:?}");
        assert!(clean.contains("please"));
        assert!(clean.contains("landing"));
        assert!(!clean.contains('/'));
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
        assert!(SLASH_COMMANDS.iter().any(|(cmd, _)| *cmd == "/debug"));
        assert!(SLASH_COMMANDS.iter().any(|(cmd, _)| *cmd == "/bg"));
        assert!(SLASH_COMMANDS.iter().any(|(cmd, _)| *cmd == "/orch"));
        assert!(SLASH_COMMANDS.iter().any(|(cmd, _)| *cmd == "/import-cursor"));
        assert!(SLASH_COMMANDS.iter().any(|(cmd, _)| *cmd == "/port"));
        assert!(SLASH_COMMANDS.iter().any(|(cmd, _)| *cmd == "/compact"));
        assert!(SLASH_COMMANDS.iter().any(|(cmd, _)| *cmd == "/skills"));
        assert!(SLASH_COMMANDS.iter().any(|(cmd, _)| *cmd == "/skill"));
    }
}

/// Import Cursor project/user agent artifacts into `.orca/` so ORRRCSVS can run them locally-first.
fn import_from_cursor(workspace_root: &std::path::Path, user_home: &std::path::Path) -> Result<String, String> {
    use std::fs;
    let mut report = Vec::new();
    let orca = workspace_root.join(".orca");
    fs::create_dir_all(orca.join("rules")).map_err(|e| e.to_string())?;
    fs::create_dir_all(orca.join("User")).map_err(|e| e.to_string())?;

    let cursor_rules = workspace_root.join(".cursor").join("rules");
    if cursor_rules.is_dir() {
        let mut count = 0usize;
        for entry in fs::read_dir(&cursor_rules).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("mdc") || path.extension().and_then(|e| e.to_str()) == Some("md") {
                let dest = orca.join("rules").join(path.file_name().unwrap());
                fs::copy(&path, &dest).map_err(|e| e.to_string())?;
                count += 1;
            }
        }
        report.push(format!("copied {count} rule file(s) into .orca/rules/"));
    }

    let mcp_sources = [
        workspace_root.join(".cursor").join("mcp.json"),
        user_home.join(".cursor").join("mcp.json"),
    ];
    for src in mcp_sources {
        if src.is_file() {
            let dest = orca.join("mcp.json");
            fs::copy(&src, &dest).map_err(|e| e.to_string())?;
            report.push(format!("copied MCP servers from {}", src.display()));
            break;
        }
    }

    let hook_sources = [
        workspace_root.join(".cursor").join("hooks.json"),
        user_home.join(".cursor").join("hooks.json"),
    ];
    for src in hook_sources {
        if src.is_file() {
            let dest = orca.join("hooks.json");
            fs::copy(&src, &dest).map_err(|e| e.to_string())?;
            report.push(format!("copied hooks from {}", src.display()));
            // Prefer keeping project `.cursor/hooks` scripts referenced as-is; also mirror script dir when present.
            let hooks_dir = src.parent().map(|p| p.join("hooks"));
            if let Some(dir) = hooks_dir.filter(|d| d.is_dir()) {
                let dest_dir = orca.join("hooks");
                fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
                for entry in fs::read_dir(&dir).map_err(|e| e.to_string())? {
                    let entry = entry.map_err(|e| e.to_string())?;
                    let path = entry.path();
                    if path.is_file() {
                        let _ = fs::copy(&path, dest_dir.join(path.file_name().unwrap()));
                    }
                }
                report.push("mirrored hook scripts into .orca/hooks/".into());
            }
            break;
        }
    }

    // Cursor Auto-Run / approval matrix (REA: permissions.schema.json).
    let permission_sources = [
        workspace_root.join(".cursor").join("permissions.json"),
        user_home.join(".cursor").join("permissions.json"),
        user_home.join("permissions.json"),
    ];
    for src in permission_sources {
        if src.is_file() {
            let dest = orca.join("permissions.json");
            fs::copy(&src, &dest).map_err(|e| e.to_string())?;
            report.push(format!("copied permissions from {}", src.display()));
            break;
        }
    }

    // Project skills (Cursor / agents / Claude layouts).
    let skill_sources = [
        workspace_root.join(".cursor").join("skills"),
        workspace_root.join(".agents").join("skills"),
        workspace_root.join(".claude").join("skills"),
    ];
    let dest_skills = orca.join("skills");
    let mut skill_count = 0usize;
    for src_root in skill_sources {
        if !src_root.is_dir() {
            continue;
        }
        fs::create_dir_all(&dest_skills).map_err(|e| e.to_string())?;
        for entry in fs::read_dir(&src_root).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.is_dir() {
                let skill = path.join("SKILL.md");
                if skill.is_file() {
                    let name = path.file_name().unwrap();
                    let dest_dir = dest_skills.join(name);
                    fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
                    fs::copy(&skill, dest_dir.join("SKILL.md")).map_err(|e| e.to_string())?;
                    skill_count += 1;
                }
            }
        }
    }
    if skill_count > 0 {
        report.push(format!("copied {skill_count} skill(s) into .orca/skills/"));
    }

    // Durable memories index if present.
    for src in [
        workspace_root.join("MEMORIES.md"),
        workspace_root.join("memories").join("MEMORIES.md"),
        workspace_root.join(".cursor").join("MEMORIES.md"),
    ] {
        if src.is_file() {
            fs::copy(&src, orca.join("MEMORIES.md")).map_err(|e| e.to_string())?;
            report.push(format!("copied memories from {}", src.display()));
            break;
        }
    }

    // Ignore patterns Cursor uses for indexing.
    for name in [".cursorignore", ".cursorindexingignore"] {
        let src = workspace_root.join(name);
        if src.is_file() {
            let dest = orca.join(name.trim_start_matches('.'));
            fs::copy(&src, &dest).map_err(|e| e.to_string())?;
            report.push(format!("copied {name}"));
        }
    }

    if report.is_empty() {
        Err("No Cursor rules, MCP, hooks, permissions, or skills found to import.".into())
    } else {
        Ok(format!("Cursor import complete:\n- {}", report.join("\n- ")))
    }
}

/// `/skill frontend-design make a landing page` → (`frontend-design`, `make a landing page`).
fn split_skill_invocation(rest: &str) -> (String, &str) {
    let rest = rest.trim();
    if rest.is_empty() {
        return (String::new(), "");
    }
    match rest.split_once(char::is_whitespace) {
        Some((id, task)) => (id.trim().to_owned(), task.trim()),
        None => (rest.to_owned(), ""),
    }
}
