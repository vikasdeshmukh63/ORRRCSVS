//! ORRRCSVS overlay Phase 2:
//! - Left Activity Bar / Sidebar `Agents` container (`History` + `Specialist Library`)
//! - Center Editor Tab `Agent Command Center` (`orca-agent-center` scheme)
//! - Command Palette actions (`Explain Selection`, `Fix Diagnostics`, `Review Changes`, `Create Checkpoint`, etc.)

use std::path::Path;

use agent_core::{
    AgentMode, CheckpointStore, Decision, SessionId, SessionStatus, SessionSummary, ThreadStore, TimelineEntry,
    TimelineKind,
};
use gpui::{
    AppContext, Context, InteractiveElement, IntoElement, MouseButton, ParentElement, Rgba, SharedString, Styled,
    Window, div, prelude::FluentBuilder, px,
};
use serde_json::{Value, json};

use super::Workbench;
use super::agent_chat::{AgentChatMode, ChatLine, NEW_AGENT_TASK_COMMAND, NEW_BACKGROUND_AGENT_COMMAND};
use super::agent_settings::OPEN_AGENT_SETTINGS_COMMAND;
use super::layout::Part;
use super::panel::{NumberBadge, PanelView};
use super::view_locations::location_code;
use crate::command_palette::MenuItem as PaletteItem;
use crate::commands::Outcome;
use crate::editor::TextDocument;
use crate::markers::{ERROR, ReadOptions, WARNING};
use crate::notifications::{Notification, Severity};
use crate::quick_input::{Kind, QuickInput};

pub(crate) const AGENT_SIDEBAR_CONTAINER_ID: &str = "workbench.view.orcaAgents";
pub(crate) const AGENT_SIDEBAR_VIEW_ID: &str = "workbench.panel.orcaAgents.view";

pub(crate) const AGENT_COMMAND_CENTER_SCHEME: &str = "orca-agent-center";
pub(crate) const AGENT_COMMAND_CENTER_PATH: &str = "Agent Command Center";

pub(crate) const OPEN_COMMAND_CENTER_COMMAND: &str = "orr.workbench.action.openAgentCommandCenter";
pub(crate) const OPEN_AGENT_HISTORY_COMMAND: &str = "orr.workbench.action.openAgentHistory";
pub(crate) const OPEN_AGENT_LIBRARY_COMMAND: &str = "orr.workbench.action.openAgentLibrary";
pub(crate) const EXPLAIN_SELECTION_COMMAND: &str = "orr.workbench.action.explainSelection";
pub(crate) const FIX_DIAGNOSTICS_COMMAND: &str = "orr.workbench.action.fixDiagnostics";
pub(crate) const REVIEW_CHANGES_COMMAND: &str = "orr.workbench.action.reviewChanges";
pub(crate) const CREATE_CHECKPOINT_COMMAND: &str = "orr.workbench.action.createAgentCheckpoint";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AgentSidebarTab {
    #[default]
    History,
    Library,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CommandCenterFilter {
    #[default]
    All,
    Running,
    Background,
    Completed,
    Failed,
}

impl CommandCenterFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Running => "Running",
            Self::Background => "Background",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
        }
    }

    fn matches(self, summary: &SessionSummary) -> bool {
        match self {
            Self::All => true,
            Self::Running => summary.status.is_active(),
            Self::Background => summary.background,
            Self::Completed => summary.status == SessionStatus::Completed,
            Self::Failed => summary.status == SessionStatus::Failed,
        }
    }
}

impl Workbench {
    pub(super) fn register_agent_command_center(&mut self) {
        self.register_panel_view(PanelView {
            id: AGENT_SIDEBAR_CONTAINER_ID,
            view_id: AGENT_SIDEBAR_VIEW_ID,
            title: "Agents",
            open: |workbench, window, cx| {
                workbench.open_agent_sidebar(AgentSidebarTab::History, window, cx);
            },
            render: |workbench, _window, cx| workbench.render_agent_sidebar(cx),
            actions: |_, _, _| div().into_any_element(),
            visible: |workbench| workbench.agent_chat.sidebar_enabled,
            badge: |workbench| {
                let active = workbench.agent_chat.active_agent_count();
                (active > 0).then(|| NumberBadge {
                    number: active,
                    description: format!("{active} active agent(s)"),
                })
            },
        });

        self.commands.register(OPEN_COMMAND_CENTER_COMMAND, |workbench, _, window, cx| {
            workbench.open_agent_command_center(window, cx);
            Outcome::done()
        });
        self.commands.register(OPEN_AGENT_HISTORY_COMMAND, |workbench, _, window, cx| {
            workbench.open_agent_sidebar(AgentSidebarTab::History, window, cx);
            Outcome::done()
        });
        self.commands.register(OPEN_AGENT_LIBRARY_COMMAND, |workbench, _, window, cx| {
            workbench.open_agent_sidebar(AgentSidebarTab::Library, window, cx);
            Outcome::done()
        });
        self.commands.register(EXPLAIN_SELECTION_COMMAND, |workbench, _, window, cx| {
            workbench.run_explain_selection(window, cx);
            Outcome::done()
        });
        self.commands.register(FIX_DIAGNOSTICS_COMMAND, |workbench, _, window, cx| {
            workbench.run_fix_diagnostics(window, cx);
            Outcome::done()
        });
        self.commands.register(REVIEW_CHANGES_COMMAND, |workbench, _, window, cx| {
            workbench.run_review_changes(window, cx);
            Outcome::done()
        });
        self.commands.register(CREATE_CHECKPOINT_COMMAND, |workbench, _, window, cx| {
            workbench.run_create_checkpoint(window, cx);
            Outcome::done()
        });

        for item in [
            command_center_palette_item(),
            agent_history_palette_item(),
            agent_library_palette_item(),
            explain_selection_palette_item(),
            fix_diagnostics_palette_item(),
            review_changes_palette_item(),
            create_checkpoint_palette_item(),
        ] {
            if !self.quick_access.menu.iter().any(|existing| existing.id == item.id) {
                self.quick_access.menu.push(item);
            }
        }
    }

    pub(super) fn place_agent_sidebar_in_activity_bar(&mut self) {
        let mut customizations = self.view_customizations();
        let locations = customizations["viewContainerLocations"].as_object_mut().expect("normalized");
        if locations.get(AGENT_SIDEBAR_CONTAINER_ID).and_then(Value::as_u64) != Some(location_code(Part::SideBar)) {
            locations.insert(AGENT_SIDEBAR_CONTAINER_ID.to_owned(), json!(location_code(Part::SideBar)));
            self.save_view_customizations(&customizations);
        }
    }

    pub(super) fn open_agent_sidebar(&mut self, tab: AgentSidebarTab, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_chat.sidebar_enabled = true;
        self.agent_chat.sidebar_tab = tab;
        self.place_agent_sidebar_in_activity_bar();
        self.set_part_hidden(Part::SideBar, false, cx);
        self.show_view_container(AGENT_SIDEBAR_CONTAINER_ID, cx);
        self.refresh_agent_sessions_and_presets(window, cx);
        cx.notify();
    }

    pub(super) fn open_agent_command_center(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = Path::new(AGENT_COMMAND_CENTER_PATH);
        self.leave_locked_group(AGENT_COMMAND_CENTER_SCHEME, path);
        if let Some(index) = self.editors.editors.iter().position(|editor| editor.document().is(AGENT_COMMAND_CENTER_SCHEME, path)) {
            self.editors.activate(index);
        } else {
            let document = TextDocument::from_text(
                AGENT_COMMAND_CENTER_SCHEME,
                path,
                "",
                "utf8".into(),
                None,
                &self.languages,
                &self.settings.lock().unwrap(),
            );
            self.editors.open(document, false);
        }
        self.editors_changed(cx);
        self.refresh_agent_sessions_and_presets(window, cx);
        if let Some(id) = self.agent_chat.selected_center_session {
            self.select_command_center_session(id, window, cx);
        }
        cx.notify();
    }

    pub(super) fn select_command_center_session(&mut self, id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_chat.selected_center_session = Some(id);
        let Some(root) = self.workspace().and_then(|w| w.folders.first().map(|f| f.path.clone())) else {
            cx.notify();
            return;
        };
        cx.spawn_in(window, async move |workbench, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
                    rt.block_on(async move { ThreadStore::in_workspace(root).get(&id).await })
                })
                .await;
            let _ = workbench.update(cx, |workbench, cx| {
                if workbench.agent_chat.selected_center_session == Some(id) {
                    workbench.agent_chat.selected_center_detail = loaded;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn delete_agent_session(&mut self, id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_chat.background_tasks.retain(|bg| {
            if bg.id == id {
                if let Some(cancel) = &bg.cancel {
                    let _ = cancel.send(true);
                }
                return false;
            }
            true
        });
        let Some(root) = self.workspace().and_then(|w| w.folders.first().map(|f| f.path.clone())) else {
            self.agent_chat.sessions.retain(|s| s.id != id);
            cx.notify();
            return;
        };
        cx.spawn_in(window, async move |workbench, cx| {
            let summaries = cx
                .background_spawn(async move {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
                    rt.block_on(async move {
                        let store = ThreadStore::in_workspace(root);
                        let _ = store.delete(&id).await;
                        store.list_summaries().await.ok()
                    })
                })
                .await
                .unwrap_or_default();
            let _ = workbench.update(cx, |workbench, cx| {
                if workbench.agent_chat.selected_center_session == Some(id) {
                    workbench.agent_chat.selected_center_session = summaries.first().map(|s| s.id);
                    workbench.agent_chat.selected_center_detail = None;
                }
                workbench.agent_chat.summaries_loaded(summaries);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn prompt_new_background_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut input = QuickInput::new(0, Kind::InputBox);
        input.prompt = Some("New Background Agent · Runs independently with isolated context".into());
        input.placeholder = Some("e.g. Write unit tests for auth.rs and verify cargo test passes…".into());
        let reply = self.ask_input(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(Value::String(task))) = reply.await else { return };
            let trimmed = task.trim().to_owned();
            if trimmed.is_empty() {
                return;
            }
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                workbench.start_background_agent_run(trimmed, AgentMode::Agent, window, cx);
            });
        })
        .detach();
    }

    fn run_explain_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.agent_editor_context() else {
            self.notify_error("Open a file in the editor to explain.");
            return;
        };
        self.open_agent_panel(window, cx);
        self.agent_chat.mode = AgentChatMode::Ask;
        let prompt = if ctx.selected_text.trim().is_empty() {
            format!("Explain the purpose, architecture, and key invariants of @{}.", ctx.relative)
        } else {
            format!("Explain the selected code in @{} — how it works, edge cases, and callers.", ctx.relative)
        };
        self.start_agent_run(prompt, window, cx);
    }

    fn run_fix_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let markers = self.diagnostics.service.read(ReadOptions {
            severities: Some(ERROR | WARNING),
            take: Some(16),
            ..ReadOptions::default()
        });
        self.open_agent_panel(window, cx);
        self.agent_chat.mode = AgentChatMode::Debug;
        if markers.is_empty() {
            let fallback = if let Some(ctx) = self.agent_editor_context() {
                format!("Inspect @{} and run relevant checks to diagnose and fix any build or test issues.", ctx.relative)
            } else {
                "Inspect the workspace for build, lint, or test errors, isolate the root cause, fix it, and verify.".to_owned()
            };
            self.start_agent_run(fallback, window, cx);
            return;
        }
        let mut report = String::from("Diagnose and fix these active workspace diagnostics:\n");
        for m in &markers {
            let sev = if m.severity == ERROR { "ERROR" } else { "WARN" };
            report.push_str(&format!("- [{sev}] {}:{} — {}\n", m.resource, m.start_line, m.message));
        }
        self.start_agent_run(report, window, cx);
    }

    fn run_review_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_agent_panel(window, cx);
        self.agent_chat.mode = AgentChatMode::Ask;
        self.start_agent_run(
            "Inspect `git status` and `git diff`, then review all modified code for correctness bugs, regressions, security issues, and performance pitfalls.".to_owned(),
            window,
            cx,
        );
    }

    fn run_create_checkpoint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|w| w.folders.first().map(|f| f.path.clone())) else {
            self.notify_error("Open a workspace folder before creating a checkpoint.");
            return;
        };
        let mut rel_files: Vec<String> = self.agent_chat.change_list.iter().map(|c| c.path.clone()).collect();
        for editor in &self.editors.editors {
            if editor.document().scheme != "file" {
                continue;
            }
            if let Ok(rel) = editor.document().path.strip_prefix(&root) {
                let s = rel.display().to_string().replace('\\', "/");
                if !rel_files.contains(&s) {
                    rel_files.push(s);
                }
            }
        }
        let mut input = QuickInput::new(0, Kind::InputBox);
        input.prompt = Some(format!("Create Agent Checkpoint ({} file(s))", rel_files.len()).into());
        input.placeholder = Some("Checkpoint label (e.g. before auth refactor)…".into());
        let reply = self.ask_input(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(Value::String(label))) = reply.await else { return };
            let label = if label.trim().is_empty() { "Manual checkpoint".to_owned() } else { label.trim().to_owned() };
            let result = cx
                .background_spawn(async move {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
                    rt.block_on(async move {
                        CheckpointStore::in_workspace(&root)
                            .create(&label, &rel_files)
                            .await
                            .map_err(|e| e.to_string())
                    })
                })
                .await;
            let _ = workbench.update(cx, |workbench, cx| {
                match result {
                    Ok(meta) => {
                        workbench.agent_chat.lines.push(ChatLine {
                            role: "system".into(),
                            text: format!("Saved checkpoint `{}` ({} files).", meta.label, meta.files.len()).into(),
                            ..Default::default()
                        });
                        workbench.notify(Notification::new(Severity::Info, format!("Checkpoint created: {}", meta.label)));
                    }
                    Err(err) => workbench.notify_error(err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // Left Sidebar: Agent History & Specialist Library
    // -------------------------------------------------------------------------

    fn render_agent_sidebar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let pal = self.md_palette();
        let (fg, muted) = (pal.fg, pal.muted);
        let border = self.color("input.border");
        let side_bg = self.color("sideBar.background");
        let tab = self.agent_chat.sidebar_tab;

        let seg = |target: AgentSidebarTab, label: &'static str, icon: &'static str, cx: &mut Context<Self>| {
            let active = tab == target;
            div()
                .id(SharedString::from(format!("orca-sb-tab-{label}")))
                .flex_1()
                .py(px(4.))
                .px(px(8.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .text_size(px(11.5))
                .cursor_pointer()
                .when(active, |d| d.bg(Rgba { a: 0.16, ..fg }).text_color(fg).font_weight(gpui::FontWeight::MEDIUM))
                .when(!active, |d| d.text_color(muted).hover(|s| s.bg(self.color("list.hoverBackground")).text_color(fg)))
                .child(self.icon(icon, 13., 11., if active { fg } else { muted }))
                .child(label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        workbench.agent_chat.sidebar_tab = target;
                        cx.notify();
                    }),
                )
        };

        let header = div()
            .w_full()
            .px(px(10.))
            .py(px(8.))
            .border_b_1()
            .border_color(Rgba { a: 0.45, ..border })
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(11.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(muted).child("ORCA AGENTS"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .child(self.agent_icon_button("sb-new-task", "add", "New Foreground Task", cx, |wb, win, cx| {
                                wb.start_new_agent_session(win, cx);
                            }))
                            .child(self.agent_icon_button("sb-new-bg", "rocket", "New Background Agent", cx, |wb, win, cx| {
                                wb.prompt_new_background_agent(win, cx);
                            }))
                            .child(self.agent_icon_button("sb-open-cc", "layers", "Open Agent Command Center", cx, |wb, win, cx| {
                                wb.open_agent_command_center(win, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .p(px(2.))
                    .rounded(px(6.))
                    .bg(self.color("input.background"))
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(seg(AgentSidebarTab::History, "History", "history", cx))
                    .child(seg(AgentSidebarTab::Library, "Library", "library", cx)),
            );

        let body_items = match tab {
            AgentSidebarTab::History => self.render_sidebar_history_items(fg, muted, border, cx),
            AgentSidebarTab::Library => self.render_sidebar_library_items(fg, muted, border, cx),
        };

        let scroll = self.agent_chat.sidebar_scroll.clone();
        let body = div().id("orca-agent-sidebar-body").w_full().p(px(10.)).flex().flex_col().gap(px(8.)).children(body_items);
        let scroll_view = self.scrollable("orca-agent-sidebar-scroll", Some(&scroll), body, cx).flex_1().min_h_0().w_full();

        div()
            .id("orca-agent-sidebar")
            .size_full()
            .flex()
            .flex_col()
            .bg(side_bg)
            .child(header)
            .child(scroll_view)
            .into_any_element()
    }

    fn render_sidebar_history_items(&self, fg: Rgba, muted: Rgba, border: Rgba, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let mut items = Vec::new();
        let all = self.combined_session_summaries();
        if all.is_empty() {
            items.push(
                div()
                    .py(px(16.))
                    .px(px(6.))
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(muted)
                    .child("No persisted sessions yet. Start a task in Orca Agent or launch a Background Agent.")
                    .into_any_element(),
            );
            return items;
        }

        let current_id = self.agent_chat.session_id;
        for (idx, summary) in all.into_iter().enumerate() {
            let sid = summary.id;
            let is_current = sid == current_id && !summary.background;
            let status_color = self.status_color(summary.status, muted);
            let meta = format!(
                "{} · {} msg · {} tools",
                summary.mode.as_str(),
                summary.message_count,
                summary.tool_call_count
            );

            items.push(
                div()
                    .id(("orca-hist-row", idx))
                    .w_full()
                    .p(px(8.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if is_current { self.color("focusBorder") } else { Rgba { a: 0.45, ..border } })
                    .bg(if is_current { Rgba { a: 0.08, ..fg } } else { self.color("input.background") })
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(self.color("list.hoverBackground")))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(div().size(px(7.)).rounded_full().bg(status_color))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(12.))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(SharedString::from(summary.title.clone())),
                                    ),
                            )
                            .child(
                                self.icon("trash", 18., 11., muted)
                                    .id(("orca-hist-del", idx))
                                    .rounded(px(4.))
                                    .hover(|s| s.bg(self.color("toolbar.hoverBackground")))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                                            cx.stop_propagation();
                                            workbench.delete_agent_session(sid, window, cx);
                                        }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(10.5))
                            .text_color(muted)
                            .child(meta)
                            .child(if summary.background { "Background" } else { summary.status.label() }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            if summary.background {
                                workbench.agent_chat.selected_center_session = Some(sid);
                                workbench.open_agent_command_center(window, cx);
                            } else {
                                workbench.load_agent_session(sid, window, cx);
                            }
                        }),
                    )
                    .into_any_element(),
            );
        }
        items
    }

    fn render_sidebar_library_items(&self, fg: Rgba, muted: Rgba, border: Rgba, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let mut items = Vec::with_capacity(self.agent_chat.presets.len());
        let accent = self.color("button.background");

        for (idx, preset) in self.agent_chat.presets.iter().cloned().enumerate() {
            let preset_chat = preset.clone();
            let preset_bg = preset.clone();
            let preset_orch = preset.clone();
            items.push(
                div()
                    .id(("orca-preset-card", idx))
                    .w_full()
                    .p(px(9.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(Rgba { a: 0.5, ..border })
                    .bg(self.color("input.background"))
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .child(div().text_size(px(12.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(fg).child(SharedString::from(preset.name)))
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(Rgba { a: 0.16, ..accent })
                                    .text_size(px(10.))
                                    .text_color(fg)
                                    .child(preset.mode.as_str().to_uppercase()),
                            ),
                    )
                    .child(div().text_size(px(10.5)).text_color(muted).child(SharedString::from(preset.role)))
                    .child(div().text_size(px(11.)).line_height(px(16.)).text_color(muted).child(SharedString::from(preset.description)))
                    .child(
                        div()
                            .pt(px(2.))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .id(("orca-preset-use", idx))
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .bg(accent)
                                    .text_size(px(11.))
                                    .text_color(self.color("button.foreground"))
                                    .cursor_pointer()
                                    .child("Use in Chat")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                                            cx.stop_propagation();
                                            workbench.agent_chat.mode = AgentChatMode::from_core(preset_chat.mode);
                                            let starter = preset_chat.starter_prompt.clone();
                                            workbench.edit_agent_chat_input(|input| input.set_value(starter), window, cx);
                                            workbench.focus_agent_chat_input(window, cx);
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("orca-preset-bg", idx))
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(Rgba { a: 0.6, ..border })
                                    .text_size(px(11.))
                                    .text_color(fg)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(self.color("list.hoverBackground")))
                                    .child("Run Background")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                                            cx.stop_propagation();
                                            let mut input = QuickInput::new(0, Kind::InputBox);
                                            input.prompt = Some(format!("{} (Background Agent)", preset_bg.name).into());
                                            input.input_box.value = preset_bg.starter_prompt.clone();
                                            let mode = preset_bg.mode;
                                            let reply = workbench.ask_input(input, window, cx);
                                            cx.spawn_in(window, async move |workbench, cx| {
                                                let Ok(Ok(Value::String(task))) = reply.await else { return };
                                                if task.trim().is_empty() {
                                                    return;
                                                }
                                                let _ = workbench.update_in(cx, |wb, win, cx| {
                                                    wb.start_background_agent_run(task, mode, win, cx);
                                                });
                                            })
                                            .detach();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("orca-preset-orch", idx))
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(Rgba { a: 0.6, ..border })
                                    .text_size(px(11.))
                                    .text_color(fg)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(self.color("list.hoverBackground")))
                                    .child("Orchestrate")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                                            cx.stop_propagation();
                                            let mut input = QuickInput::new(0, Kind::InputBox);
                                            input.prompt = Some(format!("{} (Supervisor)", preset_orch.name).into());
                                            input.input_box.value = preset_orch.starter_prompt.clone();
                                            let reply = workbench.ask_input(input, window, cx);
                                            cx.spawn_in(window, async move |workbench, cx| {
                                                let Ok(Ok(Value::String(goal))) = reply.await else { return };
                                                if goal.trim().is_empty() {
                                                    return;
                                                }
                                                let _ = workbench.update_in(cx, |wb, win, cx| {
                                                    wb.start_supervisor_run(goal, win, cx);
                                                });
                                            })
                                            .detach();
                                        }),
                                    ),
                            ),
                    )
                    .into_any_element(),
            );
        }
        items
    }

    // -------------------------------------------------------------------------
    // Center Editor Tab: Agent Command Center
    // -------------------------------------------------------------------------

    pub(super) fn agent_command_center_editor_body(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let pal = self.md_palette();
        let (fg, muted, code_bg) = (pal.fg, pal.muted, pal.code_bg);
        let editor_bg = self.color("editor.background");
        let card_bg = self.color("sideBar.background");
        let border = self.color("input.border");
        let accent = self.color("button.background");

        let summaries = self.combined_session_summaries();
        let running_count = summaries.iter().filter(|s| s.status.is_active()).count();
        let waiting_count = summaries.iter().filter(|s| s.status == SessionStatus::WaitingApproval).count();
        let completed_count = summaries.iter().filter(|s| s.status == SessionStatus::Completed).count();
        let changed_count = self.agent_chat.change_list.len()
            + self.agent_chat.background_tasks.iter().map(|b| b.changed_files.len()).sum::<usize>();

        let action_btn = |id: &'static str, icon: &'static str, label: &'static str, primary: bool, cmd: &'static str, cx: &mut Context<Self>| {
            div()
                .id(id)
                .px(px(10.))
                .py(px(5.))
                .rounded(px(6.))
                .when(primary, |d| d.bg(accent).text_color(self.color("button.foreground")))
                .when(!primary, |d| {
                    d.border_1()
                        .border_color(Rgba { a: 0.55, ..border })
                        .bg(card_bg)
                        .text_color(fg)
                        .hover(|s| s.bg(self.color("list.hoverBackground")))
                })
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(12.))
                .cursor_pointer()
                .child(self.icon(icon, 14., 12., if primary { self.color("button.foreground") } else { muted }))
                .child(label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        workbench.execute_command(cmd, Vec::new(), window, cx);
                    }),
                )
        };

        let top_header = div()
            .w_full()
            .px(px(20.))
            .py(px(14.))
            .border_b_1()
            .border_color(Rgba { a: 0.45, ..border })
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(px(16.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(fg).child("Agent Command Center"))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(muted)
                            .child("Supervise foreground & background engineering agents, inspect tool execution traces, and manage approvals."),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(action_btn("cc-btn-fg", "add", "New Task", false, NEW_AGENT_TASK_COMMAND, cx))
                    .child(action_btn("cc-btn-bg", "rocket", "New Background Agent", true, NEW_BACKGROUND_AGENT_COMMAND, cx))
                    .child(action_btn("cc-btn-settings", "gear", "Settings", false, OPEN_AGENT_SETTINGS_COMMAND, cx)),
            );

        let kpi = |label: &'static str, value: usize, sub: &'static str, highlight: Option<Rgba>| {
            div()
                .flex_1()
                .min_w(px(130.))
                .px(px(14.))
                .py(px(10.))
                .rounded(px(8.))
                .border_1()
                .border_color(Rgba { a: 0.45, ..border })
                .bg(card_bg)
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(div().text_size(px(11.)).text_color(muted).child(label))
                .child(
                    div()
                        .text_size(px(20.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(highlight.unwrap_or(fg))
                        .child(value.to_string()),
                )
                .child(div().text_size(px(10.5)).text_color(muted).child(sub))
        };

        let kpi_strip = div()
            .w_full()
            .px(px(20.))
            .py(px(12.))
            .flex()
            .items_center()
            .gap(px(10.))
            .child(kpi("Active Agents", running_count, "Foreground + Background", (running_count > 0).then_some(pal.added)))
            .child(kpi(
                "Awaiting Approval",
                waiting_count,
                "Terminal / tool permission gates",
                (waiting_count > 0).then_some(gpui::rgb(0xd29922)),
            ))
            .child(kpi("Completed Tasks", completed_count, "Persisted in .orca/sessions", None))
            .child(kpi("Modified Files", changed_count, "Tracked diffs ready for review", None));

        let left_column = self.render_command_center_list(&summaries, fg, muted, card_bg, border, cx);
        let right_column = self.render_command_center_inspector(&summaries, fg, muted, card_bg, code_bg, border, cx);

        div()
            .id("orca-agent-command-center")
            .size_full()
            .flex()
            .flex_col()
            .bg(editor_bg)
            .child(top_header)
            .child(kpi_strip)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px(px(20.))
                    .pb(px(16.))
                    .flex()
                    .gap(px(14.))
                    .child(left_column)
                    .child(right_column),
            )
            .into_any_element()
    }

    fn render_command_center_list(
        &self,
        summaries: &[SessionSummary],
        fg: Rgba,
        muted: Rgba,
        card_bg: Rgba,
        border: Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let current_filter = self.agent_chat.center_filter;
        let filter_pill = |f: CommandCenterFilter, cx: &mut Context<Self>| {
            let active = current_filter == f;
            div()
                .id(SharedString::from(format!("cc-filter-{}", f.label())))
                .px(px(7.))
                .py(px(3.))
                .rounded(px(4.))
                .text_size(px(11.))
                .cursor_pointer()
                .when(active, |d| d.bg(Rgba { a: 0.16, ..fg }).text_color(fg).font_weight(gpui::FontWeight::MEDIUM))
                .when(!active, |d| d.text_color(muted).hover(|s| s.text_color(fg)))
                .child(f.label())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        workbench.agent_chat.center_filter = f;
                        cx.notify();
                    }),
                )
        };

        let selected_id = self.agent_chat.selected_center_session.or_else(|| summaries.first().map(|s| s.id));
        let mut rows = Vec::new();
        for (idx, summary) in summaries.iter().filter(|s| current_filter.matches(s)).enumerate() {
            let sid = summary.id;
            let active = Some(sid) == selected_id;
            let dot = self.status_color(summary.status, muted);
            rows.push(
                div()
                    .id(("cc-task-row", idx))
                    .w_full()
                    .p(px(9.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if active { self.color("focusBorder") } else { Rgba { a: 0.35, ..border } })
                    .bg(if active { Rgba { a: 0.1, ..fg } } else { self.color("editor.background") })
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(self.color("list.hoverBackground")))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().size(px(7.)).rounded_full().bg(dot))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .child(SharedString::from(summary.title.clone())),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(10.5))
                            .text_color(muted)
                            .child(format!(
                                "{}{} · {} tools · ~{} tok",
                                if summary.background { "BG · " } else { "" },
                                summary.mode.as_str(),
                                summary.tool_call_count,
                                summary.total_tokens
                            ))
                            .child(summary.status.label()),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            workbench.select_command_center_session(sid, window, cx);
                        }),
                    )
                    .into_any_element(),
            );
        }

        if rows.is_empty() {
            rows.push(
                div()
                    .p(px(14.))
                    .text_size(px(12.))
                    .text_color(muted)
                    .child("No tasks match this filter.")
                    .into_any_element(),
            );
        }

        let scroll = self.agent_chat.center_list_scroll.clone();
        let list_body = div().id("cc-task-list-body").w_full().p(px(8.)).flex().flex_col().gap(px(6.)).children(rows);

        div()
            .w(px(320.))
            .flex_none()
            .h_full()
            .rounded(px(8.))
            .border_1()
            .border_color(Rgba { a: 0.45, ..border })
            .bg(card_bg)
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .px(px(8.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(Rgba { a: 0.4, ..border })
                    .flex()
                    .flex_wrap()
                    .gap(px(2.))
                    .child(filter_pill(CommandCenterFilter::All, cx))
                    .child(filter_pill(CommandCenterFilter::Running, cx))
                    .child(filter_pill(CommandCenterFilter::Background, cx))
                    .child(filter_pill(CommandCenterFilter::Completed, cx))
                    .child(filter_pill(CommandCenterFilter::Failed, cx)),
            )
            .child(self.scrollable("cc-task-list-scroll", Some(&scroll), list_body, cx).flex_1().min_h_0().w_full())
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_command_center_inspector(
        &self,
        summaries: &[SessionSummary],
        fg: Rgba,
        muted: Rgba,
        card_bg: Rgba,
        code_bg: Rgba,
        border: Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let selected_id = self.agent_chat.selected_center_session.or_else(|| summaries.first().map(|s| s.id));
        let Some(sid) = selected_id else {
            return div()
                .flex_1()
                .h_full()
                .rounded(px(8.))
                .border_1()
                .border_color(Rgba { a: 0.45, ..border })
                .bg(card_bg)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.5))
                .text_color(muted)
                .child("Select or start an Agent Task to inspect its live execution timeline, tool inputs/outputs, and file diffs.")
                .into_any_element();
        };

        let summary = summaries.iter().find(|s| s.id == sid);
        let title = summary.map(|s| s.title.clone()).unwrap_or_else(|| "Agent Task".into());
        let status = summary.map(|s| s.status).unwrap_or(SessionStatus::Idle);
        let mode_str = summary.map(|s| s.mode.as_str()).unwrap_or("agent");
        let model_str = summary.map(|s| s.model.clone()).unwrap_or_default();
        let tokens = summary.map(|s| s.total_tokens).unwrap_or(0);

        let timeline: Vec<TimelineEntry> = if sid == self.agent_chat.session_id && !self.agent_chat.timeline.is_empty() {
            self.agent_chat.timeline.clone()
        } else if let Some(bg) = self.agent_chat.background_tasks.iter().find(|b| b.id == sid) {
            bg.timeline.clone()
        } else if let Some(detail) = self.agent_chat.selected_center_detail.as_ref().filter(|d| d.id == sid) {
            detail.timeline.clone()
        } else {
            Vec::new()
        };

        let changed_files = if sid == self.agent_chat.session_id && !self.agent_chat.change_list.is_empty() {
            self.agent_chat.change_list.clone()
        } else if let Some(bg) = self.agent_chat.background_tasks.iter().find(|b| b.id == sid) {
            bg.changed_files.clone()
        } else if let Some(detail) = self.agent_chat.selected_center_detail.as_ref().filter(|d| d.id == sid) {
            detail.changed_files.clone()
        } else {
            Vec::new()
        };

        let bg_approval_summary = self
            .agent_chat
            .background_tasks
            .iter()
            .find(|b| b.id == sid)
            .and_then(|b| b.pending_approval.as_ref().map(|p| (p.request.tool.clone(), p.request.summary.clone())));

        let (run_state_label, exec_id_str, cost_str, is_paused) = if sid == self.agent_chat.session_id {
            let cost = if self.agent_chat.metrics.estimated_cost_usd > 0.0 {
                format!(" · ~${:.4}", self.agent_chat.metrics.estimated_cost_usd)
            } else {
                String::new()
            };
            let eid = self.agent_chat.execution_id.map(|e| format!(" · Exec: {e}")).unwrap_or_default();
            let paused = self.agent_chat.pause.as_ref().is_some_and(|p| p.is_paused());
            (self.agent_chat.run_state.label(), eid, cost, paused)
        } else if let Some(bg) = self.agent_chat.background_tasks.iter().find(|b| b.id == sid) {
            let cost = if bg.metrics.estimated_cost_usd > 0.0 {
                format!(" · ~${:.4}", bg.metrics.estimated_cost_usd)
            } else {
                String::new()
            };
            let paused = bg.pause.as_ref().is_some_and(|p| p.is_paused());
            (bg.run_state.label(), format!(" · Exec: {}", bg.execution_id), cost, paused)
        } else {
            (status.label(), String::new(), String::new(), false)
        };

        let mut header_actions = div().flex().items_center().gap(px(6.));
        if sid == self.agent_chat.session_id && !self.agent_chat.change_list.is_empty() {
            header_actions = header_actions.child(
                div()
                    .id("cc-review-multi-diff")
                    .px(px(9.))
                    .py(px(4.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(Rgba { a: 0.55, ..border })
                    .text_size(px(11.5))
                    .text_color(fg)
                    .cursor_pointer()
                    .hover(|s| s.bg(self.color("list.hoverBackground")))
                    .child("Review Multi-Diff")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|workbench, _: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            workbench.agent_open_multi_diff(window, cx);
                        }),
                    ),
            );
        }
        header_actions = header_actions.child(
            div()
                .id("cc-open-in-chat")
                .px(px(9.))
                .py(px(4.))
                .rounded(px(5.))
                .border_1()
                .border_color(Rgba { a: 0.55, ..border })
                .text_size(px(11.5))
                .text_color(fg)
                .cursor_pointer()
                .hover(|s| s.bg(self.color("list.hoverBackground")))
                .child("Open in Chat")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        workbench.load_agent_session(sid, window, cx);
                    }),
                ),
        );
        if status.is_active() {
            header_actions = header_actions
                .child(
                    div()
                        .id("cc-pause-task")
                        .px(px(9.))
                        .py(px(4.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(Rgba { a: 0.55, ..border })
                        .text_size(px(11.5))
                        .text_color(fg)
                        .cursor_pointer()
                        .hover(|s| s.bg(self.color("list.hoverBackground")))
                        .child(if is_paused { "Resume" } else { "Pause" })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if sid == workbench.agent_chat.session_id {
                                    workbench.agent_toggle_pause(cx);
                                } else if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|b| b.id == sid) {
                                    if let Some(pause) = &bg.pause {
                                        if pause.is_paused() {
                                            pause.resume();
                                            bg.run_state = agent_core::AgentRunState::Thinking;
                                        } else {
                                            pause.pause();
                                            bg.run_state = agent_core::AgentRunState::Paused;
                                        }
                                        cx.notify();
                                    }
                                }
                            }),
                        ),
                )
                .child(
                    div()
                        .id("cc-stop-task")
                        .px(px(9.))
                        .py(px(4.))
                        .rounded(px(5.))
                        .bg(self.color("errorForeground"))
                        .text_size(px(11.5))
                        .text_color(gpui::rgb(0xffffff))
                        .cursor_pointer()
                        .child("Stop")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if sid == workbench.agent_chat.session_id {
                                    workbench.agent_stop(cx);
                                } else if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|b| b.id == sid) {
                                    if let Some(pause) = &bg.pause {
                                        pause.resume();
                                    }
                                    if let Some(cancel) = &bg.cancel {
                                        let _ = cancel.send(true);
                                    }
                                    if let Some(p) = bg.pending_approval.take() {
                                        p.resolve(Decision::Deny);
                                    }
                                    bg.status = SessionStatus::Cancelled;
                                    bg.run_state = agent_core::AgentRunState::Cancelled;
                                    cx.notify();
                                }
                            }),
                        ),
                );
        }

        let inspector_header = div()
            .w_full()
            .px(px(16.))
            .py(px(12.))
            .border_b_1()
            .border_color(Rgba { a: 0.45, ..border })
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(div().truncate().text_size(px(14.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(fg).child(title))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(muted)
                            .child(format!(
                                "Session: {sid}{exec_id_str} · Mode: {mode_str} · Model: {model_str} · State: {run_state_label} · ~{tokens} tokens{cost_str}"
                            )),
                    ),
            )
            .child(header_actions);

        let mut detail_sections = Vec::new();

        if let Some((tool_name, summary_txt)) = bg_approval_summary {
            let resolve_btn = |id: &'static str, label: &'static str, decision: Decision, cx: &mut Context<Self>| {
                div()
                    .id(id)
                    .px(px(9.))
                    .py(px(4.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(Rgba { a: 0.6, ..border })
                    .text_size(px(11.))
                    .text_color(fg)
                    .cursor_pointer()
                    .hover(|s| s.bg(self.color("list.hoverBackground")))
                    .child(label)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if let Some(bg) = workbench.agent_chat.background_tasks.iter_mut().find(|b| b.id == sid) {
                                if let Some(pending) = bg.pending_approval.take() {
                                    pending.resolve(decision);
                                    bg.status = SessionStatus::Running;
                                    cx.notify();
                                }
                            }
                        }),
                    )
            };
            detail_sections.push(
                div()
                    .w_full()
                    .p(px(12.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(gpui::rgb(0xd29922))
                    .bg(code_bg)
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(div().text_size(px(12.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(fg).child(format!("Approval Required · {tool_name}")))
                    .child(div().text_size(px(11.5)).text_color(muted).child(summary_txt))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(resolve_btn("cc-bg-allow-once", "Run", Decision::Allow, cx))
                            .child(resolve_btn("cc-bg-allow-sess", "Always This Run", Decision::AllowForRun, cx))
                            .child(resolve_btn("cc-bg-deny", "Deny", Decision::Deny, cx)),
                    )
                    .into_any_element(),
            );
        }

        if !changed_files.is_empty() {
            let chips: Vec<_> = changed_files
                .iter()
                .enumerate()
                .map(|(i, ch)| {
                    let path = ch.path.clone();
                    div()
                        .id(("cc-file-chip", i))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(Rgba { a: 0.5, ..border })
                        .bg(code_bg)
                        .text_size(px(11.))
                        .text_color(fg)
                        .cursor_pointer()
                        .hover(|s| s.bg(self.color("list.hoverBackground")))
                        .child(format!("{} (+{} -{})", ch.path, ch.added, ch.removed))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                workbench.agent_open_change(path.clone(), window, cx);
                            }),
                        )
                        .into_any_element()
                })
                .collect();
            detail_sections.push(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(div().text_size(px(11.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(muted).child("MODIFIED FILES"))
                    .child(div().flex().flex_wrap().gap(px(6.)).children(chips))
                    .into_any_element(),
            );
        }

        detail_sections.push(
            div()
                .text_size(px(11.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(muted)
                .child(format!("EXECUTION TIMELINE ({} EVENTS)", timeline.len()))
                .into_any_element(),
        );

        if timeline.is_empty() {
            detail_sections.push(
                div()
                    .text_size(px(12.))
                    .text_color(muted)
                    .child("No execution timeline events recorded yet for this session.")
                    .into_any_element(),
            );
        } else {
            for (idx, entry) in timeline.iter().enumerate() {
                let key = format!("cc-{}-{}", sid, entry.id);
                let expanded = self.agent_chat.expanded_tools.contains(&key);
                let toggle_key = key.clone();
                let has_detail = !entry.detail.trim().is_empty();
                let icon = match entry.kind {
                    TimelineKind::TurnStarted => "play",
                    TimelineKind::Thinking => "sparkle",
                    TimelineKind::ToolCall => "wrench",
                    TimelineKind::FileEdit => "diff",
                    TimelineKind::Approval => "shield",
                    TimelineKind::Notice => "info",
                    TimelineKind::Completed => "check",
                    TimelineKind::Failed => "error",
                    TimelineKind::Cancelled => "circle-slash",
                };
                let color = if entry.is_error { self.color("errorForeground") } else { fg };
                let row_header = div()
                    .id(("cc-tl-hdr", idx))
                    .w_full()
                    .px(px(10.))
                    .py(px(7.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .when(has_detail, |d| d.cursor_pointer().hover(|s| s.bg(self.color("list.hoverBackground"))))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(7.))
                            .child(self.icon(icon, 14., 12., if entry.is_error { color } else { muted }))
                            .child(div().flex_1().min_w_0().truncate().text_size(px(12.)).text_color(color).child(SharedString::from(entry.label.clone()))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .children(entry.duration_ms.map(|ms| div().text_size(px(11.)).text_color(muted).child(format!("{ms}ms"))))
                            .children(has_detail.then(|| self.icon(if expanded { "chevron-down" } else { "chevron-right" }, 12., 11., muted))),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            if !has_detail {
                                return;
                            }
                            cx.stop_propagation();
                            if !workbench.agent_chat.expanded_tools.remove(&toggle_key) {
                                workbench.agent_chat.expanded_tools.insert(toggle_key.clone());
                            }
                            cx.notify();
                        }),
                    );

                let mut card = div()
                    .w_full()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(Rgba { a: 0.35, ..border })
                    .bg(self.color("editor.background"))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(row_header);
                if expanded && has_detail {
                    card = card.child(
                        div()
                            .w_full()
                            .px(px(10.))
                            .py(px(8.))
                            .border_t_1()
                            .border_color(Rgba { a: 0.3, ..border })
                            .bg(code_bg)
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(fg)
                            .child(SharedString::from(entry.detail.clone())),
                    );
                }
                detail_sections.push(card.into_any_element());
            }
        }

        let scroll = self.agent_chat.center_detail_scroll.clone();
        let detail_body = div().id("cc-inspector-body").w_full().p(px(16.)).flex().flex_col().gap(px(10.)).children(detail_sections);

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .rounded(px(8.))
            .border_1()
            .border_color(Rgba { a: 0.45, ..border })
            .bg(card_bg)
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(inspector_header)
            .child(self.scrollable("cc-inspector-scroll", Some(&scroll), detail_body, cx).flex_1().min_h_0().w_full())
            .into_any_element()
    }

    fn combined_session_summaries(&self) -> Vec<SessionSummary> {
        let mut out = Vec::new();
        // Live background tasks first with real-time state.
        for bg in &self.agent_chat.background_tasks {
            out.push(SessionSummary {
                id: bg.id,
                title: bg.title.to_string(),
                mode: bg.mode,
                model: bg.model.to_string(),
                status: bg.status,
                created_unix_ms: 0,
                updated_unix_ms: u128::MAX,
                background: true,
                message_count: 1,
                tool_call_count: bg.timeline.iter().filter(|t| t.kind == TimelineKind::ToolCall).count(),
                changed_file_count: bg.changed_files.len(),
                total_tokens: bg.total_tokens,
            });
        }
        // Active foreground session if currently running and not yet in disk summaries.
        if self.agent_chat.cancel.is_some() && !out.iter().any(|s| s.id == self.agent_chat.session_id) {
            out.push(SessionSummary {
                id: self.agent_chat.session_id,
                title: self.agent_chat.session_title.to_string(),
                mode: self.agent_chat.mode.to_core(),
                model: self.agent_chat.settings.model.value.clone(),
                status: if self.agent_chat.pending_approval.is_some() {
                    SessionStatus::WaitingApproval
                } else {
                    SessionStatus::Running
                },
                created_unix_ms: 0,
                updated_unix_ms: u128::MAX - 1,
                background: false,
                message_count: self.agent_chat.lines.iter().filter(|l| matches!(l.role.as_ref(), "you" | "agent")).count(),
                tool_call_count: self.agent_chat.timeline.iter().filter(|t| t.kind == TimelineKind::ToolCall).count(),
                changed_file_count: self.agent_chat.change_list.len(),
                total_tokens: self.agent_chat.usage.as_ref().map(|u| u.used()).unwrap_or(0),
            });
        }
        for persisted in &self.agent_chat.sessions {
            if !out.iter().any(|existing| existing.id == persisted.id) {
                out.push(persisted.clone());
            }
        }
        out
    }

    fn status_color(&self, status: SessionStatus, muted: Rgba) -> Rgba {
        match status {
            SessionStatus::Running => self.theme.color("gitDecoration.addedResourceForeground").map(Into::into).unwrap_or(gpui::rgb(0x3fb950)),
            SessionStatus::WaitingApproval => gpui::rgb(0xd29922),
            SessionStatus::Completed => gpui::rgb(0x58a6ff),
            SessionStatus::Failed => self.color("errorForeground"),
            SessionStatus::Cancelled | SessionStatus::Idle => muted,
        }
    }
}

fn command_center_palette_item() -> PaletteItem {
    PaletteItem {
        id: OPEN_COMMAND_CENTER_COMMAND.into(),
        title: "Open Agent Command Center".into(),
        category: Some("Orca".into()),
        description: Some("Open the full Agent Command Center dashboard tab".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn agent_history_palette_item() -> PaletteItem {
    PaletteItem {
        id: OPEN_AGENT_HISTORY_COMMAND.into(),
        title: "Open Agent History".into(),
        category: Some("Orca".into()),
        description: Some("Show persisted Agent sessions in the left Agents sidebar".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn agent_library_palette_item() -> PaletteItem {
    PaletteItem {
        id: OPEN_AGENT_LIBRARY_COMMAND.into(),
        title: "Open Agent Library".into(),
        category: Some("Orca".into()),
        description: Some("Browse specialist Agent templates (Planner, Debugger, Reviewer, Tester)".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn explain_selection_palette_item() -> PaletteItem {
    PaletteItem {
        id: EXPLAIN_SELECTION_COMMAND.into(),
        title: "Explain Selection".into(),
        category: Some("Orca".into()),
        description: Some("Ask Orca Agent to explain the active editor selection or file".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn fix_diagnostics_palette_item() -> PaletteItem {
    PaletteItem {
        id: FIX_DIAGNOSTICS_COMMAND.into(),
        title: "Fix Diagnostics".into(),
        category: Some("Orca".into()),
        description: Some("Diagnose and fix active workspace errors and warnings in Debug Mode".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn review_changes_palette_item() -> PaletteItem {
    PaletteItem {
        id: REVIEW_CHANGES_COMMAND.into(),
        title: "Review Changes".into(),
        category: Some("Orca".into()),
        description: Some("Audit current git changes for bugs, security risks, and regressions".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn create_checkpoint_palette_item() -> PaletteItem {
    PaletteItem {
        id: CREATE_CHECKPOINT_COMMAND.into(),
        title: "Create Checkpoint".into(),
        category: Some("Orca".into()),
        description: Some("Snapshot workspace files into an Orca Agent checkpoint".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_center_filters_match_statuses() {
        let s = SessionSummary {
            id: SessionId::new(),
            title: "Fix tests".into(),
            mode: AgentMode::Debug,
            model: "mock".into(),
            status: SessionStatus::Running,
            created_unix_ms: 1,
            updated_unix_ms: 2,
            background: true,
            message_count: 2,
            tool_call_count: 3,
            changed_file_count: 1,
            total_tokens: 120,
        };
        assert!(CommandCenterFilter::All.matches(&s));
        assert!(CommandCenterFilter::Running.matches(&s));
        assert!(CommandCenterFilter::Background.matches(&s));
        assert!(!CommandCenterFilter::Completed.matches(&s));
        assert!(!CommandCenterFilter::Failed.matches(&s));
    }

    #[test]
    fn palette_items_have_orr_namespace() {
        for item in [
            command_center_palette_item(),
            agent_history_palette_item(),
            agent_library_palette_item(),
            explain_selection_palette_item(),
            fix_diagnostics_palette_item(),
            review_changes_palette_item(),
            create_checkpoint_palette_item(),
        ] {
            assert!(item.id.starts_with("orr.workbench.action."), "{}", item.id);
        }
    }
}
