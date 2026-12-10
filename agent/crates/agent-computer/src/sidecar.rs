//! JSON-Lines stdio client for the out-of-process `orca-computerd` sidecar.

use std::path::PathBuf;
use std::process::Stdio;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::adapter::{AdapterCapabilities, DesktopPlatformAdapter};
use crate::error::{ComputerError, ComputerResult};
use crate::protocol::{
    ActionVerification, DesktopAction, IpcRequest, IpcResponse, ScreenObservation, SessionConfig,
    SessionInfo, WindowInfo,
};

struct SidecarPipes {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    child: Child,
}

/// Spawns and speaks to `orca-computerd` over newline-delimited JSON.
pub struct SidecarDesktopAdapter {
    binary: PathBuf,
    extra_args: Vec<String>,
    pipes: Mutex<Option<SidecarPipes>>,
    emergency: Mutex<bool>,
}

impl SidecarDesktopAdapter {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            extra_args: vec!["--stdio".into()],
            pipes: Mutex::new(None),
            emergency: Mutex::new(false),
        }
    }

    /// Full argv after the binary (must include `--stdio`).
    pub fn with_args(binary: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            binary: binary.into(),
            extra_args: args,
            pipes: Mutex::new(None),
            emergency: Mutex::new(false),
        }
    }

    async fn ensure_started(&self) -> ComputerResult<()> {
        let mut guard = self.pipes.lock().await;
        if guard.is_some() {
            return Ok(());
        }
        let mut child = Command::new(&self.binary)
            .args(&self.extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ComputerError::Ipc(format!("failed to spawn sidecar: {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ComputerError::Ipc("sidecar stdin missing".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ComputerError::Ipc("sidecar stdout missing".into()))?;
        *guard = Some(SidecarPipes {
            stdin,
            stdout: BufReader::new(stdout),
            child,
        });
        Ok(())
    }

    async fn call(&self, method: &str, params: Value) -> ComputerResult<Value> {
        self.ensure_started().await?;
        let request = IpcRequest::new(method, params);
        let mut line = serde_json::to_string(&request)?;
        line.push('\n');

        let mut guard = self.pipes.lock().await;
        let pipes = guard
            .as_mut()
            .ok_or_else(|| ComputerError::Ipc("sidecar not running".into()))?;
        pipes
            .stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| ComputerError::Ipc(e.to_string()))?;
        pipes
            .stdin
            .flush()
            .await
            .map_err(|e| ComputerError::Ipc(e.to_string()))?;

        let mut response_line = String::new();
        let n = pipes
            .stdout
            .read_line(&mut response_line)
            .await
            .map_err(|e| ComputerError::Ipc(e.to_string()))?;
        if n == 0 {
            return Err(ComputerError::Ipc("sidecar closed stdout".into()));
        }
        let response: IpcResponse = serde_json::from_str(response_line.trim())?;
        if response.id != request.id {
            return Err(ComputerError::Ipc(format!(
                "response id mismatch: expected {}, got {}",
                request.id, response.id
            )));
        }
        if let Some(err) = response.error {
            return Err(ComputerError::Ipc(format!("{}: {}", err.code, err.message)));
        }
        response
            .result
            .ok_or_else(|| ComputerError::Ipc("missing result".into()))
    }

    /// Instantly kills the sidecar process (emergency path).
    pub async fn kill_sidecar(&self) -> ComputerResult<()> {
        *self.emergency.lock().await = true;
        let mut guard = self.pipes.lock().await;
        if let Some(mut pipes) = guard.take() {
            let _ = pipes.child.kill().await;
        }
        Ok(())
    }
}

#[async_trait]
impl DesktopPlatformAdapter for SidecarDesktopAdapter {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            platform: "sidecar".into(),
            screenshots: true,
            accessibility_tree: true,
            ocr: false,
            mouse: true,
            keyboard: true,
            window_management: true,
        }
    }

    async fn start_session(&self, config: SessionConfig) -> ComputerResult<SessionInfo> {
        let value = self
            .call("session.start", serde_json::to_value(config)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    async fn stop_session(&self, session_id: &str) -> ComputerResult<()> {
        self.call("session.stop", json!({ "session_id": session_id }))
            .await?;
        Ok(())
    }

    async fn emergency_stop(&self) -> ComputerResult<()> {
        let _ = self.call("emergency.stop", json!({})).await;
        self.kill_sidecar().await
    }

    async fn is_emergency_stopped(&self) -> bool {
        *self.emergency.lock().await
    }

    async fn observe(&self, session_id: &str) -> ComputerResult<ScreenObservation> {
        let value = self
            .call("observe.screen", json!({ "session_id": session_id }))
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    async fn list_applications(&self, session_id: &str) -> ComputerResult<Vec<WindowInfo>> {
        let value = self
            .call("observe.apps", json!({ "session_id": session_id }))
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    async fn execute_action(
        &self,
        session_id: &str,
        action: DesktopAction,
    ) -> ComputerResult<ActionVerification> {
        let value = self
            .call(
                "action.execute",
                json!({
                    "session_id": session_id,
                    "action": action,
                }),
            )
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    async fn indicator_visible(&self, session_id: &str) -> ComputerResult<bool> {
        let value = self
            .call("session.indicator", json!({ "session_id": session_id }))
            .await?;
        Ok(value
            .get("visible")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }
}

