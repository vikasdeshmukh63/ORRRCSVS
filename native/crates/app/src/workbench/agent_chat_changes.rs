//! ORRRCSVS overlay: what the Agent changed, shown and controllable (A7, A8).
//!
//! - an edit card in the transcript for every file write (path, +/-, the diff),
//! - a change list above the composer with Keep / Undo per file and for all,
//! - the approval prompt for `run_terminal`,
//! - Stop for a running turn (the button itself is in the composer, see `agent_chat.rs`).
//!
//! The data lives in `agent_core::ChangeTracker`; the app only keeps a cached list so a render never diffs files.

use agent_core::{ChangeKind, Decision};
use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement, Rgba, SharedString, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder, px,
};
use serde_json::{Value, json};

use super::Workbench;
use super::agent_chat::{AgentChatMode, ChatLine};
use crate::diff_editor::Side;
use crate::editor::{TextDocument, uri_value};
use crate::notifications::{Notification, Severity};

pub(crate) const REVIEW_AGENT_DIFF_COMMAND: &str = "orr.workbench.action.reviewAgentChangesInDiff";
const AGENT_ORIG_SCHEME: &str = "orca-agent-orig";
const AGENT_AFTER_SCHEME: &str = "orca-agent-after";

fn hash_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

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
        let diff_path = path.clone();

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
                    .child(self.agent_mini_button(
                        format!("agent-card-diff-{}", card.path),
                        "Diff",
                        move |workbench, window, cx| workbench.agent_open_diff(diff_path.clone(), window, cx),
                        cx,
                    ))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &MouseDownEvent, window, cx| workbench.agent_open_change(path.clone(), window, cx)),
                    ),
            )
            .children(rows)
            .into_any_element()
    }

    /// "N files changed" with Keep / Undo, above the composer. None while the agent has changed nothing.
    /// Collapsed by default (summary row only); expands into a max-height scrollable list.
    pub(super) fn render_agent_changes(&self, fg: Rgba, muted: Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let list = &self.agent_chat.change_list;
        if list.is_empty() {
            return None;
        }
        let (added, removed) = self.diff_colors();
        let (total_added, total_removed) = list.iter().fold((0, 0), |(a, r), change| (a + change.added, r + change.removed));
        let heading = format!("{} File{}", list.len(), if list.len() == 1 { "" } else { "s" });
        let expanded = self.agent_chat.changes_expanded;
        let review_bg = self.color("button.background");
        let review_fg = self.color("button.foreground");

        let header = div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .id("orca-agent-changes-toggle")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .cursor_pointer()
                    .rounded(px(4.))
                    .hover(|s| s.bg(self.color("toolbar.hoverBackground")))
                    .child(self.icon(if expanded { "chevron-down" } else { "chevron-right" }, 12., 11., muted))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(12.)).text_color(fg).child(heading))
                    .child(div().text_size(px(11.)).text_color(added).child(format!("+{total_added}")))
                    .child(div().text_size(px(11.)).text_color(removed).child(format!("-{total_removed}")))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|workbench, _: &MouseDownEvent, _, cx| {
                            workbench.agent_chat.changes_expanded = !workbench.agent_chat.changes_expanded;
                            cx.notify();
                        }),
                    ),
            )
            .child(self.agent_mini_button("agent-undo-all", "Undo All", |workbench, _, cx| workbench.agent_undo_all(cx), cx))
            .child(self.agent_mini_button("agent-keep-all", "Keep All", |workbench, _, cx| workbench.agent_keep_all(cx), cx))
            .child(
                div()
                    .id("agent-review-multi-diff")
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(5.))
                    .bg(review_bg)
                    .text_size(px(11.))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(review_fg)
                    .cursor_pointer()
                    .child("Review")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|workbench, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            workbench.agent_open_multi_diff(window, cx);
                        }),
                    ),
            );

        if !expanded {
            // Cursor-style flat context strip (no heavy bordered card).
            return Some(
                div()
                    .flex_none()
                    .w_full()
                    .px(px(12.))
                    .py(px(6.))
                    .child(header)
                    .into_any_element(),
            );
        }

        let mut rows = Vec::new();
        for change in list.iter().take(MAX_LISTED_FILES) {
            let (open_path, diff_path, hunk_toggle_path, keep_path, undo_path) = (
                change.path.clone(),
                change.path.clone(),
                change.path.clone(),
                change.path.clone(),
                change.path.clone(),
            );
            let hunks = self.agent_chat.changes.hunks(&change.path);
            let hunk_count = hunks.len();
            let expanded = self.agent_chat.expanded_hunk_files.contains(&change.path);

            let mut file_row = div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(5.))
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
                .child(div().text_size(px(10.5)).text_color(muted).child(change.kind.label()))
                .child(div().text_size(px(10.5)).text_color(added).child(format!("+{}", change.added)))
                .child(div().text_size(px(10.5)).text_color(removed).child(format!("-{}", change.removed)))
                .child(self.agent_mini_button(
                    format!("agent-diff-{}", change.path),
                    "Diff",
                    move |workbench, window, cx| workbench.agent_open_diff(diff_path.clone(), window, cx),
                    cx,
                ));
            if hunk_count > 0 {
                file_row = file_row.child(self.agent_mini_button(
                    format!("agent-hunks-btn-{}", change.path),
                    if expanded { "Hide hunks" } else { "Hunks" },
                    move |workbench, _, cx| {
                        if !workbench.agent_chat.expanded_hunk_files.remove(&hunk_toggle_path) {
                            workbench.agent_chat.expanded_hunk_files.insert(hunk_toggle_path.clone());
                        }
                        cx.notify();
                    },
                    cx,
                ));
            }
            file_row = file_row
                .child(self.agent_mini_button(format!("agent-undo-{}", change.path), "Undo", move |workbench, _, cx| workbench.agent_undo_change(&undo_path, cx), cx))
                .child(self.agent_mini_button(format!("agent-keep-{}", change.path), "Keep", move |workbench, _, cx| workbench.agent_keep_change(&keep_path, cx), cx));

            rows.push(file_row.into_any_element());

            if expanded && !hunks.is_empty() {
                let mut hunk_rows = Vec::new();
                for hunk in hunks {
                    let h_idx = hunk.index;
                    let keep_h_path = change.path.clone();
                    let undo_h_path = change.path.clone();
                    let preview_lines: Vec<_> = hunk
                        .lines
                        .iter()
                        .take(8)
                        .map(|l| {
                            let c = match l.chars().next() {
                                Some('+') => added,
                                Some('-') => removed,
                                _ => muted,
                            };
                            div()
                                .w_full()
                                .px(px(6.))
                                .text_size(px(10.5))
                                .font_family("Consolas")
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_color(c)
                                .child(SharedString::from(l.clone()))
                                .into_any_element()
                        })
                        .collect();
                    hunk_rows.push(
                        div()
                            .w_full()
                            .ml(px(8.))
                            .my(px(2.))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(Rgba { a: 0.45, ..self.color("input.border") })
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(
                                div()
                                    .w_full()
                                    .px(px(6.))
                                    .py(px(3.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_family("Consolas")
                                            .text_color(muted)
                                            .child(format!("Hunk #{} · {} (+{} -{})", h_idx + 1, hunk.header, hunk.added, hunk.removed)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.))
                                            .child(self.agent_mini_button(
                                                format!("agent-hunk-undo-{}-{h_idx}", change.path),
                                                "Undo hunk",
                                                move |workbench, _, cx| workbench.agent_revert_hunk(&undo_h_path, h_idx, cx),
                                                cx,
                                            ))
                                            .child(self.agent_mini_button(
                                                format!("agent-hunk-keep-{}-{h_idx}", change.path),
                                                "Keep hunk",
                                                move |workbench, _, cx| workbench.agent_accept_hunk(&keep_h_path, h_idx, cx),
                                                cx,
                                            )),
                                    ),
                            )
                            .children(preview_lines)
                            .into_any_element(),
                    );
                }
                rows.extend(hunk_rows);
            }
        }
        if list.len() > MAX_LISTED_FILES {
            rows.push(div().text_size(px(11.)).text_color(muted).child(format!("+{} more", list.len() - MAX_LISTED_FILES)).into_any_element());
        }

        Some(
            div()
                .flex_none()
                .w_full()
                .px(px(12.))
                .py(px(6.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .max_h(px(200.))
                .child(header)
                .child({
                    let scroll = self.agent_chat.changes_scroll.clone();
                    div()
                        .id("orca-agent-changes-scroll")
                        .w_full()
                        .min_h_0()
                        .max_h(px(150.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(self.color("input.border"))
                        .bg(self.color("input.background"))
                        .px(px(8.))
                        .py(px(6.))
                        .overflow_y_scroll()
                        .track_scroll(&scroll)
                        .on_scroll_wheel(cx.listener(|_, _: &gpui::ScrollWheelEvent, _, cx| {
                            cx.stop_propagation();
                        }))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .children(rows)
                })
                .into_any_element(),
        )
    }

    /// Pre-submit mode switch confirmation (Ask / Plan / Debug / Agent).
    pub(super) fn render_agent_mode_suggest(&self, fg: Rgba, muted: Rgba, code_bg: Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let pending = self.agent_chat.pending_mode_suggest.as_ref()?;
        let suggested = AgentChatMode::from_core(pending.suggestion.mode);
        let current = self.agent_chat.mode;
        let reason = pending.suggestion.reason.clone();
        let title = format!("Switch to {} Mode?", suggested.label());
        let note = format!("{} Currently in {}.", reason, current.label());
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
                .child(div().text_size(px(11.)).text_color(muted).child(note))
                .child(
                    div()
                        .w_full()
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(4.))
                        .bg(code_bg)
                        .text_size(px(11.))
                        .text_color(fg)
                        .child(SharedString::from(format!("Suggested: {}", suggested.label()))),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(4.))
                        .child(self.agent_mini_button("agent-mode-switch", "Switch", {
                            let mode = suggested;
                            move |workbench, window, cx| workbench.agent_resolve_mode_suggest(Some(mode), window, cx)
                        }, cx))
                        .child(self.agent_mini_button("agent-mode-stay", "Stay", |workbench, window, cx| {
                            workbench.agent_resolve_mode_suggest(None, window, cx)
                        }, cx))
                        .child(div().text_size(px(10.5)).text_color(muted).child("Or:"))
                        .child(self.agent_mini_button("agent-mode-ask", "Ask", |workbench, window, cx| {
                            workbench.agent_resolve_mode_suggest(Some(AgentChatMode::Ask), window, cx)
                        }, cx))
                        .child(self.agent_mini_button("agent-mode-plan", "Plan", |workbench, window, cx| {
                            workbench.agent_resolve_mode_suggest(Some(AgentChatMode::Plan), window, cx)
                        }, cx))
                        .child(self.agent_mini_button("agent-mode-debug", "Debug", |workbench, window, cx| {
                            workbench.agent_resolve_mode_suggest(Some(AgentChatMode::Debug), window, cx)
                        }, cx))
                        .child(self.agent_mini_button("agent-mode-agent", "Agent", |workbench, window, cx| {
                            workbench.agent_resolve_mode_suggest(Some(AgentChatMode::Agent), window, cx)
                        }, cx)),
                )
                .into_any_element(),
        )
    }

    pub(super) fn agent_resolve_mode_suggest(
        &mut self,
        switch_to: Option<AgentChatMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.agent_chat.pending_mode_suggest.take() else {
            cx.notify();
            return;
        };
        if let Some(mode) = switch_to {
            self.agent_chat.mode = mode;
            self.agent_chat.orca.set_role(mode.label());
            self.agent_chat.lines.push(super::agent_chat::ChatLine {
                role: "system".into(),
                text: format!("Switched to {} Mode.", mode.label()).into(),
                ..Default::default()
            });
        } else {
            self.agent_chat.lines.push(super::agent_chat::ChatLine {
                role: "system".into(),
                text: format!("Stayed in {} Mode.", self.agent_chat.mode.label()).into(),
                ..Default::default()
            });
        }
        self.agent_chat.status = SharedString::default();
        cx.notify();
        self.start_agent_run(pending.prompt, window, cx);
    }

    /// The question shown while the loop waits to run a command.
    pub(super) fn render_agent_approval(&self, fg: Rgba, muted: Rgba, code_bg: Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let pending = self.agent_chat.pending_approval.as_ref()?;
        let command: String = pending.request.summary.chars().take(600).collect();
        let (title, note) = match pending.request.tool.as_str() {
            "suggest_mode" => ("Switch mode?", "The agent wants a different mode for this task. Confirm to switch, or Deny to stay."),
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

    /// Format Document (Silent) after an agent write, then refresh the change tracker `after` snapshot.
    pub(super) fn agent_format_after_write(&mut self, rel_path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let home = self.agent_user_home(cx);
        let settings = agent_core::AgentSettings::load(&home);
        if !settings.format_on_write {
            return;
        }
        let Some(root) = self.agent_workspace_root() else {
            return;
        };
        let abs = root.join(rel_path);
        if !abs.is_file() {
            return;
        }
        // Skip binary-ish extensions.
        let ext = abs.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        const SKIP: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "ico", "pdf", "zip", "exe", "dll", "wasm", "bin"];
        if SKIP.contains(&ext.as_str()) {
            return;
        }
        let key = super::format::ModelKey::file(abs.clone());
        // Prefer an already-open clean buffer; otherwise open so a formatter can run.
        if let Some(editor) = self.editors.model("file", &abs) {
            if editor.is_dirty() {
                return;
            }
        } else {
            self.open_file(abs.clone(), false, window, cx);
        }
        let format = self.format_document_with_selected_provider(key, super::format::Mode::Silent, window.window_handle(), cx);
        let path_for_tracker = rel_path.to_owned();
        let abs_for_read = abs;
        cx.spawn(async move |workbench, cx| {
            format.await;
            let Ok(formatted) = std::fs::read_to_string(&abs_for_read) else {
                return;
            };
            let _ = workbench.update(cx, |workbench, cx| {
                workbench.agent_chat.changes.record(&path_for_tracker, None, Some(formatted));
                workbench.agent_refresh_changes();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn agent_resolve_approval(&mut self, decision: Decision, cx: &mut Context<Self>) {
        if let Some(pending) = self.agent_chat.pending_approval.take() {
            pending.resolve(decision);
            self.agent_chat.status = if decision == Decision::Deny { "Denied".into() } else { "Running…".into() };
        }
        cx.notify();
    }

    pub(super) fn agent_stop(&mut self, cx: &mut Context<Self>) {
        let was_running = self.agent_chat.cancel.is_some()
            || super::agent_chat::agent_running_latch()
            || self.agent_chat.run_state.is_active();
        if !was_running {
            cx.notify();
            return;
        }
        if let Some(pause) = &self.agent_chat.pause {
            pause.resume();
        }
        // Invalidate this turn so late worker events cannot revive "Running".
        self.agent_chat.turn_epoch = self.agent_chat.turn_epoch.wrapping_add(1);
        // Signal the worker, then drop the UI handles immediately so Stop feels instant.
        if let Some(cancel) = self.agent_chat.cancel.take() {
            let _ = cancel.send(true);
        }
        self.agent_chat.pause = None;
        super::agent_chat::force_agent_stopped(self);
        // A pending question would hold the loop; answering it lets the run end.
        if let Some(pending) = self.agent_chat.pending_approval.take() {
            pending.resolve(Decision::Deny);
        }
        self.flush_streaming_assistant();
        let already_noted = self
            .agent_chat
            .lines
            .iter()
            .rev()
            .take(3)
            .any(|line| line.role.as_ref() == "system" && line.text.as_ref().contains("Stopped"));
        if !already_noted {
            self.agent_chat.lines.push(super::agent_chat::ChatLine {
                role: "system".into(),
                text: "Stopped. Changes made so far are kept; review them below.".into(),
                ..Default::default()
            });
        }
        self.agent_chat.status = "Stopped".into();
        self.agent_chat.run_state = agent_core::AgentRunState::Cancelled;
        self.agent_chat.orca.force_idle();
        self.scroll_agent_chat_to_bottom();
        cx.notify();
    }

    pub(super) fn agent_toggle_pause(&mut self, cx: &mut Context<Self>) {
        if let Some(pause) = &self.agent_chat.pause {
            if pause.is_paused() {
                pause.resume();
                self.agent_chat.run_state = agent_core::AgentRunState::Thinking;
                self.agent_chat.status = "Resuming…".into();
                self.agent_chat.orca.on_resumed();
            } else {
                pause.pause();
                self.agent_chat.run_state = agent_core::AgentRunState::Paused;
                self.agent_chat.status = "Paused".into();
                self.agent_chat.orca.on_paused();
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

    pub(super) fn agent_accept_hunk(&mut self, relative: &str, hunk_index: usize, cx: &mut Context<Self>) {
        match self.agent_chat.changes.accept_hunk(relative, hunk_index) {
            Ok(None) => {
                self.agent_chat.expanded_hunk_files.remove(relative);
            }
            Ok(Some(_)) => {}
            Err(message) => self.notify_error(message),
        }
        self.agent_refresh_changes();
        cx.notify();
    }

    pub(super) fn agent_revert_hunk(&mut self, relative: &str, hunk_index: usize, cx: &mut Context<Self>) {
        let Some(root) = self.agent_workspace_root() else { return };
        match self.agent_chat.changes.revert_hunk(&root, relative, hunk_index) {
            Ok(None) => {
                self.agent_chat.expanded_hunk_files.remove(relative);
                self.agent_chat.lines.push(ChatLine {
                    role: "system".into(),
                    text: format!("Reverted hunk #{} in `{relative}` (all changes reverted).", hunk_index + 1).into(),
                    ..Default::default()
                });
            }
            Ok(Some(_)) => {
                self.agent_chat.lines.push(ChatLine {
                    role: "system".into(),
                    text: format!("Reverted hunk #{} in `{relative}`.", hunk_index + 1).into(),
                    ..Default::default()
                });
            }
            Err(message) => self.notify_error(message),
        }
        self.agent_refresh_changes();
        cx.notify();
    }

    /// Ensures `(original_side, modified_side)` text models exist in `self.editors` for native `DiffEditor` / `MultiDiffEditor`.
    fn prepare_agent_diff_sides(&mut self, relative: &str, cx: &mut Context<Self>) -> Option<(Side, Side)> {
        let root = self.agent_workspace_root()?;
        let (before, after) = self.agent_chat.changes.snapshot(relative).or_else(|| {
            let disk = std::fs::read_to_string(root.join(relative)).ok();
            disk.map(|d| (Some(d.clone()), Some(d)))
        })?;
        let before_text = before.unwrap_or_default();
        let orig_vpath = std::path::PathBuf::from(format!("/{:016x}/{relative}", hash_str(&before_text)));
        if self.editors.model(AGENT_ORIG_SCHEME, &orig_vpath).is_none() {
            let doc = TextDocument::from_text(
                AGENT_ORIG_SCHEME,
                &orig_vpath,
                &before_text,
                "utf8".into(),
                None,
                &self.languages,
                &self.settings.lock().unwrap(),
            );
            self.editors.open_model(doc);
        }
        let orig_side = Side {
            scheme: AGENT_ORIG_SCHEME.into(),
            path: orig_vpath,
        };

        let disk_path = root.join(relative);
        let mod_side = if disk_path.is_file() {
            let file_uri = uri_value("file", &disk_path);
            if self.editors.model("file", &disk_path).is_none() {
                let _ = self.try_open_document(&file_uri, &Value::Null, &Value::Null, false, cx);
            }
            Side {
                scheme: "file".into(),
                path: disk_path,
            }
        } else {
            let after_text = after.unwrap_or_default();
            let after_vpath = std::path::PathBuf::from(format!("/{:016x}/{relative}", hash_str(&after_text)));
            if self.editors.model(AGENT_AFTER_SCHEME, &after_vpath).is_none() {
                let doc = TextDocument::from_text(
                    AGENT_AFTER_SCHEME,
                    &after_vpath,
                    &after_text,
                    "utf8".into(),
                    None,
                    &self.languages,
                    &self.settings.lock().unwrap(),
                );
                self.editors.open_model(doc);
            }
            Side {
                scheme: AGENT_AFTER_SCHEME.into(),
                path: after_vpath,
            }
        };
        Some((orig_side, mod_side))
    }

    /// Opens a single agent-modified file in VSRustium's native side-by-side `DiffEditor`.
    pub(super) fn agent_open_diff(&mut self, relative: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some((orig_side, mod_side)) = self.prepare_agent_diff_sides(&relative, cx) else {
            self.agent_open_change(relative, window, cx);
            return;
        };
        let label = format!("{relative} (Orca Agent Diff)");
        self.show_diff_editor(orig_side, mod_side, Some(label), None, &json!({ "pinned": false }), window, cx);
        cx.notify();
    }

    /// Opens ALL pending agent-modified files together in VSRustium's native `MultiDiffEditor`.
    pub(super) fn agent_open_multi_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let list = self.agent_chat.changes.list();
        if list.is_empty() {
            self.notify(Notification::new(Severity::Info, "No pending Orca Agent file changes to review."));
            return;
        }
        let mut resources = Vec::with_capacity(list.len());
        for item in &list {
            if let Some((orig, modified)) = self.prepare_agent_diff_sides(&item.path, cx) {
                resources.push(json!({
                    "originalUri": uri_value(&orig.scheme, &orig.path),
                    "modifiedUri": uri_value(&modified.scheme, &modified.path),
                }));
            }
        }
        if resources.is_empty() {
            return;
        }
        let options = json!({
            "multiDiffSourceUri": {
                "scheme": "orca-agent-review",
                "path": format!("/{}", self.agent_chat.session_id),
            },
            "title": format!("Orca Agent Review ({} file{})", resources.len(), if resources.len() == 1 { "" } else { "s" }),
            "resources": resources,
        });
        drop(self.execute_command("_workbench.openMultiDiffEditor", vec![options], window, cx));
    }
}
