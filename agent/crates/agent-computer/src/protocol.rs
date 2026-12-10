//! Typed Computer Use IPC protocol shared by `agent-computer` and `orca-computerd`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Four execution policies (Section 7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyMode {
    /// Capture and inspect only; every action is rejected.
    ObserveOnly,
    /// Every action requires a fresh authorization token from HITL.
    #[default]
    AskEveryAction,
    /// Actions allowed only against allowlisted applications (still logged).
    AllowlistedApps,
    /// Trusted automation with configurable irreversible-action confirmation.
    TrustedAutomation,
}

impl SafetyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ObserveOnly => "observe_only",
            Self::AskEveryAction => "ask_every_action",
            Self::AllowlistedApps => "allowlisted_apps",
            Self::TrustedAutomation => "trusted_automation",
        }
    }
}

/// Desktop action vocabulary preferred as accessibility selectors; coordinates are last resort.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DesktopAction {
    Screenshot {
        #[serde(default)]
        window_id: Option<String>,
    },
    ListApplications,
    FocusWindow {
        window_id: String,
    },
    Click {
        #[serde(default)]
        selector: Option<UiSelector>,
        #[serde(default)]
        point: Option<Point>,
        #[serde(default)]
        button: MouseButton,
        #[serde(default)]
        click_count: u8,
    },
    MoveMouse {
        point: Point,
    },
    Scroll {
        #[serde(default)]
        point: Option<Point>,
        delta_x: i32,
        delta_y: i32,
    },
    TypeText {
        text: String,
        #[serde(default)]
        selector: Option<UiSelector>,
    },
    Hotkey {
        keys: Vec<String>,
    },
    Drag {
        from: Point,
        to: Point,
    },
    WaitForUi {
        #[serde(default)]
        selector: Option<UiSelector>,
        timeout_ms: u64,
    },
    OpenApplication {
        name_or_path: String,
    },
    CloseApplication {
        window_id: String,
    },
}

impl DesktopAction {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Screenshot { .. } => "screenshot",
            Self::ListApplications => "list_applications",
            Self::FocusWindow { .. } => "focus_window",
            Self::Click { .. } => "click",
            Self::MoveMouse { .. } => "move_mouse",
            Self::Scroll { .. } => "scroll",
            Self::TypeText { .. } => "type_text",
            Self::Hotkey { .. } => "hotkey",
            Self::Drag { .. } => "drag",
            Self::WaitForUi { .. } => "wait_for_ui",
            Self::OpenApplication { .. } => "open_application",
            Self::CloseApplication { .. } => "close_application",
        }
    }

    pub fn is_mutating(&self) -> bool {
        !matches!(
            self,
            Self::Screenshot { .. } | Self::ListApplications | Self::WaitForUi { .. }
        )
    }

    pub fn is_irreversible(&self) -> bool {
        match self {
            Self::CloseApplication { .. } => true,
            Self::Hotkey { keys } => keys.iter().any(|k| {
                let lower = k.to_ascii_lowercase();
                lower.contains("delete") || lower == "enter" || lower == "return"
            }),
            Self::TypeText { text, .. } => looks_destructive_text(text),
            _ => false,
        }
    }

    pub fn target_app_hint(&self) -> Option<&str> {
        match self {
            Self::OpenApplication { name_or_path } => Some(name_or_path.as_str()),
            Self::FocusWindow { window_id } | Self::CloseApplication { window_id } => {
                Some(window_id.as_str())
            }
            Self::Click {
                selector: Some(sel),
                ..
            }
            | Self::TypeText {
                selector: Some(sel),
                ..
            }
            | Self::WaitForUi {
                selector: Some(sel),
                ..
            } => sel.app_name.as_deref(),
            _ => None,
        }
    }
}

fn looks_destructive_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("rm -rf")
        || lower.contains("format ")
        || lower.contains("del /f")
        || lower.contains("drop table")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// Prefer accessibility / automation selectors over raw coordinates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiSelector {
    #[serde(default)]
    pub app_name: Option<String>,
    #[serde(default)]
    pub automation_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub control_type: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: String,
    pub title: String,
    pub app_name: String,
    pub pid: u32,
    pub focused: bool,
    pub bounds: Option<Rect>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiElement {
    pub name: String,
    #[serde(default)]
    pub automation_id: Option<String>,
    #[serde(default)]
    pub control_type: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub bounds: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScreenObservation {
    pub captured_at_ms: i64,
    pub screen_width: u32,
    pub screen_height: u32,
    #[serde(default)]
    pub focused_window: Option<WindowInfo>,
    #[serde(default)]
    pub windows: Vec<WindowInfo>,
    #[serde(default)]
    pub elements: Vec<UiElement>,
    #[serde(default)]
    pub ocr_text: Option<String>,
    /// Optional PNG bytes encoded as base64 (never credentials).
    #[serde(default)]
    pub screenshot_png_base64: Option<String>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionVerification {
    pub succeeded: bool,
    pub method: String,
    pub details: String,
    #[serde(default)]
    pub before_fingerprint: Option<String>,
    #[serde(default)]
    pub after_fingerprint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionLogEntry {
    pub entry_id: String,
    pub session_id: String,
    pub action: DesktopAction,
    pub authorized: bool,
    pub executed: bool,
    pub verification: Option<ActionVerification>,
    pub error: Option<String>,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionConfig {
    pub mode: SafetyMode,
    #[serde(default)]
    pub allowed_apps: Vec<String>,
    #[serde(default)]
    pub require_confirmation_for_irreversible: bool,
    #[serde(default = "default_true")]
    pub show_indicator: bool,
}

fn default_true() -> bool {
    true
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            mode: SafetyMode::AskEveryAction,
            allowed_apps: Vec::new(),
            require_confirmation_for_irreversible: true,
            show_indicator: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub mode: SafetyMode,
    pub indicator_visible: bool,
    pub stopped: bool,
    pub created_at_ms: i64,
}

/// JSON-Lines request envelope between client and `orca-computerd`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IpcRequest {
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl IpcRequest {
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            method: method.into(),
            params,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IpcResponse {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<IpcErrorBody>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IpcErrorBody {
    pub code: String,
    pub message: String,
}

pub fn now_unix_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn fingerprint_observation(obs: &ScreenObservation) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    obs.screen_width.hash(&mut hasher);
    obs.screen_height.hash(&mut hasher);
    if let Some(focused) = &obs.focused_window {
        focused.window_id.hash(&mut hasher);
        focused.title.hash(&mut hasher);
    }
    for win in &obs.windows {
        win.window_id.hash(&mut hasher);
        win.title.hash(&mut hasher);
        win.focused.hash(&mut hasher);
    }
    for el in obs.elements.iter().take(32) {
        el.name.hash(&mut hasher);
        el.automation_id.hash(&mut hasher);
        el.value.hash(&mut hasher);
    }
    if let Some(ocr) = &obs.ocr_text {
        ocr.hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}
