//! Browser tools — production default uses fail-closed Playwright engine.

use std::sync::Arc;
use std::time::Duration;

use agent_browser::{
    BrowserAction, BrowserService, BrowserSessionConfig, PlaywrightBrowserEngine,
};
use agent_core::{Tool, ToolContext, ToolError, ToolOutcome};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Mutex;

struct BrowserState {
    service: BrowserService,
    session_id: Option<String>,
    config: BrowserSessionConfig,
}

pub struct BrowserNavigateTool {
    state: Arc<Mutex<BrowserState>>,
}

pub struct BrowserSnapshotTool {
    state: Arc<Mutex<BrowserState>>,
}

impl BrowserNavigateTool {
    fn new(state: Arc<Mutex<BrowserState>>) -> Self {
        Self { state }
    }
}

impl BrowserSnapshotTool {
    fn new(state: Arc<Mutex<BrowserState>>) -> Self {
        Self { state }
    }
}

#[async_trait]
impl Tool for BrowserNavigateTool {
    fn name(&self) -> &str {
        "browser_navigate"
    }

    fn description(&self) -> &str {
        "Navigate the Agent OS browser runtime to a URL"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string" },
                "confirm_sensitive": { "type": "boolean" },
                "idempotency_key": { "type": "string" }
            },
            "required": ["url"]
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }

    async fn call(&self, arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let url = arguments
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::Message("url is required".into()))?
            .to_owned();
        let confirm = arguments
            .get("confirm_sensitive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut guard = self.state.lock().await;
        if guard.session_id.is_none() {
            let info = guard
                .service
                .start_session(guard.config.clone())
                .await
                .map_err(|e| ToolError::Message(e.to_string()))?;
            guard.session_id = Some(info.session_id);
        }
        let session_id = guard.session_id.clone().expect("session");
        let result = guard
            .service
            .run_action(
                &session_id,
                &guard.config,
                BrowserAction::Navigate { url },
                confirm,
            )
            .await
            .map_err(|e| ToolError::Message(e.to_string()))?;
        Ok(ToolOutcome::ok(
            json!({
                "ok": result.ok,
                "details": result.details,
                "data": result.data,
            })
            .to_string(),
        ))
    }
}

#[async_trait]
impl Tool for BrowserSnapshotTool {
    fn name(&self) -> &str {
        "browser_snapshot"
    }

    fn description(&self) -> &str {
        "Capture an accessibility snapshot of the active browser session"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "idempotency_key": { "type": "string" }
            }
        })
    }

    async fn call(&self, _arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let guard = self.state.lock().await;
        let session_id = guard
            .session_id
            .as_deref()
            .ok_or_else(|| ToolError::Message("no active browser session".into()))?;
        let snap = guard
            .service
            .snapshot(session_id)
            .await
            .map_err(|e| ToolError::Message(e.to_string()))?;
        Ok(ToolOutcome::ok(serde_json::to_string(&snap).unwrap_or_default()))
    }
}

fn build_browser_state(worker_path: Option<std::path::PathBuf>) -> Arc<Mutex<BrowserState>> {
    let engine = match worker_path {
        Some(path) => Arc::new(PlaywrightBrowserEngine::with_worker(path))
            as Arc<dyn agent_browser::BrowserEngine>,
        None => Arc::new(PlaywrightBrowserEngine::unconfigured())
            as Arc<dyn agent_browser::BrowserEngine>,
    };
    Arc::new(Mutex::new(BrowserState {
        service: BrowserService::new(engine),
        session_id: None,
        config: BrowserSessionConfig::default(),
    }))
}

pub fn register_browser_tools(
    registry: &mut agent_core::ToolRegistry,
    worker_path: Option<std::path::PathBuf>,
) {
    let state = build_browser_state(worker_path);
    registry.register(Arc::new(BrowserNavigateTool::new(state.clone())));
    registry.register(Arc::new(BrowserSnapshotTool::new(state)));
}
