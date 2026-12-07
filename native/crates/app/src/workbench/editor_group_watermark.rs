use gpui::{ClickEvent, Context, Div, Window, div, prelude::*, px};

use super::Workbench;
use super::agent_chat::OPEN_AGENT_COMMAND;

type Entry = (&'static str, &'static str);

/// Empty-editor tips under the Orca letterpress.
const TIP_ENTRIES: [Entry; 4] = [
    ("New Agent", OPEN_AGENT_COMMAND),
    ("Hide Terminal", "workbench.action.togglePanel"),
    ("Search Files", "workbench.action.quickOpen"),
    ("Maximize Chat", "workbench.action.toggleMaximizedAuxiliaryBar"),
];

impl Workbench {
    /// Shortcut tips under the empty group's letterpress. None when tips are off or no folder is open.
    pub(super) fn watermark_shortcuts(&self, group: u32, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        if !self.show_empty_folder_watermark() || self.setting("workbench.tips.enabled") == serde_json::json!(false) {
            return None;
        }
        let context = self.key_context(window);
        let muted = self.color("descriptionForeground");
        let hover = self.color("toolbar.hoverBackground");
        // Fixed-width rows: labels left, keys right — width kept modest so the gutter stays tight.
        let mut shortcuts = div().w(px(236.)).flex().flex_col().gap(px(12.));
        for (label, command) in self.watermark_entries(group) {
            let Some(keybinding) = self.keybindings.resolver.lookup_primary_keybinding(command, &context) else { continue };
            let keys = crate::keybindings::label(&keybinding.keybinding).replace('+', " + ");
            shortcuts = shortcuts.child(
                div()
                    .id(command)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(20.))
                    .h(px(28.))
                    .px(px(4.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|entry| entry.bg(hover))
                    .child(div().text_size(px(13.)).line_height(px(18.)).text_color(muted).whitespace_nowrap().child(label))
                    .child(div().text_size(px(13.)).line_height(px(18.)).text_color(muted).whitespace_nowrap().opacity(0.9).child(keys))
                    .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| drop(workbench.execute_command(command, vec![], window, cx)))),
            );
        }
        Some(shortcuts)
    }

    /// Tip rows for the empty editor group (before the keybinding filter drops unbound commands).
    pub(super) fn watermark_entries(&self, _group: u32) -> Vec<Entry> {
        TIP_ENTRIES.iter().filter(|entry| self.commands.get(entry.1).is_some()).copied().collect()
    }
}
