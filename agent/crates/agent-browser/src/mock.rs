//! Deterministic in-memory browser for tests and CI (Playwright-compatible surface).

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::json;

use crate::engine::BrowserEngine;
use crate::error::{BrowserError, BrowserResult};
use crate::protocol::{
    ActionResult, BrowserAction, BrowserSessionConfig, BrowserSessionInfo, ConsoleMessage, DomNode,
    PageSnapshot, ProfileKind, TabInfo, new_id, now_unix_ms,
};
use crate::scrub::scrub_text;

#[derive(Clone)]
struct MockPage {
    url: String,
    title: String,
    nodes: Vec<DomNode>,
    console: Vec<ConsoleMessage>,
    }

struct MockTab {
    info: TabInfo,
    page: MockPage,
}

struct MockSession {
    config: BrowserSessionConfig,
    tabs: Vec<MockTab>,
}

pub struct MockBrowserEngine {
    sessions: Mutex<HashMap<String, MockSession>>,
}

impl Default for MockBrowserEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBrowserEngine {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn seed_page(url: &str) -> MockPage {
        let host = url.split('/').nth(2).unwrap_or("example.test");
        let checkout = url.to_ascii_lowercase().contains("checkout");
        let mut nodes = vec![
            DomNode {
                ref_id: "e1".into(),
                role: "heading".into(),
                name: if checkout {
                    "Checkout".into()
                } else {
                    format!("Welcome to {host}")
                },
                value: None,
                href: None,
                input_type: None,
                checked: None,
                children: Vec::new(),
            },
            DomNode {
                ref_id: "e2".into(),
                role: "textbox".into(),
                name: "Search".into(),
                value: Some(String::new()),
                href: None,
                input_type: Some("text".into()),
                checked: None,
                children: Vec::new(),
            },
            DomNode {
                ref_id: "e3".into(),
                role: "button".into(),
                name: if checkout {
                    "Pay now".into()
                } else {
                    "Submit".into()
                },
                value: None,
                href: None,
                input_type: Some("submit".into()),
                checked: None,
                children: Vec::new(),
            },
            DomNode {
                ref_id: "e4".into(),
                role: "link".into(),
                name: "Docs".into(),
                value: None,
                href: Some(format!("https://{host}/docs")),
                input_type: None,
                checked: None,
                children: Vec::new(),
            },
        ];
        if checkout {
            nodes.push(DomNode {
                ref_id: "e5".into(),
                role: "textbox".into(),
                name: "Card number".into(),
                value: Some(String::new()),
                href: None,
                input_type: Some("tel".into()),
                checked: None,
                children: Vec::new(),
            });
        }
        MockPage {
            url: url.to_owned(),
            title: if checkout {
                "Checkout".into()
            } else {
                format!("{host} - Home")
            },
            nodes,
            console: vec![ConsoleMessage {
                level: "info".into(),
                text: scrub_text(&format!("loaded {url}; cookie=session=secret-value")),
                at_ms: now_unix_ms(),
            }],
        }
    }

    fn active_tab_mut(session: &mut MockSession) -> BrowserResult<&mut MockTab> {
        session
            .tabs
            .iter_mut()
            .find(|t| t.info.active)
            .ok_or_else(|| BrowserError::Invalid("no active tab".into()))
    }

    fn snapshot_of(tab: &MockTab) -> PageSnapshot {
        PageSnapshot {
            tab_id: tab.info.tab_id.clone(),
            url: tab.page.url.clone(),
            title: tab.page.title.clone(),
            nodes: tab.page.nodes.clone(),
            console: tab.page.console.clone(),
            screenshot_png_base64: Some("iVBORw0KGgo=".into()), // tiny placeholder marker
            captured_at_ms: now_unix_ms(),
        }
    }
}

#[async_trait]
impl BrowserEngine for MockBrowserEngine {
    async fn start_session(&self, config: BrowserSessionConfig) -> BrowserResult<BrowserSessionInfo> {
        let session_id = new_id();
        let tab_id = new_id();
        let start_url = "https://example.test/";
        let page = Self::seed_page(start_url);
        let info = BrowserSessionInfo {
            session_id: session_id.clone(),
            profile: config.profile,
            created_at_ms: now_unix_ms(),
        };
        let tab = MockTab {
            info: TabInfo {
                tab_id,
                title: page.title.clone(),
                url: page.url.clone(),
                active: true,
            },
            page,
        };
        self.sessions.lock().expect("sessions").insert(
            session_id,
            MockSession {
                config,
                tabs: vec![tab],
            },
        );
        Ok(info)
    }

    async fn stop_session(&self, session_id: &str) -> BrowserResult<()> {
        let removed = self
            .sessions
            .lock()
            .expect("sessions")
            .remove(session_id)
            .is_some();
        if removed {
            Ok(())
        } else {
            Err(BrowserError::SessionNotFound(session_id.to_owned()))
        }
    }

    async fn list_tabs(&self, session_id: &str) -> BrowserResult<Vec<TabInfo>> {
        let sessions = self.sessions.lock().expect("sessions");
        let session = sessions
            .get(session_id)
            .ok_or_else(|| BrowserError::SessionNotFound(session_id.to_owned()))?;
        Ok(session.tabs.iter().map(|t| t.info.clone()).collect())
    }

    async fn snapshot(&self, session_id: &str) -> BrowserResult<PageSnapshot> {
        let sessions = self.sessions.lock().expect("sessions");
        let session = sessions
            .get(session_id)
            .ok_or_else(|| BrowserError::SessionNotFound(session_id.to_owned()))?;
        let tab = session
            .tabs
            .iter()
            .find(|t| t.info.active)
            .ok_or_else(|| BrowserError::Invalid("no active tab".into()))?;
        Ok(Self::snapshot_of(tab))
    }

    async fn execute(
        &self,
        session_id: &str,
        action: BrowserAction,
    ) -> BrowserResult<ActionResult> {
        let mut sessions = self.sessions.lock().expect("sessions");
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| BrowserError::SessionNotFound(session_id.to_owned()))?;

        match action {
            BrowserAction::Navigate { url } => {
                let tab = Self::active_tab_mut(session)?;
                tab.page = Self::seed_page(&url);
                tab.info.url = tab.page.url.clone();
                tab.info.title = tab.page.title.clone();
                Ok(ActionResult {
                    ok: true,
                    details: format!("navigated to {url}"),
                    snapshot: Some(Self::snapshot_of(tab)),
                    data: json!({ "url": url }),
                })
            }
            BrowserAction::Snapshot | BrowserAction::Screenshot { .. } => {
                let tab = Self::active_tab_mut(session)?;
                Ok(ActionResult {
                    ok: true,
                    details: "snapshot captured".into(),
                    snapshot: Some(Self::snapshot_of(tab)),
                    data: json!({}),
                })
            }
            BrowserAction::NewTab { url } => {
                for tab in &mut session.tabs {
                    tab.info.active = false;
                }
                let page = Self::seed_page(url.as_deref().unwrap_or("https://example.test/"));
                let tab_id = new_id();
                let tab = MockTab {
                    info: TabInfo {
                        tab_id: tab_id.clone(),
                        title: page.title.clone(),
                        url: page.url.clone(),
                        active: true,
                    },
                    page,
                };
                session.tabs.push(tab);
                Ok(ActionResult {
                    ok: true,
                    details: format!("opened tab {tab_id}"),
                    snapshot: None,
                    data: json!({ "tab_id": tab_id }),
                })
            }
            BrowserAction::SwitchTab { tab_id } => {
                let exists = session.tabs.iter().any(|t| t.info.tab_id == tab_id);
                if !exists {
                    return Err(BrowserError::TabNotFound(tab_id));
                }
                for tab in &mut session.tabs {
                    tab.info.active = tab.info.tab_id == tab_id;
                }
                let tab = Self::active_tab_mut(session)?;
                Ok(ActionResult {
                    ok: true,
                    details: format!("switched to {tab_id}"),
                    snapshot: Some(Self::snapshot_of(tab)),
                    data: json!({ "tab_id": tab_id }),
                })
            }
            BrowserAction::CloseTab { tab_id } => {
                if session.tabs.len() == 1 {
                    return Err(BrowserError::Invalid("cannot close the last tab".into()));
                }
                let was_active = session
                    .tabs
                    .iter()
                    .find(|t| t.info.tab_id == tab_id)
                    .map(|t| t.info.active)
                    .ok_or_else(|| BrowserError::TabNotFound(tab_id.clone()))?;
                session.tabs.retain(|t| t.info.tab_id != tab_id);
                if was_active {
                    if let Some(first) = session.tabs.first_mut() {
                        first.info.active = true;
                    }
                }
                Ok(ActionResult {
                    ok: true,
                    details: format!("closed tab {tab_id}"),
                    snapshot: None,
                    data: json!({}),
                })
            }
            BrowserAction::Click { ref_id } => {
                let tab = Self::active_tab_mut(session)?;
                let node = tab
                    .page
                    .nodes
                    .iter()
                    .find(|n| n.ref_id == ref_id)
                    .cloned()
                    .ok_or_else(|| BrowserError::StaleRef(ref_id.clone()))?;
                if let Some(href) = node.href.clone() {
                    tab.page = Self::seed_page(&href);
                    tab.info.url = tab.page.url.clone();
                    tab.info.title = tab.page.title.clone();
                }
                tab.page.console.push(ConsoleMessage {
                    level: "info".into(),
                    text: scrub_text(&format!("clicked {}", node.name)),
                    at_ms: now_unix_ms(),
                });
                Ok(ActionResult {
                    ok: true,
                    details: format!("clicked {}", node.name),
                    snapshot: Some(Self::snapshot_of(tab)),
                    data: json!({ "ref_id": ref_id, "name": node.name }),
                })
            }
            BrowserAction::Type {
                ref_id,
                text,
                submit,
            } => {
                let scrub_secrets = session.config.scrub_secrets;
                let tab = Self::active_tab_mut(session)?;
                let node = tab
                    .page
                    .nodes
                    .iter_mut()
                    .find(|n| n.ref_id == ref_id)
                    .ok_or_else(|| BrowserError::StaleRef(ref_id.clone()))?;
                if node.role != "textbox" && node.input_type.is_none() {
                    return Err(BrowserError::Invalid(format!(
                        "ref `{ref_id}` is not typeable"
                    )));
                }
                let scrubbed = if scrub_secrets {
                    scrub_text(&text)
                } else {
                    text.clone()
                };
                node.value = Some(text.clone());
                let name = node.name.clone();
                if submit {
                    tab.page.console.push(ConsoleMessage {
                        level: "info".into(),
                        text: scrub_text(&format!("submitted {name}={scrubbed}")),
                        at_ms: now_unix_ms(),
                    });
                }
                Ok(ActionResult {
                    ok: true,
                    details: format!("typed into {name}"),
                    snapshot: Some(Self::snapshot_of(tab)),
                    data: json!({ "ref_id": ref_id, "submit": submit }),
                })
            }
            BrowserAction::Evaluate { expression } => {
                let tab = Self::active_tab_mut(session)?;
                let result = if expression.contains("document.title") {
                    json!(tab.page.title)
                } else {
                    json!(null)
                };
                Ok(ActionResult {
                    ok: true,
                    details: "evaluate completed".into(),
                    snapshot: None,
                    data: json!({ "result": result }),
                })
            }
            BrowserAction::WaitForSelector { selector, .. } => {
                let tab = Self::active_tab_mut(session)?;
                let found = tab.page.nodes.iter().any(|n| {
                    n.name.to_ascii_lowercase().contains(&selector.to_ascii_lowercase())
                        || n.ref_id == selector
                });
                if !found {
                    return Err(BrowserError::Invalid(format!(
                        "selector `{selector}` not found"
                    )));
                }
                Ok(ActionResult {
                    ok: true,
                    details: format!("found {selector}"),
                    snapshot: Some(Self::snapshot_of(tab)),
                    data: json!({}),
                })
            }
            other => Ok(ActionResult {
                ok: true,
                details: format!("mock handled `{}`", other.kind_name()),
                snapshot: None,
                data: json!({ "profile": match session.config.profile {
                    ProfileKind::Isolated => "isolated",
                    ProfileKind::Persistent => "persistent",
                }}),
            }),
        }
    }
}
