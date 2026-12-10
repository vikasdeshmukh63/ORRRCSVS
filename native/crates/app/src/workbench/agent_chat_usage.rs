//! Context Usage: how much of the model's context window the chat fills, by kind, as Cursor's popover shows it.
//! The running loop reports it before every request; before the first message it is estimated from the system prompt
//! and the tool schemas alone.

use agent_core::{AgentSettings, ContextAssembler, ContextUsage, Message, Role, ToolRegistry, TurnHints, measure_context};
use gpui::{Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement, Rgba, SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px, relative, rgb};

use super::Workbench;

pub(super) const SHOW_CONTEXT_USAGE_COMMAND: &str = "orr.workbench.action.showAgentContextUsage";

/// `950`, `3.2K`, `300K`, `1.2M`.
pub(super) fn format_tokens(tokens: usize) -> String {
    let short = |value: f64, unit: &str| {
        let text = format!("{value:.1}");
        format!("{}{unit}", text.strip_suffix(".0").unwrap_or(&text))
    };
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..1_000_000 => short(tokens as f64 / 1_000.0, "K"),
        _ => short(tokens as f64 / 1_000_000.0, "M"),
    }
}

/// The colour of a kind of context in the bar and the list.
fn category_color(key: &str) -> Rgba {
    rgb(match key {
        "system" => 0x8b949e,
        "tools" => 0xa855f7,
        "rules" => 0xa3e635,
        "files" => 0xf59e0b,
        _ => 0x6dbb8f,
    })
}

impl Workbench {
    /// Open or close the popover; opening it before the first message measures the empty chat.
    pub(super) fn toggle_agent_context_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_chat.usage_open = !self.agent_chat.usage_open;
        if self.agent_chat.usage_open && self.agent_chat.usage.is_none() {
            self.estimate_agent_context_usage(window, cx);
        }
        cx.notify();
    }

    /// What a first message would fill: the system prompt (rules, environment) and the tool schemas of the mode.
    fn estimate_agent_context_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace().and_then(|workspace| workspace.folders.first().map(|folder| folder.path.clone())) else { return };
        let user_home = self.agent_user_home(cx);
        let mode = self.agent_chat.mode.to_core();
        let (tx, rx) = futures::channel::oneshot::channel::<ContextUsage>();
        let spawned = std::thread::Builder::new().name("orca-agent-usage".into()).spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
            runtime.block_on(async move {
                let settings = AgentSettings::load(&user_home);
                let hints = TurnHints { mode: Some(mode), ..TurnHints::default() };
                let system = ContextAssembler::new(&root, settings.context_token_budget).assemble_with_hints(&hints).await.map(|assembled| assembled.system).unwrap_or_default();
                let tools = ToolRegistry::mvp().definitions_for(mode);
                let _ = tx.send(measure_context(&[Message::text(Role::System, system)], &tools, settings.effective_context_window()));
            });
        });
        if spawned.is_err() {
            return;
        }
        cx.spawn_in(window, async move |workbench, cx| {
            if let Ok(usage) = rx.await {
                let _ = workbench.update(cx, |workbench, cx| {
                    // A turn that started meanwhile reports the real figure; keep that one.
                    if workbench.agent_chat.usage.is_none() {
                        workbench.agent_chat.usage = Some(usage);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// The gauge in the chat input: a pie icon and how full the context is.
    pub(super) fn render_agent_usage_button(&self, fg: Rgba, muted: Rgba, cx: &mut Context<Self>) -> gpui::AnyElement {
        let hover_bg = self.color("toolbar.hoverBackground");
        let percent = self.agent_chat.usage.as_ref().map(|usage| (usage.fraction() * 100.0).round() as usize);
        let tint = match percent {
            Some(percent) if percent >= 90 => self.color("errorForeground"),
            Some(percent) if percent >= 70 => self.color("editorWarning.foreground"),
            _ => muted,
        };
        div()
            .id("agent-context-usage")
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.))
            .pr(px(4.))
            .rounded(px(5.))
            .cursor_pointer()
            .when(self.agent_chat.usage_open, |button| button.bg(Rgba { a: 0.16, ..fg }))
            .hover(|style| style.bg(hover_bg))
            .tooltip(self.title_tooltip("Show Context Usage".to_owned()))
            .child(self.icon("pie-chart", 22., 13., tint))
            .when_some(percent, |button, percent| button.child(div().text_size(px(10.)).text_color(tint).child(format!("{percent}%"))))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|workbench, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    workbench.toggle_agent_context_usage(window, cx);
                }),
            )
            .into_any_element()
    }

    /// The popover above the input: percent full, tokens used of the window, a bar by kind and the list of kinds.
    pub(super) fn render_agent_context_usage(&self, fg: Rgba, muted: Rgba, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.agent_chat.usage_open {
            return None;
        }
        let hover_bg = self.color("toolbar.hoverBackground");
        let close = div()
            .id("agent-context-usage-close")
            .px(px(6.))
            .rounded(px(4.))
            .cursor_pointer()
            .text_size(px(13.))
            .text_color(muted)
            .hover(|style| style.bg(hover_bg).text_color(fg))
            .tooltip(self.title_tooltip("Hide Context Usage".to_owned()))
            .child("—")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|workbench, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    workbench.agent_chat.usage_open = false;
                    cx.notify();
                }),
            );
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .child(div().text_size(px(13.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(fg).child("Context Usage"))
            .child(close);
        let mut card = div()
            .flex_none()
            .mx(px(10.))
            .mt(px(6.))
            .px(px(12.))
            .py(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(self.color("input.border"))
            .bg(self.color("input.background"))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(header);

        let Some(usage) = &self.agent_chat.usage else {
            return Some(card.child(div().text_size(px(12.)).text_color(muted).child("Measuring…")).into_any_element());
        };
        let used = usage.used();
        let percent = (usage.fraction() * 100.0).round() as usize;
        let summary = div()
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(12.))
            .child(div().text_color(fg).child(format!("{percent}% Full")))
            .child(div().text_color(muted).child(format!("~{} / {} Tokens", format_tokens(used), format_tokens(usage.limit))));
        let scale = usage.limit.max(used).max(1) as f32;
        let bar = div()
            .w_full()
            .h(px(6.))
            .rounded(px(3.))
            .overflow_hidden()
            .bg(Rgba { a: 0.14, ..fg })
            .flex()
            .gap(px(2.))
            .children(
                usage
                    .categories
                    .iter()
                    .filter(|category| category.tokens > 0)
                    .map(|category| div().h_full().w(relative((category.tokens as f32 / scale).max(0.004))).bg(category_color(&category.key))),
            );
        let rows = usage.categories.iter().map(|category| {
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .text_size(px(12.))
                .child(div().flex_none().size(px(10.)).rounded(px(2.)).bg(category_color(&category.key)))
                .child(div().flex_1().min_w_0().truncate().text_color(fg).child(SharedString::from(category.label.clone())))
                .child(div().flex_none().text_color(muted).child(format_tokens(category.tokens)))
        });
        card = card
            .child(summary)
            .child(bar)
            .child(div().flex().flex_col().gap(px(6.)).children(rows))
            .child(div().text_size(px(10.)).text_color(muted).child("Estimated at about 4 characters per token. Use Agent Settings → Model → Context Window (Detect) so this matches the model."));
        Some(card.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::format_tokens;

    #[test]
    fn tokens_read_like_the_cursor_gauge() {
        assert_eq!(format_tokens(950), "950");
        assert_eq!(format_tokens(3_200), "3.2K");
        assert_eq!(format_tokens(264_240), "264.2K");
        assert_eq!(format_tokens(300_000), "300K");
        assert_eq!(format_tokens(1_200_000), "1.2M");
    }
}
