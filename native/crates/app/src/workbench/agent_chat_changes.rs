//! ORRRCSVS overlay: what the Agent changed, shown and controllable (A7, A8).
//!
//! - an edit card in the transcript for every file write (path, +/-, the diff),
//! - a change list above the composer with Keep / Undo per file and for all,
//! - the approval prompt for `run_terminal`,
//! - Stop for a running turn (the button itself is in the composer, see `agent_chat.rs`).
//!
//! The data lives in `agent_core::ChangeTracker`; the app only keeps a cached list so a render never diffs files.

use agent_core::{ChangeKind, Decision};
use gpui::{Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement, Rgba, SharedString, Styled, Window, div, prelude::FluentBuilder, px};

use super::Workbench;
use super::agent_chat::ChatLine;
use crate::notifications::{Notification, Severity};

/// One file write, as shown in the transcript.
#[derive(Clone, Debug)]
pub(crate) struct EditCard {
    pub path: SharedString,
    pub kind: ChangeKind,
    pub added: usize,
    pub removed: usize,
    /// Unified diff of this write.
    pub diff: SharedString,
}

/// Diff lines shown in a card before "… N more lines".
const MAX_DIFF_LINES: usize = 30;
/// Files listed in the change list before "+N more".
const MAX_LISTED_FILES: usize = 6;

fn tint(color: Rgba, alpha: f32) -> Rgba {
    Rgba { a: alpha, ..color }
}

impl Workbench {
    fn diff_colors(&self) -> (Rgba, Rgba) {
        let added = self.theme.color("gitDecoration.addedResourceForeground").map(Into::into).unwrap_or(gpui::rgb(0x3fb950));
        let removed = self.theme.color("gitDecoration.deletedResourceForeground").map(Into::into).unwrap_or(gpui::rgb(0xf85149));
        (added, removed)
    }

    /// A small text button: the same look everywhere in the agent's panels.
    fn agent_mini_button(
        &self,
        id: impl Into<SharedString>,
        label: &'static str,
        on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .id(id.into())
            .px(px(7.))
            .py(px(2.))
            .rounded(px(4.))
            .text_size(px(11.))
            .text_color(self.color("foreground"))
            .cursor_pointer()
            .hover(|style| style.bg(self.color("toolbar.hoverBackground")))
            .child(label)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |workbench, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    on_click(workbench, window, cx);
                }),
            )
            .into_any_element()
    }

    /// The card for one file write: a header that opens the file, and the diff.
    pub(super) fn render_edit_card(&self, card: &EditCard, fg: Rgba, muted: Rgba, code_bg: Rgba, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (added, removed) = self.diff_colors();
        let border = self.color("input.border");
        let path = card.path.to_string();

        let mut rows = Vec::new();
        let total = card.diff.lines().skip(2).count();
        for line in card.diff.lines().skip(2).take(MAX_DIFF_LINES) {
            let (color, background) = match line.chars().next() {
                Some('+') => (added, Some(tint(added, 0.12))),
                Some('-') => (removed, Some(tint(removed, 0.12))),
                Some('@') => (muted, None),
                _ => (fg, None),
            };
            rows.push(
                div()
                    .w_full()
                    .px(px(8.))
                    .text_size(px(11.))
                    .font_family("Consolas")
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_color(color)
                    .when_some(background, |row, background| row.bg(background))
                    .child(SharedString::from(if line.is_empty() { " ".to_owned() } else { line.to_owned() })),
            );
        }
        if total > MAX_DIFF_LINES {
            rows.push(div().w_full().px(px(8.)).py(px(2.)).text_size(px(11.)).text_color(muted).child(format!("… {} more lines", total - MAX_DIFF_LINES)));
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .rounded(px(6.))
            .border_1()
            .border_color(border)
            .bg(code_bg)
            .overflow_hidden()
            .child(
                div()
                    .id(SharedString::from(format!("agent-edit-{}", card.path)))
                    .w_full()
                    .px(px(8.))
                    .py(px(5.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .cursor_pointer()
                    .hover(|style| style.bg(self.color("toolbar.hoverBackground")))
                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_size(px(12.)).text_color(fg).child(card.path.clone()))
                    .child(div().text_size(px(11.)).text_color(muted).child(card.kind.label()))
                    .child(div().text_size(px(11.)).text_color(added).child(format!("+{}", card.added)))
                    .child(div().text_size(px(11.)).text_color(removed).child(format!("-{}", card.removed)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &MouseDownEvent, window, cx| workbench.agent_open_change(path.clone(), window, cx)),
                    ),
            )
            .children(rows)
            .into_any_element()
    }

    /// "N files changed" with Keep / Undo, above the composer. None while the agent has changed nothing.
    pub(super) fn render_agent_changes(&self, fg: Rgba, muted: Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let list = &self.agent_chat.change_list;
        if list.is_empty() {
            return None;
        }
        let (added, removed) = self.diff_colors();
        let (total_added, total_removed) = list.iter().fold((0, 0), |(a, r), change| (a + change.added, r + change.removed));
        let heading = format!("{} file{} changed", list.len(), if list.len() == 1 { "" } else { "s" });

        let mut rows = Vec::new();
        for change in list.iter().take(MAX_LISTED_FILES) {
            let (open_path, keep_path, undo_path) = (change.path.clone(), change.path.clone(), change.path.clone());
            rows.push(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .id(SharedString::from(format!("agent-change-{}", change.path)))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(11.))
                            .text_color(fg)
                            .cursor_pointer()
                            .hover(|style| style.text_color(self.color("textLink.foreground")))
                            .child(SharedString::from(change.path.clone()))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |workbench, _: &MouseDownEvent, window, cx| workbench.agent_open_change(open_path.clone(), window, cx)),
                            ),
                    )
                    .child(div().text_size(px(11.)).text_color(muted).child(change.kind.label()))
                    .child(div().text_size(px(11.)).text_color(added).child(format!("+{}", change.added)))
                    .child(div().text_size(px(11.)).text_color(removed).child(format!("-{}", change.removed)))
                    .child(self.agent_mini_button(format!("agent-undo-{}", change.path), "Undo", move |workbench, _, cx| workbench.agent_undo_change(&undo_path, cx), cx))
                    .child(self.agent_mini_button(format!("agent-keep-{}", change.path), "Keep", move |workbench, _, cx| workbench.agent_keep_change(&keep_path, cx), cx))
                    .into_any_element(),
            );
        }
        if list.len() > MAX_LISTED_FILES {
            rows.push(div().text_size(px(11.)).text_color(muted).child(format!("+{} more", list.len() - MAX_LISTED_FILES)).into_any_element());
        }

        Some(
            div()
                .flex_none()
                .mx(px(10.))
                .mt(px(6.))
                .px(px(8.))
                .py(px(6.))
                .rounded(px(8.))
                .border_1()
                .border_color(self.color("input.border"))
                .bg(self.color("input.background"))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(div().flex_1().text_size(px(12.)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(heading))
                        .child(div().text_size(px(11.)).text_color(added).child(format!("+{total_added}")))
                        .child(div().text_size(px(11.)).text_color(removed).child(format!("-{total_removed}")))
                        .child(self.agent_mini_button("agent-undo-all", "Undo all", |workbench, _, cx| workbench.agent_undo_all(cx), cx))
                        .child(self.agent_mini_button("agent-keep-all", "Keep all", |workbench, _, cx| workbench.agent_keep_all(cx), cx)),
                )
                .children(rows)
                .into_any_element(),
        )
    }

    /// The question shown while the loop waits to run a command.
    pub(super) fn render_agent_approval(&self, fg: Rgba, muted: Rgba, code_bg: Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let pending = self.agent_chat.pending_approval.as_ref()?;
        let command: String = pending.request.summary.chars().take(600).collect();
        let (title, note) = match pending.request.tool.as_str() {
            "web_fetch" => ("Fetch this page?", "Orca downloads it and reads the text."),
            "web_search" => ("Search the web?", "Orca sends this search to DuckDuckGo and reads the results."),
            "git_write" => ("Run this Git operation?", "Orca runs this local Git command in the workspace (never force-pushes)."),
            _ => ("Run this command?", "It runs in the workspace folder."),
        };
        Some(
            div()
                .flex_none()
                .mx(px(10.))
                .mt(px(6.))
                .px(px(8.))
                .py(px(8.))
                .rounded(px(8.))
                .border_1()
                .border_color(self.color("focusBorder"))
                .bg(self.color("input.background"))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().text_size(px(12.)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(title))
                .child(
                    div()
                        .w_full()
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(4.))
                        .bg(code_bg)
                        .text_size(px(11.))
                        .font_family("Consolas")
                        .text_color(fg)
                        .child(SharedString::from(command)),
                )
                .child(div().text_size(px(11.)).text_color(muted).child(note))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(self.agent_mini_button("agent-approve", "Run", |workbench, _, cx| workbench.agent_resolve_approval(Decision::Allow, cx), cx))
                        .child(self.agent_mini_button("agent-approve-run", "Always this run", |workbench, _, cx| workbench.agent_resolve_approval(Decision::AllowForRun, cx), cx))
                        .child(self.agent_mini_button("agent-deny", "Deny", |workbench, _, cx| workbench.agent_resolve_approval(Decision::Deny, cx), cx)),
                )
                .into_any_element(),
        )
    }

    pub(super) fn agent_resolve_approval(&mut self, decision: Decision, cx: &mut Context<Self>) {
        if let Some(pending) = self.agent_chat.pending_approval.take() {
            pending.resolve(decision);
            self.agent_chat.status = if decision == Decision::Deny { "Denied".into() } else { "Running…".into() };
        }
        cx.notify();
    }

    pub(super) fn agent_stop(&mut self, cx: &mut Context<Self>) {
        if let Some(pause) = &self.agent_chat.pause {
            pause.resume();
        }
        if let Some(cancel) = &self.agent_chat.cancel {
            let _ = cancel.send(true);
            self.agent_chat.status = "Stopping…".into();
            self.agent_chat.run_state = agent_core::AgentRunState::Cancelled;
        }
        // A pending question would hold the loop; answering it lets the run end.
        if let Some(pending) = self.agent_chat.pending_approval.take() {
            pending.resolve(Decision::Deny);
        }
        cx.notify();
    }

    pub(super) fn agent_toggle_pause(&mut self, cx: &mut Context<Self>) {
        if let Some(pause) = &self.agent_chat.pause {
            if pause.is_paused() {
                pause.resume();
                self.agent_chat.run_state = agent_core::AgentRunState::Thinking;
                self.agent_chat.status = "Resuming…".into();
            } else {
                pause.pause();
                self.agent_chat.run_state = agent_core::AgentRunState::Paused;
                self.agent_chat.status = "Paused".into();
            }
            cx.notify();
        }
    }

    /// Refresh the cached change list from the tracker (call after anything that changes it).
    pub(super) fn agent_refresh_changes(&mut self) {
        self.agent_chat.change_list = self.agent_chat.changes.list();
    }

    fn agent_workspace_root(&self) -> Option<std::path::PathBuf> {
        self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone()))
    }

    pub(super) fn agent_open_change(&mut self, relative: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.agent_workspace_root() else { return };
        let path = root.join(&relative);
        if path.is_file() {
            self.open_file(path, true, window, cx);
        } else {
            self.notify(Notification::new(Severity::Info, format!("`{relative}` no longer exists (the agent deleted it).")));
        }
    }

    pub(super) fn agent_keep_change(&mut self, relative: &str, cx: &mut Context<Self>) {
        self.agent_chat.changes.keep(relative);
        self.agent_refresh_changes();
        cx.notify();
    }

    pub(super) fn agent_keep_all(&mut self, cx: &mut Context<Self>) {
        self.agent_chat.changes.keep_all();
        self.agent_refresh_changes();
        cx.notify();
    }

    pub(super) fn agent_undo_change(&mut self, relative: &str, cx: &mut Context<Self>) {
        let Some(root) = self.agent_workspace_root() else { return };
        match self.agent_chat.changes.undo(&root, relative, false) {
            Ok(change) => self.agent_chat.lines.push(ChatLine { role: "system".into(), text: format!("Undid {} ({}).", change.path, change.kind.label()).into(), ..Default::default() }),
            Err(message) => self.notify_error(message),
        }
        self.agent_refresh_changes();
        cx.notify();
    }

    pub(super) fn agent_undo_all(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.agent_workspace_root() else { return };
        let (undone, failed) = self.agent_chat.changes.undo_all(&root, false);
        if !undone.is_empty() {
            let text = format!("Undid {} file{}.", undone.len(), if undone.len() == 1 { "" } else { "s" });
            self.agent_chat.lines.push(ChatLine { role: "system".into(), text: text.into(), ..Default::default() });
        }
        for message in failed {
            self.notify_error(message);
        }
        self.agent_refresh_changes();
        cx.notify();
    }
}
