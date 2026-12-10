//! Chat voice controls + Speech Settings helpers (Speech Service host wiring).

use agent_speech::{SpeechActivity, VoiceGender, SYSTEM_PROVIDER_ID, VERBA_PROVIDER_ID, VERBA_SITE};
use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString, Styled, div, prelude::FluentBuilder, px,
};

use super::Workbench;

impl Workbench {
    pub(super) fn sync_speech_from_settings(&mut self, cx: &gpui::App) {
        let home = self.agent_user_home(cx);
        let settings = agent_core::AgentSettings::load(&home);
        self.agent_chat.speech.set_config(settings.speech.clone());
        self.agent_chat.speech_settings = settings.speech;
    }

    pub(super) fn persist_speech_settings(&mut self, cx: &gpui::App) {
        let home = self.agent_user_home(cx);
        let mut settings = agent_core::AgentSettings::load(&home);
        settings.speech = self.agent_chat.speech_settings.clone();
        settings.speech.clamp_speed();
        let _ = settings.save(&home);
        self.agent_chat.speech.set_config(settings.speech.clone());
    }

    /// Speak the last user-facing agent reply after a successful turn (host-side, not AgentLoop).
    pub(super) fn maybe_speak_last_agent_reply(&mut self, cx: &mut Context<Self>) {
        if self.is_motion_reduced() {
            return;
        }
        let text = self
            .agent_chat
            .lines
            .iter()
            .rev()
            .find(|line| line.role.as_ref() == "agent")
            .map(|line| line.text.to_string())
            .unwrap_or_default();
        if text.trim().is_empty() {
            return;
        }
        let agent_id = Some("foreground");
        match self.agent_chat.speech.speak_user_facing_reply(&text, agent_id) {
            Ok(true) => {
                self.agent_chat.orca.on_speaking("Speaking reply…");
                self.schedule_speech_activity_poll(cx);
            }
            Ok(false) => {}
            Err(agent_speech::SpeechError::SettingsDisabled | agent_speech::SpeechError::Muted) => {}
            Err(err) => {
                self.agent_chat.lines.push(super::agent_chat::ChatLine {
                    role: "system".into(),
                    text: format!("Speech: {err}").into(),
                    ..Default::default()
                });
            }
        }
    }

    pub(super) fn maybe_speak_notice(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.is_motion_reduced() {
            return;
        }
        match self.agent_chat.speech.speak_notice(text) {
            Ok(true) => {
                self.agent_chat.orca.on_speaking("Speaking notice…");
                self.schedule_speech_activity_poll(cx);
            }
            _ => {}
        }
    }

    fn schedule_speech_activity_poll(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |workbench, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(200)).await;
                let cont = workbench
                    .update(cx, |workbench, cx| {
                        let activity = workbench.agent_chat.speech.activity();
                        if matches!(activity, SpeechActivity::Idle) {
                            workbench.agent_chat.orca.on_speech_ended();
                            cx.notify();
                            false
                        } else {
                            if matches!(activity, SpeechActivity::Speaking | SpeechActivity::Synthesizing) {
                                workbench.agent_chat.orca.on_speaking(match activity {
                                    SpeechActivity::Synthesizing => "Synthesizing…",
                                    _ => "Speaking…",
                                });
                            }
                            cx.notify();
                            true
                        }
                    })
                    .ok()
                    .unwrap_or(false);
                if !cont {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn render_agent_voice_controls(
        &self,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let hover_bg = self.color("toolbar.hoverBackground");
        let cfg = &self.agent_chat.speech_settings;
        let activity = self.agent_chat.speech.activity();
        let enabled = cfg.enabled;
        let is_muted = cfg.muted;
        let speaking = matches!(activity, SpeechActivity::Speaking | SpeechActivity::Paused | SpeechActivity::Synthesizing);

        let voice_chip = |id: &'static str, label: &'static str, on: bool| {
            div()
                .id(id)
                .h(px(26.))
                .px(px(7.))
                .rounded(px(6.))
                .flex()
                .items_center()
                .cursor_pointer()
                .when(on, |el| el.bg(hover_bg))
                .hover(|s| s.bg(hover_bg))
                .child(div().text_size(px(11.)).text_color(if on { fg } else { muted }).child(label))
        };

        let mut row = div()
            .id("orca-agent-voice-controls")
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.));

        row = row.child(
            voice_chip("agent-voice-enable", if enabled { "Voice On" } else { "Voice Off" }, enabled).on_mouse_down(
                MouseButton::Left,
                cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    workbench.agent_chat.speech_settings.enabled = !workbench.agent_chat.speech_settings.enabled;
                    workbench.agent_chat.speech.set_enabled(workbench.agent_chat.speech_settings.enabled);
                    workbench.persist_speech_settings(cx);
                    cx.notify();
                }),
            ),
        );
        row = row.child(
            voice_chip("agent-voice-mute", if is_muted { "Unmute" } else { "Mute" }, is_muted).on_mouse_down(
                MouseButton::Left,
                cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    workbench.agent_chat.speech_settings.muted = !workbench.agent_chat.speech_settings.muted;
                    workbench.agent_chat.speech.mute(workbench.agent_chat.speech_settings.muted);
                    if workbench.agent_chat.speech_settings.muted {
                        workbench.agent_chat.orca.on_speech_ended();
                    }
                    workbench.persist_speech_settings(cx);
                    cx.notify();
                }),
            ),
        );

        if speaking {
            let paused = activity == SpeechActivity::Paused;
            row = row.child(
                voice_chip("agent-voice-pause", if paused { "Resume" } else { "Pause" }, paused).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if workbench.agent_chat.speech.activity() == SpeechActivity::Paused {
                            workbench.agent_chat.speech.resume();
                        } else {
                            workbench.agent_chat.speech.pause();
                        }
                        cx.notify();
                    }),
                ),
            );
            row = row.child(
                voice_chip("agent-voice-stop", "Stop", false).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        workbench.agent_chat.speech.stop();
                        workbench.agent_chat.orca.on_speech_ended();
                        cx.notify();
                    }),
                ),
            );
        }

        if speaking {
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(4.))
                    .child(div().size(px(6.)).rounded_full().bg(self.color("focusBorder")))
                    .child(div().text_size(px(10.5)).text_color(muted).child(match activity {
                        SpeechActivity::Synthesizing => "Synthesizing…",
                        SpeechActivity::Speaking => "Speaking…",
                        SpeechActivity::Paused => "Paused",
                        SpeechActivity::Idle => "",
                    })),
            );
        }

        row.into_any_element()
    }

    pub(super) fn render_speech_settings_section(
        &mut self,
        fg: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        hover: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let cfg = self.agent_chat.speech_settings.clone();
        let listings = self.agent_chat.speech.list_providers();
        let mut body = div().id("orca-agent-speech-settings").flex().flex_col().gap(px(8.));
        body = body
            .child(div().text_size(px(12.)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child("Speech"))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(muted)
                    .child("Optional text-to-speech for user-facing replies. Independent of LLM providers."),
            );

        // Provider rows
        for listing in &listings {
            let id = listing.id.clone();
            let selected = cfg.provider == listing.id;
            let status_label = match &listing.status {
                agent_speech::ProviderStatus::Available => "Available".to_owned(),
                agent_speech::ProviderStatus::Disabled => "Disabled".to_owned(),
                agent_speech::ProviderStatus::Unavailable { reason } => {
                    if id == VERBA_PROVIDER_ID {
                        "Unavailable — awaiting official API".to_owned()
                    } else {
                        format!("Unavailable — {reason}")
                    }
                }
                agent_speech::ProviderStatus::Misconfigured { reason } => format!("Misconfigured — {reason}"),
            };
            let can_select = listing.status.can_synthesize() && !cfg.is_provider_disabled(&listing.id);
            body = body.child(
                div()
                    .id(SharedString::from(format!("speech-provider-{id}")))
                    .w_full()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .when(selected, |el| el.bg(hover))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .when(can_select, |el| {
                        el.cursor_pointer().on_mouse_down(
                            MouseButton::Left,
                            cx.listener({
                                let id = id.clone();
                                move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    workbench.agent_chat.speech_settings.provider = id.clone();
                                    workbench.persist_speech_settings(cx);
                                    cx.notify();
                                }
                            }),
                        )
                    })
                    .child(div().text_size(px(12.)).text_color(fg).child(listing.label.clone()))
                    .child(div().text_size(px(10.5)).text_color(muted).child(status_label))
                    .when(id == VERBA_PROVIDER_ID, |el| {
                        el.child(div().text_size(px(10.5)).text_color(muted).child(format!("Catalog only · {VERBA_SITE}")))
                    }),
            );
        }

        // Language / voice / speed
        let langs: Vec<(String, String)> = listings
            .iter()
            .find(|l| l.id == cfg.provider)
            .map(|l| l.capabilities.languages.iter().map(|x| (x.id.clone(), x.label.clone())).collect())
            .unwrap_or_else(|| vec![("en".into(), "English".into())]);

        let mut lang_row = div().flex().flex_wrap().gap(px(4.)).items_center();
        lang_row = lang_row.child(div().text_size(px(11.)).text_color(muted).child("Language"));
        for (id, label) in langs.iter().take(12) {
            let selected = cfg.language == *id;
            let id_c = id.clone();
            lang_row = lang_row.child(
                div()
                    .id(SharedString::from(format!("speech-lang-{id}")))
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(border)
                    .when(selected, |el| el.bg(hover))
                    .cursor_pointer()
                    .child(div().text_size(px(11.)).text_color(fg).child(label.clone()))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            workbench.agent_chat.speech_settings.language = id_c.clone();
                            workbench.persist_speech_settings(cx);
                            cx.notify();
                        }),
                    ),
            );
        }
        body = body.child(lang_row);

        let mut voice_row = div().flex().gap(px(4.)).items_center();
        voice_row = voice_row.child(div().text_size(px(11.)).text_color(muted).child("Voice"));
        for gender in [VoiceGender::Female, VoiceGender::Male] {
            let selected = cfg.voice == gender;
            voice_row = voice_row.child(
                div()
                    .id(SharedString::from(format!("speech-voice-{}", gender.as_str())))
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(border)
                    .when(selected, |el| el.bg(hover))
                    .cursor_pointer()
                    .child(div().text_size(px(11.)).text_color(fg).child(gender.as_str()))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            workbench.agent_chat.speech_settings.voice = gender;
                            workbench.persist_speech_settings(cx);
                            cx.notify();
                        }),
                    ),
            );
        }
        body = body.child(voice_row);

        let speeds = [0.8_f32, 1.0, 1.2, 1.4];
        let mut speed_row = div().flex().gap(px(4.)).items_center();
        speed_row = speed_row.child(div().text_size(px(11.)).text_color(muted).child(format!("Speed {:.2}×", cfg.speed)));
        for speed in speeds {
            let selected = (cfg.speed - speed).abs() < 0.05;
            speed_row = speed_row.child(
                div()
                    .id(SharedString::from(format!("speech-speed-{speed}")))
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(border)
                    .when(selected, |el| el.bg(hover))
                    .cursor_pointer()
                    .child(div().text_size(px(11.)).text_color(fg).child(format!("{speed:.1}×")))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |workbench, _: &gpui::MouseDownEvent, _, cx| {
                            workbench.agent_chat.speech_settings.speed = speed;
                            workbench.persist_speech_settings(cx);
                            cx.notify();
                        }),
                    ),
            );
        }
        body = body.child(speed_row);

        body = body.child(self.agent_settings_toggle_row(
            "speech-replies",
            "Speak completed replies",
            cfg.speak_replies,
            |workbench, cx| {
                workbench.agent_chat.speech_settings.speak_replies = !workbench.agent_chat.speech_settings.speak_replies;
                workbench.persist_speech_settings(cx);
                cx.notify();
            },
            fg,
            muted,
            border,
            hover,
            cx,
        ));
        body = body.child(self.agent_settings_toggle_row(
            "speech-notices",
            "Speak notices",
            cfg.speak_notices,
            |workbench, cx| {
                workbench.agent_chat.speech_settings.speak_notices = !workbench.agent_chat.speech_settings.speak_notices;
                workbench.persist_speech_settings(cx);
                cx.notify();
            },
            fg,
            muted,
            border,
            hover,
            cx,
        ));

        // Disable / remove Verba independently
        let verba_disabled = cfg.is_provider_disabled(VERBA_PROVIDER_ID);
        body = body.child(
            div()
                .id("speech-verba-disable")
                .px(px(8.))
                .py(px(6.))
                .rounded(px(6.))
                .border_1()
                .border_color(border)
                .cursor_pointer()
                .hover(|s| s.bg(hover))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(fg)
                        .child(if verba_disabled {
                            "Re-enable Verba provider entry"
                        } else {
                            "Disable Verba provider entry"
                        }),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|workbench, _: &gpui::MouseDownEvent, _, cx| {
                        if workbench.agent_chat.speech_settings.is_provider_disabled(VERBA_PROVIDER_ID) {
                            workbench.agent_chat.speech_settings.enable_provider(VERBA_PROVIDER_ID);
                        } else {
                            workbench.agent_chat.speech_settings.disable_provider(VERBA_PROVIDER_ID);
                            if workbench.agent_chat.speech_settings.provider == VERBA_PROVIDER_ID {
                                workbench.agent_chat.speech_settings.provider = SYSTEM_PROVIDER_ID.into();
                            }
                        }
                        workbench.persist_speech_settings(cx);
                        cx.notify();
                    }),
                ),
        );

        body.into_any_element()
    }
}
