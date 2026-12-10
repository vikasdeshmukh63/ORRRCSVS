//! ORRRCSVS overlay Phase 4: editor integration — inline edit (Cmd-K style), @file context, checkpoints.
//! Thin Workbench hooks over in-process `agent-core`.

use std::path::PathBuf;
use std::thread;

use agent_core::{AgentEvent, AgentLoop, CheckpointStore, LoopConfig, Message, Role, ToolRegistry};
use futures::StreamExt;
use gpui::{Context, Window};
use serde_json::Value;
use tokio::sync::{broadcast, watch};

use super::Workbench;
use super::agent_chat::{ChatLine, PendingInlineGhost};
use super::agent_settings;
use crate::command_palette::MenuItem as PaletteItem;
use crate::commands::Outcome;
use crate::editor::injected_text::{InjectedText, InjectionOwner, WrapWidth};
use crate::editor::{EditReason, Position, Selection};
use crate::notifications::{Notification, Severity};
use crate::quick_input::{Kind, QuickInput};

pub(crate) const INLINE_EDIT_COMMAND: &str = "orr.workbench.action.inlineEdit";
pub(crate) const INLINE_COMPLETE_COMMAND: &str = "orr.workbench.action.inlineComplete";
pub(crate) const ACCEPT_INLINE_COMPLETE_COMMAND: &str = "orr.workbench.action.acceptAgentInlineComplete";
pub(crate) const DISMISS_INLINE_COMPLETE_COMMAND: &str = "orr.workbench.action.dismissAgentInlineComplete";
pub(crate) const ATTACH_FILE_COMMAND: &str = "orr.workbench.action.attachActiveFileToAgent";
pub(crate) const RESTORE_CHECKPOINT_COMMAND: &str = "orr.workbench.action.restoreAgentCheckpoint";

impl Workbench {
    pub(super) fn register_agent_editor(&mut self) {
        self.commands.register(INLINE_EDIT_COMMAND, |workbench, _, window, cx| {
            workbench.prompt_inline_edit(window, cx);
            Outcome::done()
        });
        self.commands.register(INLINE_COMPLETE_COMMAND, |workbench, _, window, cx| {
            workbench.run_inline_complete(window, cx);
            Outcome::done()
        });
        self.commands.register(ACCEPT_INLINE_COMPLETE_COMMAND, |workbench, _, _, cx| {
            workbench.accept_agent_inline_ghost(cx);
            Outcome::done()
        });
        self.commands.register(DISMISS_INLINE_COMPLETE_COMMAND, |workbench, _, _, cx| {
            workbench.dismiss_agent_inline_ghost(cx);
            Outcome::done()
        });
        self.commands.register(ATTACH_FILE_COMMAND, |workbench, _, window, cx| {
            workbench.attach_active_file_to_agent(window, cx);
            Outcome::done()
        });
        self.commands.register(RESTORE_CHECKPOINT_COMMAND, |workbench, _, window, cx| {
            workbench.prompt_restore_checkpoint(window, cx);
            Outcome::done()
        });

        for item in [
            inline_edit_palette_item(),
            inline_complete_palette_item(),
            accept_inline_complete_palette_item(),
            dismiss_inline_complete_palette_item(),
            attach_file_palette_item(),
            restore_checkpoint_palette_item(),
        ] {
            if !self.quick_access.menu.iter().any(|existing| existing.id == item.id) {
                self.quick_access.menu.push(item);
            }
        }
    }

    /// Active editor path + selection text for agent context (B3).
    pub(super) fn agent_editor_context(&self) -> Option<EditorAgentContext> {
        let editor = self.editors.active()?;
        let path = editor.document().path.clone();
        let selection = editor.selection();
        let lines = &editor.document().lines;
        let selected = if selection.is_empty() {
            String::new()
        } else {
            selection_text(lines, selection)
        };
        let relative = self
            .workspace()
            .and_then(|workspace| workspace.folders.first())
            .and_then(|folder| path.strip_prefix(&folder.path).ok())
            .map(|p| p.display().to_string().replace('\\', "/"))
            .unwrap_or_else(|| path.display().to_string().replace('\\', "/"));
        Some(EditorAgentContext {
            absolute: path,
            relative,
            selection,
            selected_text: selected,
            line_count: lines.len(),
        })
    }

    fn attach_active_file_to_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.agent_editor_context() else {
            self.notify_error("Open a file to attach.");
            return;
        };
        let mention = format!("@{}", ctx.relative);
        self.open_agent_panel(window, cx);
        self.agent_chat.lines.push(ChatLine {
            role: "system".into(),
            text: format!("Attached {mention} ({} lines). Continue in the panel composer.", ctx.line_count).into(),
..Default::default()
});
        // Prefill the in-panel composer (right AuxiliaryBar) — not center QuickInput.
        self.edit_agent_chat_input(
            |input| {
                input.set_value(format!("{mention} "));
            },
            window,
            cx,
        );
        self.focus_agent_chat_input(window, cx);
        cx.notify();
    }

    /// Ghost-text completion at the caret (B2). Uses the configured provider; shows InjectedText until Tab / Accept.
    fn run_inline_complete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.agent_editor_context() else {
            self.notify_error("Open a file to complete.");
            return;
        };
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a folder before inline complete.");
            return;
        };
        let editor = match self.editors.active() {
            Some(editor) => editor,
            None => return,
        };
        let caret = editor.selection().start();
        let prefix: String = editor
            .document()
            .lines
            .get(caret.line)
            .map(|line| line.chars().take(caret.column).collect())
            .unwrap_or_default();
        let suffix: String = editor
            .document()
            .lines
            .get(caret.line)
            .map(|line| line.chars().skip(caret.column).collect())
            .unwrap_or_default();
        let nearby: String = editor
            .document()
            .lines
            .iter()
            .skip(caret.line.saturating_sub(12))
            .take(24)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");

        self.open_agent_panel(window, cx);
        self.agent_chat.status = "Inline complete…".into();
        cx.notify();

        let user_home = self.agent_user_home(cx);
        if let Err(message) = agent_settings::resolve_agent_runtime(&user_home) {
            self.notify_error(&message);
            self.open_agent_settings(window, cx);
            return;
        }
        let relative = ctx.relative.clone();
        let absolute = ctx.absolute.clone();
        let (ui_tx, mut ui_rx) = futures::channel::mpsc::unbounded::<Result<String, String>>();

        thread::Builder::new()
            .name("orca-inline-complete".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build() {
                    Ok(rt) => rt,
                    Err(error) => {
                        let _ = ui_tx.unbounded_send(Err(error.to_string()));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let (settings, provider) = match agent_settings::resolve_agent_runtime(&user_home) {
                        Ok(runtime) => runtime,
                        Err(message) => {
                            let _ = ui_tx.unbounded_send(Err(message));
                            return;
                        }
                    };
                    let prompt = if settings.use_mock {
                        format!("INLINE_COMPLETE\n<<<\n{prefix}|{suffix}\n>>>")
                    } else {
                        format!(
                            "Continue the code at the caret in `{relative}`. Reply with ONLY the text to insert at the caret (no fences, no explanation).\nPrefix: `{prefix}`\nSuffix: `{suffix}`\nContext:\n```\n{nearby}\n```"
                        )
                    };
                    let mut config = LoopConfig::new(&root);
                    config.set_mode(agent_core::AgentMode::Ask);
                    config.model = settings.model.clone();
                    config.auto_checkpoint = false;
                    config.verify_edits = false;
                    config.hooks = agent_core::HookRunner::default();
                    let agent = AgentLoop::new(provider, ToolRegistry::mvp(), config);
                    let (_c, cancel) = watch::channel(false);
                    let (events_tx, mut events_rx) = broadcast::channel(64);
                    let messages = vec![Message::text(Role::User, prompt)];
                    let forward = async {
                        let mut text = String::new();
                        while let Ok(event) = events_rx.recv().await {
                            match event {
                                AgentEvent::Token { text: token } => text.push_str(&token),
                                AgentEvent::Assistant { message } => {
                                    if text.is_empty() {
                                        text = message.plain_text();
                                    }
                                }
                                AgentEvent::Done { .. } => break,
                                AgentEvent::Error { message } => return Err(message),
                                _ => {}
                            }
                        }
                        Ok(text)
                    };
                    let run = agent.run(messages, cancel, events_tx);
                    let (result, forwarded) = tokio::join!(run, forward);
                    match (result, forwarded) {
                        (Ok(_), Ok(text)) => {
                            let _ = ui_tx.unbounded_send(Ok(strip_fences(&text)));
                        }
                        (Err(error), _) => {
                            let _ = ui_tx.unbounded_send(Err(error.to_string()));
                        }
                        (_, Err(error)) => {
                            let _ = ui_tx.unbounded_send(Err(error));
                        }
                    }
                });
            })
            .expect("spawn inline complete");

        cx.spawn_in(window, async move |workbench, cx| {
            let outcome = ui_rx.next().await;
            let _ = workbench.update(cx, |workbench, cx| {
                match outcome {
                    Some(Ok(insertion)) if !insertion.trim().is_empty() => {
                        let caret = workbench
                            .editors
                            .active()
                            .filter(|editor| editor.document().path == absolute)
                            .map(|editor| editor.selection().start());
                        if let Some(start) = caret {
                            workbench.show_agent_inline_ghost(PendingInlineGhost {
                                path: absolute,
                                line: start.line,
                                column: start.column,
                                text: insertion,
                            }, cx);
                            workbench.agent_chat.status = "Inline complete ready — Tab to accept, Esc to dismiss".into();
                            workbench.notify(Notification::new(Severity::Info, "Inline completion ready (Tab accepts)."));
                        }
                    }
                    Some(Ok(_)) => workbench.agent_chat.status = "Inline complete empty".into(),
                    Some(Err(error)) => {
                        workbench.agent_chat.lines.push(ChatLine {
                            role: "error".into(),
                            text: error.into(),
                            ..Default::default()
                        });
                        workbench.agent_chat.status = "Inline complete failed".into();
                    }
                    None => workbench.agent_chat.status = "Inline complete cancelled".into(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn show_agent_inline_ghost(&mut self, ghost: PendingInlineGhost, cx: &mut Context<Self>) {
        self.dismiss_agent_inline_ghost(cx);
        let injections = agent_ghost_injections(&ghost);
        if let Some(editor) = self.editors.active_mut().filter(|editor| editor.document().path == ghost.path) {
            editor.set_injected_text(InjectionOwner::GhostText, injections);
        }
        self.agent_chat.pending_inline_ghost = Some(ghost);
        cx.notify();
    }

    pub(super) fn accept_agent_inline_ghost(&mut self, cx: &mut Context<Self>) {
        let Some(ghost) = self.agent_chat.pending_inline_ghost.take() else {
            return;
        };
        if let Some(editor) = self.editors.active_mut().filter(|editor| editor.document().path == ghost.path) {
            editor.set_injected_text(InjectionOwner::GhostText, Vec::new());
            let start = Position::new(ghost.line, ghost.column);
            let _ = editor.execute_edits(
                vec![(start, start, ghost.text, false)],
                Some(vec![Selection::caret(start)]),
                EditReason::Unknown("orca.inlineComplete"),
            );
            self.agent_chat.status = "Inline complete applied".into();
            self.notify(Notification::new(Severity::Info, "Inline completion inserted."));
        }
        cx.notify();
    }

    pub(super) fn dismiss_agent_inline_ghost(&mut self, cx: &mut Context<Self>) {
        if self.agent_chat.pending_inline_ghost.take().is_some() {
            if let Some(editor) = self.editors.active_mut() {
                editor.set_injected_text(InjectionOwner::GhostText, Vec::new());
            }
            self.agent_chat.status = "Inline complete dismissed".into();
            cx.notify();
        }
    }


    fn prompt_inline_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.agent_editor_context() else {
            self.notify_error("Select text in an editor first.");
            return;
        };
        if ctx.selected_text.is_empty() {
            self.notify_error("Select the code to edit (Cmd/Ctrl-K style).");
            return;
        }
        let mut input = QuickInput::new(0, Kind::InputBox);
        input.placeholder = Some("Instruction for this selection…".into());
        input.prompt = Some(format!("Inline Edit · {}", ctx.relative).into());
        let reply = self.ask_input(input, window, cx);
        let snapshot = ctx;
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(Value::String(instruction))) = reply.await else { return };
            if instruction.trim().is_empty() {
                return;
            }
            let _ = workbench.update_in(cx, |workbench, window, cx| workbench.run_inline_edit(snapshot, instruction, window, cx));
        })
        .detach();
    }

    fn run_inline_edit(&mut self, ctx: EditorAgentContext, instruction: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a folder before inline edit.");
            return;
        };

        self.open_agent_panel(window, cx);
        self.agent_chat.lines.push(ChatLine {
            role: "you".into(),
            text: format!("Inline edit `{}`: {instruction}", ctx.relative).into(),
..Default::default()
});
        self.agent_chat.status = "Inline edit…".into();
        cx.notify();

        let user_home = self.agent_user_home(cx);
        if let Err(message) = agent_settings::resolve_agent_runtime(&user_home) {
            self.notify_error(&message);
            self.open_agent_settings(window, cx);
            return;
        }
        let selection_text = ctx.selected_text.clone();
        let relative = ctx.relative.clone();
        let relative_ui = relative.clone();
        let selection = ctx.selection;
        let absolute = ctx.absolute.clone();

        let (ui_tx, mut ui_rx) = futures::channel::mpsc::unbounded::<Result<String, String>>();

        thread::Builder::new()
            .name("orca-inline-edit".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build() {
                    Ok(rt) => rt,
                    Err(error) => {
                        let _ = ui_tx.unbounded_send(Err(error.to_string()));
                        return;
                    }
                };
                runtime.block_on(async move {
                    // Checkpoint the file before rewriting.
                    let store = CheckpointStore::in_workspace(&root);
                    let _ = store.create(format!("before inline edit {relative}"), &[relative.clone()]).await;

                    let (settings, provider) = match agent_settings::resolve_agent_runtime(&user_home) {
                        Ok(runtime) => runtime,
                        Err(message) => {
                            let _ = ui_tx.unbounded_send(Err(message));
                            return;
                        }
                    };

                    let prompt = if settings.use_mock {
                        format!("INLINE_EDIT {instruction}\n<<<\n{selection_text}\n>>>")
                    } else {
                        format!(
                            "You are editing a selection in `{relative}`. Instruction: {instruction}\nReply with ONLY the replacement text for the selection, no markdown fences.\n\nSelection:\n{selection_text}"
                        )
                    };

                    let mut config = LoopConfig::new(&root);
                    config.set_mode(agent_core::AgentMode::Agent);
                    config.model = settings.model.clone();
                    config.auto_checkpoint = false;
                    let agent = AgentLoop::new(provider, ToolRegistry::mvp(), config);
                    let (_c, cancel) = watch::channel(false);
                    let (events_tx, mut events_rx) = broadcast::channel(64);
                    let messages = vec![Message::text(Role::User, prompt)];

                    let forward = async {
                        let mut text = String::new();
                        while let Ok(event) = events_rx.recv().await {
                            match event {
                                AgentEvent::Token { text: token } => text.push_str(&token),
                                AgentEvent::Assistant { message } => {
                                    if text.is_empty() {
                                        text = message.plain_text();
                                    }
                                }
                                AgentEvent::Done { .. } => break,
                                AgentEvent::Error { message } => return Err(message),
                                _ => {}
                            }
                        }
                        Ok(text)
                    };

                    let run = agent.run(messages, cancel, events_tx);
                    let (result, forwarded) = tokio::join!(run, forward);
                    match (result, forwarded) {
                        (Ok(_), Ok(text)) => {
                            let _ = ui_tx.unbounded_send(Ok(strip_fences(&text)));
                        }
                        (Err(error), _) => {
                            let _ = ui_tx.unbounded_send(Err(error.to_string()));
                        }
                        (_, Err(error)) => {
                            let _ = ui_tx.unbounded_send(Err(error));
                        }
                    }
                });
            })
            .expect("spawn inline edit");

        cx.spawn_in(window, async move |workbench, cx| {
            let outcome = ui_rx.next().await;
            let _ = workbench.update(cx, |workbench, cx| {
                match outcome {
                    Some(Ok(replacement)) => {
                        if let Some(editor) = workbench.editors.active_mut() {
                            // Ensure we still edit the same buffer path.
                            if editor.document().path == absolute {
                                let start = selection.start();
                                let end = selection.end();
                                let change = editor.execute_edits(
                                    vec![(start, end, replacement.clone(), false)],
                                    Some(vec![Selection::caret(start)]),
                                    EditReason::Unknown("orca.inlineEdit"),
                                );
                                if change.is_some() {
                                    workbench.agent_chat.lines.push(ChatLine {
                                        role: "agent".into(),
                                        text: format!("Applied inline edit to `{relative_ui}` ({} chars).", replacement.len()).into(),
..Default::default()
});
                                    workbench.agent_chat.status = "Inline edit applied".into();
                                    workbench.notify(Notification::new(Severity::Info, "Inline edit applied."));
                                } else {
                                    workbench.agent_chat.lines.push(ChatLine {
                                        role: "error".into(),
                                        text: "Editor rejected the edit.".into(),
..Default::default()
});
                                }
                            } else {
                                workbench.notify_error("Active editor changed; inline edit cancelled.");
                            }
                        }
                    }
                    Some(Err(error)) => {
                        workbench.agent_chat.lines.push(ChatLine { role: "error".into(), text: error.into(), ..Default::default() });
                        workbench.agent_chat.status = "Inline edit failed".into();
                    }
                    None => {
                        workbench.agent_chat.status = "Inline edit cancelled".into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn prompt_restore_checkpoint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else {
            self.notify_error("Open a folder to restore a checkpoint.");
            return;
        };
        let store = CheckpointStore::in_workspace(root.clone());
        cx.spawn_in(window, async move |workbench, cx| {
            let list = match store.list().await {
                Ok(list) => list,
                Err(error) => {
                    let _ = workbench.update(cx, |workbench, _| workbench.notify_error(error.to_string()));
                    return;
                }
            };
            if list.is_empty() {
                let _ = workbench.update(cx, |workbench, _| workbench.notify(Notification::new(Severity::Info, "No agent checkpoints yet.")));
                return;
            }
            let picks: Vec<(String, String)> = list
                .iter()
                .take(20)
                .map(|meta| {
                    let git_tag = match (&meta.git_branch, &meta.git_head) {
                        (Some(b), Some(h)) => format!(" [{b} @ {h}]"),
                        (_, Some(h)) => format!(" [@ {h}]"),
                        _ => String::new(),
                    };
                    (
                        meta.id.to_string(),
                        format!("{}{} ({} file{})", meta.label, git_tag, meta.files.len(), if meta.files.len() == 1 { "" } else { "s" }),
                    )
                })
                .collect();
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                let mut input = QuickInput::new(0, Kind::QuickPick);
                input.placeholder = Some("Restore checkpoint…".into());
                input.set_items(
                    picks
                        .iter()
                        .enumerate()
                        .map(|(index, (_, label))| {
                            crate::quick_input::Entry::Item(crate::quick_input::Item {
                                handle: index as i64,
                                label: label.clone().into(),
                                ..crate::quick_input::Item::default()
                            })
                        })
                        .collect(),
                );
                let reply = workbench.choose(input, window, cx);
                let picks = picks;
                let store = CheckpointStore::in_workspace(root);
                cx.spawn_in(window, async move |workbench, cx| {
                    let Ok(Ok(Value::Number(handle))) = reply.await else { return };
                    let Some(index) = handle.as_u64().map(|n| n as usize) else { return };
                    let Some((id, label)) = picks.get(index).cloned() else { return };
                    let Ok(id) = id.parse::<agent_core::CheckpointId>() else { return };
                    match store.restore_checked(&id, false).await {
                        Ok(_) => {
                            let _ = workbench.update(cx, |workbench, cx| {
                                workbench.agent_chat.lines.push(ChatLine {
                                    role: "system".into(),
                                    text: format!("Restored checkpoint: {label}").into(),
..Default::default()
});
                                workbench.notify(Notification::new(Severity::Info, format!("Restored {label}")));
                                cx.notify();
                            });
                        }
                        Err(error) => {
                            let _ = workbench.update(cx, |workbench, _| workbench.notify_error(error.to_string()));
                        }
                    }
                })
                .detach();
            });
        })
        .detach();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct EditorAgentContext {
    pub absolute: PathBuf,
    pub relative: String,
    pub selection: Selection,
    pub selected_text: String,
    pub line_count: usize,
}

fn selection_text(lines: &[String], selection: Selection) -> String {
    let (start, end) = (selection.start(), selection.end());
    if start.line >= lines.len() {
        return String::new();
    }
    let mut text = String::new();
    for line in start.line..=end.line.min(lines.len().saturating_sub(1)) {
        let chars: Vec<char> = lines[line].chars().collect();
        let from = if line == start.line { start.column.min(chars.len()) } else { 0 };
        let to = if line == end.line { end.column.min(chars.len()) } else { chars.len() };
        text.extend(&chars[from..to]);
        if line != end.line {
            text.push('\n');
        }
    }
    text
}

fn strip_fences(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest.strip_prefix("rust").or_else(|| rest.strip_prefix("ts")).or_else(|| rest.strip_prefix("js")).unwrap_or(rest);
        let rest = rest.trim_start_matches('\n');
        if let Some(body) = rest.strip_suffix("```") {
            return body.trim().to_owned();
        }
    }
    trimmed.to_owned()
}

fn inline_edit_palette_item() -> PaletteItem {
    PaletteItem {
        id: INLINE_EDIT_COMMAND.into(),
        title: "Inline Edit Selection".into(),
        category: Some("Orca".into()),
        description: Some("Rewrite the selected editor text with an instruction (Cmd-K style)".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn inline_complete_palette_item() -> PaletteItem {
    PaletteItem {
        id: INLINE_COMPLETE_COMMAND.into(),
        title: "Inline Complete at Caret".into(),
        category: Some("Orca".into()),
        description: Some("Show a ghost-text continuation at the caret (Tab accepts)".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn accept_inline_complete_palette_item() -> PaletteItem {
    PaletteItem {
        id: ACCEPT_INLINE_COMPLETE_COMMAND.into(),
        title: "Accept Agent Inline Complete".into(),
        category: Some("Orca".into()),
        description: Some("Insert the pending ghost-text completion at the caret".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn dismiss_inline_complete_palette_item() -> PaletteItem {
    PaletteItem {
        id: DISMISS_INLINE_COMPLETE_COMMAND.into(),
        title: "Dismiss Agent Inline Complete".into(),
        category: Some("Orca".into()),
        description: Some("Clear the pending ghost-text completion".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn agent_ghost_injections(ghost: &PendingInlineGhost) -> Vec<InjectedText> {
    let mut injections = Vec::new();
    let mut line = ghost.line;
    let mut column = ghost.column;
    for (index, piece) in ghost.text.split('\n').enumerate() {
        if index > 0 {
            line += 1;
            column = 0;
        }
        if piece.is_empty() && index + 1 < ghost.text.split('\n').count() {
            // Keep empty lines as a newline-only ghost segment on the next line start.
            continue;
        }
        if piece.is_empty() {
            continue;
        }
        injections.push(InjectedText {
            position: Position::new(line, column),
            columns: piece.chars().count() as f32,
            content: piece.to_owned(),
            wrap: WrapWidth::Chars,
            owner: InjectionOwner::GhostText,
            id: injections.len(),
            at_range_start: false,
        });
        column += piece.chars().count();
    }
    injections
}

fn attach_file_palette_item() -> PaletteItem {
    PaletteItem {
        id: ATTACH_FILE_COMMAND.into(),
        title: "Attach Active File to Agent".into(),
        category: Some("Orca".into()),
        description: Some("Add @file context from the active editor into Agent chat".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

fn restore_checkpoint_palette_item() -> PaletteItem {
    PaletteItem {
        id: RESTORE_CHECKPOINT_COMMAND.into(),
        title: "Restore Agent Checkpoint".into(),
        category: Some("Orca".into()),
        description: Some("Rewind files to a snapshot taken before an agent edit".into()),
        when: None,
        precondition: None,
        source: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_markdown_fences() {
        assert_eq!(strip_fences("```rust\nfn a() {}\n```"), "fn a() {}");
        assert_eq!(strip_fences("plain"), "plain");
    }

    #[test]
    fn palette_ids() {
        assert_eq!(inline_edit_palette_item().id, INLINE_EDIT_COMMAND);
        assert_eq!(attach_file_palette_item().id, ATTACH_FILE_COMMAND);
    }
}
