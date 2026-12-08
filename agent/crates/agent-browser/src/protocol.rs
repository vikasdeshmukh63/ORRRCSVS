//! Browser automation protocol (Section 8).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileKind {
    #[default]
    Isolated,
    Persistent,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserSessionConfig {
    pub profile: ProfileKind,
    #[serde(default)]
    pub profile_dir: Option<String>,
    #[serde(default = "default_true")]
    pub scrub_secrets: bool,
    #[serde(default = "default_true")]
    pub require_confirmation_for_sensitive: bool,
}

fn default_true() -> bool {
    true
}

impl Default for BrowserSessionConfig {
    fn default() -> Self {
        Self {
            profile: ProfileKind::Isolated,
            profile_dir: None,
            scrub_secrets: true,
            require_confirmation_for_sensitive: true,
        }
    }
}

impl BrowserSessionConfig {
    pub fn require_confirmation_for_sensitive(&self) -> bool {
        self.require_confirmation_for_sensitive
    }

    pub fn with_sensitive_confirmation(mut self, enabled: bool) -> Self {
        self.require_confirmation_for_sensitive = enabled;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserAction {
    Navigate { url: String },
    GoBack,
    GoForward,
    Reload,
    Click { ref_id: String },
    Type {
        ref_id: String,
        text: String,
        #[serde(default)]
        submit: bool,
    },
    SelectOption { ref_id: String, value: String },
    Hover { ref_id: String },
    PressKey { key: String },
    Screenshot {
        #[serde(default)]
        full_page: bool,
    },
    Snapshot,
    Evaluate { expression: String },
    NewTab {
        #[serde(default)]
        url: Option<String>,
    },
    SwitchTab { tab_id: String },
    CloseTab { tab_id: String },
    WaitForSelector {
        selector: String,
        timeout_ms: u64,
    },
    UploadFile {
        ref_id: String,
        path: String,
    },
    Download,
}

impl BrowserAction {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Navigate { .. } => "navigate",
            Self::GoBack => "go_back",
            Self::GoForward => "go_forward",
            Self::Reload => "reload",
            Self::Click { .. } => "click",
            Self::Type { .. } => "type",
            Self::SelectOption { .. } => "select_option",
            Self::Hover { .. } => "hover",
            Self::PressKey { .. } => "press_key",
            Self::Screenshot { .. } => "screenshot",
            Self::Snapshot => "snapshot",
            Self::Evaluate { .. } => "evaluate",
            Self::NewTab { .. } => "new_tab",
            Self::SwitchTab { .. } => "switch_tab",
            Self::CloseTab { .. } => "close_tab",
            Self::WaitForSelector { .. } => "wait_for_selector",
            Self::UploadFile { .. } => "upload_file",
            Self::Download => "download",
        }
    }

    /// Actions that may submit or exfiltrate — refined further against page context.
    pub fn may_submit(&self) -> bool {
        match self {
            Self::Click { .. } => true,
            Self::Type { submit: true, .. } => true,
            Self::PressKey { key } => {
                key.eq_ignore_ascii_case("enter") || key.eq_ignore_ascii_case("return")
            }
            Self::UploadFile { .. } | Self::Download => true,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DomNode {
    pub ref_id: String,
    pub role: String,
    pub name: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub input_type: Option<String>,
    #[serde(default)]
    pub checked: Option<bool>,
    #[serde(default)]
    pub children: Vec<DomNode>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TabInfo {
    pub tab_id: String,
    pub title: String,
    pub url: String,
    pub active: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConsoleMessage {
    pub level: String,
    pub text: String,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageSnapshot {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub nodes: Vec<DomNode>,
    #[serde(default)]
    pub console: Vec<ConsoleMessage>,
    #[serde(default)]
    pub screenshot_png_base64: Option<String>,
    pub captured_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    pub ok: bool,
    pub details: String,
    #[serde(default)]
    pub snapshot: Option<PageSnapshot>,
    #[serde(default)]
    pub data: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserSessionInfo {
    pub session_id: String,
    pub profile: ProfileKind,
    pub created_at_ms: i64,
}

pub fn now_unix_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn new_id() -> String {
    Uuid::new_v4().to_string()
}

/// URLs / page text that indicate a sensitive external submission.
pub fn page_looks_sensitive(url: &str, title: &str, body_hint: &str) -> Option<&'static str> {
    let blob = format!("{url} {title} {body_hint}").to_ascii_lowercase();
    if blob.contains("checkout") || blob.contains("payment") || blob.contains("pay now") {
        return Some("payment or checkout");
    }
    if blob.contains("delete account") || blob.contains("close account") {
        return Some("account deletion");
    }
    if blob.contains("/publish") || blob.contains("publish post") || blob.contains("create release") {
        return Some("publishing content");
    }
    if blob.contains("send message") || blob.contains("compose") && blob.contains("mail") {
        return Some("sending a message");
    }
    None
}
