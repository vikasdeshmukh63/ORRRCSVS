//! Terminal tools backed by `TerminalPool` (real PTY/process execution).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_core::{Tool, ToolContext, ToolError, ToolOutcome};
use agent_terminal::TerminalPool;
use async_trait::async_trait;
use serde_json::{Value, json};

pub struct TerminalStartTool {
    pool: TerminalPool,
    default_approved: bool,
}

pub struct TerminalPollTool {
    pool: TerminalPool,
}

pub struct TerminalKillTool {
    pool: TerminalPool,
}

impl TerminalStartTool {
    pub fn new(pool: TerminalPool, default_approved: bool) -> Self {
        Self {
            pool,
            default_approved,
        }
    }
}

impl TerminalPollTool {
    pub fn new(pool: TerminalPool) -> Self {
        Self { pool }
    }
}

impl TerminalKillTool {
    pub fn new(pool: TerminalPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl Tool for TerminalStartTool {
    fn name(&self) -> &str {
        "terminal_start"
    }

    fn description(&self) -> &str {
        "Start a managed shell command through the Agent OS terminal pool"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "cwd": { "type": "string" },
                "approved": { "type": "boolean" },
                "wait": { "type": "boolean" },
                "idempotency_key": { "type": "string" }
            },
            "required": ["command"]
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let command = arguments
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::Message("command is required".into()))?;
        let cwd = arguments
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        let approved = arguments
            .get("approved")
            .and_then(|v| v.as_bool())
            .unwrap_or(self.default_approved || cx.terminal_approved);
        let wait = arguments
            .get("wait")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let info = self
            .pool
            .start(command, cwd.as_deref(), approved)
            .await
            .map_err(|e| ToolError::Message(e.to_string()))?;

        if wait {
            let output = self
                .pool
                .wait(&info.session_id)
                .await
                .map_err(|e| ToolError::Message(e.to_string()))?;
            let payload = json!({
                "session_id": output.info.session_id,
                "status": format!("{:?}", output.info.status).to_ascii_lowercase(),
                "exit_code": output.info.exit_code,
                "stdout": output.stdout,
                "stderr": output.stderr,
                "command": output.info.command,
            });
            if output.info.exit_code.unwrap_or(0) != 0 {
                return Ok(ToolOutcome::err(payload.to_string()));
            }
            return Ok(ToolOutcome::ok(payload.to_string()));
        }

        Ok(ToolOutcome::ok(
            json!({
                "session_id": info.session_id,
                "status": "running",
                "command": info.command,
                "pid": info.pid,
            })
            .to_string(),
        ))
    }
}

#[async_trait]
impl Tool for TerminalPollTool {
    fn name(&self) -> &str {
        "terminal_poll"
    }

    fn description(&self) -> &str {
        "Poll stdout/stderr for a managed terminal session"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "session_id": { "type": "string" },
                "idempotency_key": { "type": "string" }
            },
            "required": ["session_id"]
        })
    }

    async fn call(&self, arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let session_id = arguments
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::Message("session_id is required".into()))?;
        let output = self
            .pool
            .poll(session_id)
            .await
            .map_err(|e| ToolError::Message(e.to_string()))?;
        Ok(ToolOutcome::ok(
            json!({
                "session_id": output.info.session_id,
                "status": format!("{:?}", output.info.status).to_ascii_lowercase(),
                "exit_code": output.info.exit_code,
                "stdout": output.stdout,
                "stderr": output.stderr,
            })
            .to_string(),
        ))
    }
}

#[async_trait]
impl Tool for TerminalKillTool {
    fn name(&self) -> &str {
        "terminal_kill"
    }

    fn description(&self) -> &str {
        "Kill a managed terminal session and its process tree"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "session_id": { "type": "string" },
                "idempotency_key": { "type": "string" }
            },
            "required": ["session_id"]
        })
    }

    async fn call(&self, arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let session_id = arguments
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::Message("session_id is required".into()))?;
        let info = self
            .pool
            .kill(session_id)
            .await
            .map_err(|e| ToolError::Message(e.to_string()))?;
        Ok(ToolOutcome::ok(
            json!({
                "session_id": info.session_id,
                "status": format!("{:?}", info.status).to_ascii_lowercase(),
                "exit_code": info.exit_code,
            })
            .to_string(),
        ))
    }
}

pub fn register_terminal_tools(
    registry: &mut agent_core::ToolRegistry,
    pool: TerminalPool,
    default_approved: bool,
) {
    let start = Arc::new(TerminalStartTool::new(pool.clone(), default_approved));
    let poll = Arc::new(TerminalPollTool::new(pool.clone()));
    let kill = Arc::new(TerminalKillTool::new(pool));
    registry.register(start);
    registry.register(poll);
    registry.register(kill);
}
