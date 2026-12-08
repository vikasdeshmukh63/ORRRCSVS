//! Computer-use tools — sidecar when configured, otherwise fail closed (no fake success).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_computer::{
    AdapterCapabilities, ComputerUseService, DesktopAction, DesktopPlatformAdapter,
    EmergencyStopHandle, SessionConfig, SidecarDesktopAdapter,
};
use agent_core::{Tool, ToolContext, ToolError, ToolOutcome};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// Adapter used when `orca-computerd` is not configured.
struct FailClosedDesktopAdapter;

#[async_trait]
impl DesktopPlatformAdapter for FailClosedDesktopAdapter {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            platform: "unavailable".into(),
            ..AdapterCapabilities::default()
        }
    }

    async fn start_session(
        &self,
        _config: agent_computer::SessionConfig,
    ) -> agent_computer::ComputerResult<agent_computer::SessionInfo> {
        Err(agent_computer::ComputerError::Invalid(
            "orca-computerd not configured; computer tools fail closed".into(),
        ))
    }

    async fn stop_session(&self, _session_id: &str) -> agent_computer::ComputerResult<()> {
        Err(agent_computer::ComputerError::Invalid(
            "orca-computerd not configured".into(),
        ))
    }

    async fn emergency_stop(&self) -> agent_computer::ComputerResult<()> {
        Ok(())
    }

    async fn is_emergency_stopped(&self) -> bool {
        false
    }

    async fn observe(
        &self,
        _session_id: &str,
    ) -> agent_computer::ComputerResult<agent_computer::ScreenObservation> {
        Err(agent_computer::ComputerError::Invalid(
            "orca-computerd not configured".into(),
        ))
    }

    async fn list_applications(
        &self,
        _session_id: &str,
    ) -> agent_computer::ComputerResult<Vec<agent_computer::WindowInfo>> {
        Err(agent_computer::ComputerError::Invalid(
            "orca-computerd not configured".into(),
        ))
    }

    async fn execute_action(
        &self,
        _session_id: &str,
        _action: DesktopAction,
    ) -> agent_computer::ComputerResult<agent_computer::ActionVerification> {
        Err(agent_computer::ComputerError::Invalid(
            "orca-computerd not configured".into(),
        ))
    }

    async fn indicator_visible(&self, _session_id: &str) -> agent_computer::ComputerResult<bool> {
        Ok(false)
    }
}

struct ComputerState {
    service: ComputerUseService,
    session_id: Option<String>,
    config: SessionConfig,
}

pub struct ComputerScreenshotTool {
    state: Arc<Mutex<ComputerState>>,
}

pub struct ComputerClickTool {
    state: Arc<Mutex<ComputerState>>,
}

impl ComputerScreenshotTool {
    fn new(state: Arc<Mutex<ComputerState>>) -> Self {
        Self { state }
    }
}

impl ComputerClickTool {
    fn new(state: Arc<Mutex<ComputerState>>) -> Self {
        Self { state }
    }
}

async fn ensure_session(state: &mut ComputerState) -> Result<String, ToolError> {
    if let Some(id) = &state.session_id {
        return Ok(id.clone());
    }
    let info = state
        .service
        .start_session(state.config.clone())
        .await
        .map_err(|e| ToolError::Message(e.to_string()))?;
    state.session_id = Some(info.session_id.clone());
    Ok(info.session_id)
}

#[async_trait]
impl Tool for ComputerScreenshotTool {
    fn name(&self) -> &str {
        "computer_screenshot"
    }

    fn description(&self) -> &str {
        "Capture a desktop screenshot through the computer-use runtime"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "window_id": { "type": "string" },
                "idempotency_key": { "type": "string" }
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }

    async fn call(&self, arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let mut guard = self.state.lock().await;
        let session_id = ensure_session(&mut guard).await?;
        let window_id = arguments
            .get("window_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned());
        let report = guard
            .service
            .run_step(
                &session_id,
                &guard.config,
                DesktopAction::Screenshot { window_id },
                None,
                false,
            )
            .await
            .map_err(|e| ToolError::Message(e.to_string()))?;
        if !report.executed {
            return Ok(ToolOutcome::err(
                json!({ "authorized": report.authorized, "executed": false }).to_string(),
            ));
        }
        Ok(ToolOutcome::ok(
            json!({
                "authorized": report.authorized,
                "executed": report.executed,
                "log": report.log,
            })
            .to_string(),
        ))
    }
}

#[async_trait]
impl Tool for ComputerClickTool {
    fn name(&self) -> &str {
        "computer_click"
    }

    fn description(&self) -> &str {
        "Click a UI element through the computer-use runtime (approval-gated)"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "x": { "type": "number" },
                "y": { "type": "number" },
                "authorization_token": { "type": "string" },
                "idempotency_key": { "type": "string" }
            },
            "required": ["x", "y"]
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }

    async fn call(&self, arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let x = arguments
            .get("x")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| ToolError::Message("x is required".into()))?;
        let y = arguments
            .get("y")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| ToolError::Message("y is required".into()))?;
        let token = arguments
            .get("authorization_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned());

        let mut guard = self.state.lock().await;
        let session_id = ensure_session(&mut guard).await?;
        let report = guard
            .service
            .run_step(
                &session_id,
                &guard.config,
                DesktopAction::Click {
                    selector: None,
                    point: Some(agent_computer::Point { x, y }),
                    button: Default::default(),
                    click_count: 1,
                },
                token.as_deref(),
                false,
            )
            .await
            .map_err(|e| ToolError::Message(e.to_string()))?;
        if !report.executed {
            return Ok(ToolOutcome::err(
                json!({ "authorized": report.authorized, "executed": false }).to_string(),
            ));
        }
        Ok(ToolOutcome::ok(
            json!({
                "authorized": report.authorized,
                "executed": report.executed,
            })
            .to_string(),
        ))
    }
}

fn build_computer_state(computerd_path: Option<PathBuf>) -> Arc<Mutex<ComputerState>> {
    let stop = EmergencyStopHandle::new();
    let adapter: Arc<dyn DesktopPlatformAdapter> = match computerd_path {
        Some(path) => Arc::new(SidecarDesktopAdapter::new(path)),
        None => Arc::new(FailClosedDesktopAdapter),
    };
    Arc::new(Mutex::new(ComputerState {
        service: ComputerUseService::new(adapter, stop),
        session_id: None,
        config: SessionConfig::default(),
    }))
}

pub fn register_computer_tools(
    registry: &mut agent_core::ToolRegistry,
    computerd_path: Option<PathBuf>,
) {
    let state = build_computer_state(computerd_path);
    registry.register(Arc::new(ComputerScreenshotTool::new(state.clone())));
    registry.register(Arc::new(ComputerClickTool::new(state)));
}
