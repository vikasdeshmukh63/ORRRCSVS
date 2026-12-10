//! Browser session service with sensitive-action gating and secret scrubbing.

use std::sync::Arc;

use crate::engine::BrowserEngine;
use crate::error::{BrowserError, BrowserResult};
use crate::protocol::{
    ActionResult, BrowserAction, BrowserSessionConfig, BrowserSessionInfo, PageSnapshot, TabInfo,
    page_looks_sensitive,
};
use crate::scrub::scrub_text;

pub struct BrowserService {
    engine: Arc<dyn BrowserEngine>,
}

impl BrowserService {
    pub fn new(engine: Arc<dyn BrowserEngine>) -> Self {
        Self { engine }
    }

    pub async fn start_session(
        &self,
        config: BrowserSessionConfig,
    ) -> BrowserResult<BrowserSessionInfo> {
        self.engine.start_session(config).await
    }

    pub async fn stop_session(&self, session_id: &str) -> BrowserResult<()> {
        self.engine.stop_session(session_id).await
    }

    pub async fn list_tabs(&self, session_id: &str) -> BrowserResult<Vec<TabInfo>> {
        self.engine.list_tabs(session_id).await
    }

    pub async fn snapshot(&self, session_id: &str) -> BrowserResult<PageSnapshot> {
        let mut snap = self.engine.snapshot(session_id).await?;
        for msg in &mut snap.console {
            msg.text = scrub_text(&msg.text);
        }
        Ok(snap)
    }

    /// Execute an action after sensitive-page confirmation checks.
    pub async fn run_action(
        &self,
        session_id: &str,
        config: &BrowserSessionConfig,
        action: BrowserAction,
        confirm_sensitive: bool,
    ) -> BrowserResult<ActionResult> {
        if action.may_submit() && config.require_confirmation_for_sensitive() {
            let snap = self.engine.snapshot(session_id).await?;
            let body_hint = snap
                .nodes
                .iter()
                .map(|n| n.name.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(kind) = page_looks_sensitive(&snap.url, &snap.title, &body_hint) {
                if !confirm_sensitive {
                    return Err(BrowserError::NeedsConfirmation {
                        action: action.kind_name().to_owned(),
                        reason: format!("page appears to involve {kind}"),
                    });
                }
            }
        }

        let mut result = self.engine.execute(session_id, action).await?;
        result.details = scrub_text(&result.details);
        if let Some(snap) = result.snapshot.as_mut() {
            for msg in &mut snap.console {
                msg.text = scrub_text(&msg.text);
            }
        }
        // Never return cookie jars in tool payloads.
        if let Some(obj) = result.data.as_object_mut() {
            obj.remove("cookies");
            obj.remove("cookie");
            obj.remove("set-cookie");
        }
        Ok(result)
    }
}
