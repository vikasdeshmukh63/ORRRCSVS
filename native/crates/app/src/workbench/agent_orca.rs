//! State-driven Orca character for the Agent Chat Panel.
//!
//! Animation sources are the project GIFs under `assets/orca/`. Visual state is derived
//! from AgentLoop / AgentRunState events — the character never drives execution.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use agent_core::AgentRunState;
use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledImage, div, img, px,
};

use super::Workbench;

/// Visual character states (UI-facing). Mapped from runtime events by [`OrcaCharacterStateManager`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OrcaCharacterState {
    #[default]
    Idle,
    Greeting,
    Thinking,
    Planning,
    Executing,
    Coding,
    ToolRunning,
    WaitingApproval,
    NeedsAttention,
    Completed,
    Failed,
    Paused,
    Sleeping,
}

/// Presentation sizes for the avatar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrcaSize {
    /// Compact chat header / message avatar (~48px).
    Compact,
    /// Agent header identity (~72px).
    Header,
    /// Active task / multi-agent card (~100px).
    Task,
    /// Empty-state greeting (~140px).
    Expanded,
}

impl OrcaSize {
    pub fn px(self) -> f32 {
        match self {
            Self::Compact => 48.,
            Self::Header => 72.,
            Self::Task => 100.,
            Self::Expanded => 140.,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
enum OrcaGif {
    Idle = 0,
    Thinking = 1,
    Coding = 2,
    Alert = 3,
    Success = 4,
    Greeting = 5,
    Sleeping = 6,
}

impl OrcaGif {
    fn file_name(self) -> &'static str {
        match self {
            Self::Idle => "orca-idle.gif",
            Self::Thinking => "orca-thinking.gif",
            Self::Coding => "orca-coding.gif",
            Self::Alert => "orca-alert.gif",
            Self::Success => "orca-success.gif",
            Self::Greeting => "orca-greeting.gif",
            Self::Sleeping => "orca-sleeping.gif",
        }
    }

    fn embedded(self) -> &'static [u8] {
        match self {
            Self::Idle => include_bytes!("../../../../../assets/orca/orca-idle.gif"),
            Self::Thinking => include_bytes!("../../../../../assets/orca/orca-thinking.gif"),
            Self::Coding => include_bytes!("../../../../../assets/orca/orca-coding.gif"),
            Self::Alert => include_bytes!("../../../../../assets/orca/orca-alert.gif"),
            Self::Success => include_bytes!("../../../../../assets/orca/orca-success.gif"),
            Self::Greeting => include_bytes!("../../../../../assets/orca/orca-greeting.gif"),
            Self::Sleeping => include_bytes!("../../../../../assets/orca/orca-sleeping.gif"),
        }
    }
}

/// Central GIF registry — one path per asset, no cache-busting.
pub struct OrcaAnimationRegistry;

impl OrcaAnimationRegistry {
    fn gif_for_state(state: OrcaCharacterState) -> OrcaGif {
        match state {
            OrcaCharacterState::Idle => OrcaGif::Idle,
            OrcaCharacterState::Greeting => OrcaGif::Greeting,
            OrcaCharacterState::Thinking | OrcaCharacterState::Planning => OrcaGif::Thinking,
            OrcaCharacterState::Executing | OrcaCharacterState::Coding | OrcaCharacterState::ToolRunning => OrcaGif::Coding,
            OrcaCharacterState::WaitingApproval | OrcaCharacterState::NeedsAttention | OrcaCharacterState::Failed => OrcaGif::Alert,
            OrcaCharacterState::Completed => OrcaGif::Success,
            OrcaCharacterState::Paused | OrcaCharacterState::Sleeping => OrcaGif::Sleeping,
        }
    }

    pub fn path_for_state(state: OrcaCharacterState) -> PathBuf {
        Self::materialize(Self::gif_for_state(state))
    }

    fn materialize(gif: OrcaGif) -> PathBuf {
        static PATHS: OnceLock<Mutex<HashMap<OrcaGif, PathBuf>>> = OnceLock::new();
        let map = PATHS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map.lock().expect("orca gif cache");
        if let Some(path) = guard.get(&gif) {
            return path.clone();
        }
        let path = std::env::temp_dir().join(format!("orr-orca-{}-{}", std::process::id(), gif.file_name()));
        if !path.exists() {
            let _ = std::fs::write(&path, gif.embedded());
        }
        guard.insert(gif, path.clone());
        path
    }

    /// First frame as PNG for reduced-motion accessibility.
    pub fn still_path_for_state(state: OrcaCharacterState) -> PathBuf {
        let gif = Self::gif_for_state(state);
        static STILLS: OnceLock<Mutex<HashMap<OrcaGif, PathBuf>>> = OnceLock::new();
        let map = STILLS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map.lock().expect("orca still cache");
        if let Some(path) = guard.get(&gif) {
            return path.clone();
        }
        let path = std::env::temp_dir().join(format!("orr-orca-still-{}-{}.png", std::process::id(), gif.file_name()));
        if !path.exists() {
            if let Ok(png) = first_frame_png(gif.embedded()) {
                let _ = std::fs::write(&path, png);
            } else {
                // Fall back to the animated file if decode fails.
                return Self::materialize(gif);
            }
        }
        guard.insert(gif, path.clone());
        path
    }
}

fn first_frame_png(gif_bytes: &[u8]) -> Result<Vec<u8>, String> {
    use image::AnimationDecoder;
    use image::ImageEncoder;
    use image::codecs::gif::GifDecoder;
    use image::codecs::png::PngEncoder;

    let decoder = GifDecoder::new(Cursor::new(gif_bytes)).map_err(|e| e.to_string())?;
    let mut frames = decoder.into_frames();
    let frame = frames.next().ok_or_else(|| "gif has no frames".to_owned())?.map_err(|e| e.to_string())?;
    let rgba = frame.into_buffer();
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(rgba.as_raw(), rgba.width(), rgba.height(), image::ExtendedColorType::Rgba8)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

impl OrcaCharacterState {
    pub fn priority(self) -> u8 {
        match self {
            Self::Failed | Self::NeedsAttention => 100,
            Self::WaitingApproval => 90,
            Self::Paused | Self::Sleeping => 80,
            Self::Coding | Self::ToolRunning | Self::Executing => 70,
            Self::Thinking | Self::Planning => 60,
            Self::Completed => 50,
            Self::Greeting => 40,
            Self::Idle => 0,
        }
    }

    pub fn status_label(self) -> &'static str {
        match self {
            Self::Idle => "Ready",
            Self::Greeting => "Ready",
            Self::Thinking => "Thinking",
            Self::Planning => "Planning",
            Self::Executing => "Working",
            Self::Coding => "Editing",
            Self::ToolRunning => "Running tool",
            Self::WaitingApproval => "Needs approval",
            Self::NeedsAttention => "Needs attention",
            Self::Completed => "Done",
            Self::Failed => "Failed",
            Self::Paused => "Paused",
            Self::Sleeping => "Idle",
        }
    }

    pub fn from_run_state(state: AgentRunState) -> Self {
        match state {
            AgentRunState::Idle => Self::Idle,
            // Model generating tokens is thinking, not coding — coding is reserved for tools/edits.
            AgentRunState::Thinking | AgentRunState::Executing => Self::Thinking,
            AgentRunState::Planning => Self::Planning,
            AgentRunState::WaitingForApproval => Self::WaitingApproval,
            AgentRunState::RunningTools => Self::ToolRunning,
            AgentRunState::Reviewing => Self::Thinking,
            AgentRunState::Completed => Self::Completed,
            AgentRunState::Failed => Self::Failed,
            AgentRunState::Cancelled => Self::Idle,
            AgentRunState::Paused => Self::Paused,
        }
    }

    fn tool_character_state(tool_name: &str) -> Self {
        let name = tool_name.to_ascii_lowercase();
        if [
            "edit_file",
            "search_replace",
            "write_file",
            "apply_patch",
            "delete_file",
            "move_file",
            "reapply",
            "run_terminal_cmd",
            "run_terminal",
            "terminal_start",
            "shell",
            "bash",
            "git_write",
            "browser_",
            "computer_",
        ]
        .iter()
        .any(|prefix| name == *prefix || name.starts_with(prefix))
        {
            Self::Coding
        } else if name.contains("todo") {
            Self::Planning
        } else {
            // read / search / list / diagnostics / graphify — contemplative work
            Self::Thinking
        }
    }
}

/// Per-agent character controller. Owns visual state only.
#[derive(Clone, Debug)]
pub struct OrcaCharacterStateManager {
    agent_id: SharedString,
    agent_name: SharedString,
    agent_role: SharedString,
    model: SharedString,
    state: OrcaCharacterState,
    detail: SharedString,
    /// Monotonic token so delayed COMPLETED→IDLE / GREETING→IDLE timers cannot clobber newer states.
    generation: u64,
    last_change: Instant,
    greeted_session: bool,
}

impl Default for OrcaCharacterStateManager {
    fn default() -> Self {
        Self {
            agent_id: "foreground".into(),
            agent_name: "Orca Agent".into(),
            agent_role: "Assistant".into(),
            model: SharedString::default(),
            state: OrcaCharacterState::Idle,
            detail: SharedString::default(),
            generation: 0,
            last_change: Instant::now(),
            greeted_session: false,
        }
    }
}

impl OrcaCharacterStateManager {
    pub fn new(agent_id: impl Into<SharedString>, agent_name: impl Into<SharedString>) -> Self {
        Self {
            agent_id: agent_id.into(),
            agent_name: agent_name.into(),
            ..Self::default()
        }
    }

    pub fn state(&self) -> OrcaCharacterState {
        self.state
    }

    pub fn detail(&self) -> &str {
        self.detail.as_ref()
    }

    pub fn agent_name(&self) -> &str {
        self.agent_name.as_ref()
    }

    pub fn agent_role(&self) -> &str {
        self.agent_role.as_ref()
    }

    pub fn model(&self) -> &str {
        self.model.as_ref()
    }

    pub fn set_model(&mut self, model: impl Into<SharedString>) {
        self.model = model.into();
    }

    pub fn set_role(&mut self, role: impl Into<SharedString>) {
        self.agent_role = role.into();
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// New conversation: play greeting once (not on every render).
    pub fn on_new_session(&mut self) {
        self.detail = SharedString::default();
        self.greeted_session = true;
        self.apply(OrcaCharacterState::Greeting, "");
    }

    pub fn on_user_submitted(&mut self) {
        self.apply(OrcaCharacterState::Thinking, "");
    }

    pub fn on_run_state(&mut self, state: AgentRunState, detail: Option<&str>) {
        let mapped = OrcaCharacterState::from_run_state(state);
        self.apply(mapped, detail.unwrap_or(""));
    }

    pub fn on_tool_started(&mut self, name: &str, summary: &str) {
        let detail = if summary.is_empty() {
            format!("Running {name}")
        } else if summary.len() > 72 {
            format!("{name}: {}…", summary.chars().take(72).collect::<String>())
        } else {
            format!("{name}: {summary}")
        };
        let state = OrcaCharacterState::tool_character_state(name);
        self.apply_forced(state, &detail);
    }

    pub fn on_tool_finished(&mut self, name: &str) {
        self.apply_forced(OrcaCharacterState::Thinking, &format!("Reviewed {name} · thinking…"));
    }

    pub fn on_file_changed(&mut self, path: &str) {
        self.apply_forced(OrcaCharacterState::Coding, &format!("Editing {path}"));
    }

    pub fn on_waiting_approval(&mut self, summary: &str) {
        self.apply_forced(OrcaCharacterState::WaitingApproval, summary);
    }

    pub fn on_completed(&mut self) {
        self.apply(OrcaCharacterState::Completed, "");
    }

    pub fn on_failed(&mut self, message: &str) {
        self.apply(OrcaCharacterState::Failed, message);
    }

    pub fn on_paused(&mut self) {
        // Stop / cancel: settle immediately so the header never stays "Active".
        self.apply_forced(OrcaCharacterState::Idle, "");
    }

    pub fn force_idle(&mut self) {
        self.apply_forced(OrcaCharacterState::Idle, "");
    }

    pub fn on_resumed(&mut self) {
        self.apply(OrcaCharacterState::Thinking, "");
    }

    pub fn return_to_idle_if_generation(&mut self, generation: u64) -> bool {
        if self.generation != generation {
            return false;
        }
        if matches!(
            self.state,
            OrcaCharacterState::Completed
                | OrcaCharacterState::Greeting
                | OrcaCharacterState::Failed
                | OrcaCharacterState::Paused
                | OrcaCharacterState::Sleeping
        ) {
            self.apply(OrcaCharacterState::Idle, "");
            return true;
        }
        false
    }

    fn apply(&mut self, next: OrcaCharacterState, detail: &str) {
        self.apply_inner(next, detail, false);
    }

    fn apply_forced(&mut self, next: OrcaCharacterState, detail: &str) {
        self.apply_inner(next, detail, true);
    }

    fn apply_inner(&mut self, next: OrcaCharacterState, detail: &str, force: bool) {
        // Anti-flicker: ignore brief lower-priority blips unless forced (tool boundaries must win).
        if !force
            && next != self.state
            && next.priority() < self.state.priority()
            && self.last_change.elapsed() < Duration::from_millis(40)
            && !matches!(next, OrcaCharacterState::Failed | OrcaCharacterState::WaitingApproval | OrcaCharacterState::NeedsAttention)
        {
            if !detail.is_empty() {
                self.detail = detail.to_owned().into();
            }
            return;
        }

        // Same GIF asset + same state → only refresh detail (avoids restarting the loop).
        let same_asset = OrcaAnimationRegistry::gif_for_state(next) == OrcaAnimationRegistry::gif_for_state(self.state);
        if next == self.state && same_asset {
            if !detail.is_empty() {
                self.detail = detail.to_owned().into();
            }
            return;
        }

        self.state = next;
        self.detail = detail.to_owned().into();
        self.generation = self.generation.wrapping_add(1);
        self.last_change = Instant::now();
    }
}

/// Build the Orca avatar element. Source changes only when the mapped GIF changes.
pub fn render_orca_character(
    manager: &OrcaCharacterStateManager,
    size: OrcaSize,
    show_status: bool,
    reduced_motion: bool,
    glow: bool,
) -> gpui::AnyElement {
    let state = manager.state();
    let px_size = size.px();
    let source = if reduced_motion {
        OrcaAnimationRegistry::still_path_for_state(state)
    } else {
        OrcaAnimationRegistry::path_for_state(state)
    };

    let gif_key = OrcaAnimationRegistry::gif_for_state(state).file_name();
    let avatar_id = SharedString::from(format!("orca-avatar-{}-{gif_key}", manager.agent_id));
    let gif_id = SharedString::from(format!("orca-gif-{}-{gif_key}", manager.agent_id));

    let mut avatar = div()
        .id(avatar_id)
        .relative()
        .flex_none()
        .size(px(px_size))
        .rounded(px(px_size / 2.))
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden();

    if glow {
        avatar = avatar.bg(gpui::Rgba { r: 0.05, g: 0.35, b: 0.55, a: 0.18 });
    }

    let image = img(source).object_fit(gpui::ObjectFit::Contain).id(gif_id).size(px(px_size));

    let mut column = div().flex().flex_col().items_center().gap(px(4.)).child(avatar.child(image));

    if show_status {
        let label = if manager.detail().is_empty() {
            SharedString::from(state.status_label())
        } else {
            SharedString::from(manager.detail().to_owned())
        };
        column = column.child(
            div()
                .max_w(px(px_size + 80.))
                .px(px(4.))
                .text_size(px(10.5))
                .text_color(gpui::Rgba { r: 0.65, g: 0.75, b: 0.85, a: 1. })
                .text_center()
                .child(label),
        );
    }

    column.into_any_element()
}

/// Compact multi-agent activity row with a small Orca + labels.
pub fn render_orca_activity_card(
    manager: &OrcaCharacterStateManager,
    muted: gpui::Rgba,
    fg: gpui::Rgba,
    border: gpui::Rgba,
    reduced_motion: bool,
) -> gpui::AnyElement {
    let state = manager.state();
    div()
        .w_full()
        .px(px(8.))
        .py(px(6.))
        .rounded(px(8.))
        .border_1()
        .border_color(gpui::Rgba { a: 0.4, ..border })
        .flex()
        .items_center()
        .gap(px(8.))
        .child(render_orca_character(manager, OrcaSize::Compact, false, reduced_motion, true))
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
                        .child(div().text_size(px(12.)).font_weight(gpui::FontWeight::MEDIUM).text_color(fg).child(manager.agent_name.clone()))
                        .child(div().text_size(px(10.)).text_color(muted).child(manager.agent_role.clone())),
                )
                .child(div().text_size(px(11.)).text_color(muted).child(if manager.detail().is_empty() {
                    SharedString::from(state.status_label())
                } else {
                    SharedString::from(manager.detail().to_owned())
                })),
        )
        .into_any_element()
}

impl Workbench {
    /// Schedule COMPLETED / GREETING / FAILED soft return to IDLE without fighting newer events.
    pub(super) fn schedule_orca_settle(&mut self, generation: u64, after: Duration, cx: &mut Context<Self>) {
        cx.spawn(async move |workbench, cx| {
            cx.background_executor().timer(after).await;
            let _ = workbench.update(cx, |workbench, cx| {
                if workbench.agent_chat.orca.return_to_idle_if_generation(generation) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn sync_orca_from_run_state(&mut self, state: AgentRunState, detail: Option<&str>, cx: &mut Context<Self>) {
        self.agent_chat.orca.on_run_state(state, detail);
        if matches!(self.agent_chat.orca.state(), OrcaCharacterState::Completed) {
            let orca_gen = self.agent_chat.orca.generation();
            self.schedule_orca_settle(orca_gen, Duration::from_millis(2800), cx);
        } else if matches!(self.agent_chat.orca.state(), OrcaCharacterState::Failed) {
            let orca_gen = self.agent_chat.orca.generation();
            self.schedule_orca_settle(orca_gen, Duration::from_millis(4200), cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_maps_states_to_expected_gifs() {
        assert_eq!(OrcaAnimationRegistry::gif_for_state(OrcaCharacterState::Planning), OrcaGif::Thinking);
        assert_eq!(OrcaAnimationRegistry::gif_for_state(OrcaCharacterState::ToolRunning), OrcaGif::Coding);
        assert_eq!(OrcaAnimationRegistry::gif_for_state(OrcaCharacterState::WaitingApproval), OrcaGif::Alert);
        assert_eq!(OrcaAnimationRegistry::gif_for_state(OrcaCharacterState::Paused), OrcaGif::Sleeping);
    }

    #[test]
    fn greeting_does_not_restart_when_reapplied() {
        let mut m = OrcaCharacterStateManager::default();
        m.on_new_session();
        let orca_gen = m.generation();
        m.on_new_session();
        // Second greeting still bumps generation (new session), but same session re-apply of Thinking is stable:
        m.on_user_submitted();
        let after = m.generation();
        m.on_run_state(AgentRunState::Thinking, None);
        assert_eq!(m.generation(), after);
        assert_ne!(orca_gen, after);
    }

    #[test]
    fn approval_outranks_coding_within_debounce() {
        let mut m = OrcaCharacterStateManager::default();
        m.on_tool_started("shell", "npm test");
        assert_eq!(m.state(), OrcaCharacterState::Coding);
        m.on_waiting_approval("run npm test");
        assert_eq!(m.state(), OrcaCharacterState::WaitingApproval);
    }

    #[test]
    fn embedded_gifs_are_present() {
        for gif in [OrcaGif::Idle, OrcaGif::Thinking, OrcaGif::Coding, OrcaGif::Alert, OrcaGif::Success, OrcaGif::Greeting, OrcaGif::Sleeping] {
            assert!(gif.embedded().len() > 1000, "{} missing", gif.file_name());
        }
    }

    #[test]
    fn first_frame_extracts() {
        let png = first_frame_png(OrcaGif::Idle.embedded()).expect("decode idle");
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
    }
}
