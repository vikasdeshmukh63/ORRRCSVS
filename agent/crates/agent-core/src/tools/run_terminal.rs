use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::process::Stdio;
use tokio::process::Command;
use tokio::time::{Duration, timeout};

use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct RunTerminalArgs {
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Start it and return at once (a dev server, a watcher).
    #[serde(default)]
    pub is_background: bool,
}

fn default_timeout_ms() -> u64 {
    30_000
}

pub struct RunTerminalTool;

const MAX_OUTPUT_CHARS: usize = 30_000;

/// Long output keeps its start and its end (where the errors usually are).
fn shorten(body: String) -> String {
    let count = body.chars().count();
    if count <= MAX_OUTPUT_CHARS {
        return body;
    }
    let head: String = body.chars().take(10_000).collect();
    let tail: String = body.chars().skip(count - 18_000).collect();
    format!("{head}
… {} characters left out …
{tail}", count - 28_000)
}

#[async_trait]
impl Tool for RunTerminalTool {
    fn name(&self) -> &str {
        "run_terminal_cmd"
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }

    fn description(&self) -> &str {
        "Propose a command to run in a shell at the workspace root; the user approves it before it runs. Use non-interactive flags          (e.g. --yes) and pipe pagers to cat (`git log | cat`). Set is_background for a command that does not finish by itself, such as a dev server.          Commands time out after timeout_ms (default 30000)."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "The command to run" },
                "is_background": { "type": "boolean", "description": "Start it and return without waiting" },
                "cwd": { "type": "string", "description": "Folder to run it in, relative to the workspace" },
                "timeout_ms": { "type": "integer", "minimum": 1 },
                "explanation": { "type": "string", "description": "One sentence on why this command is run" }
            },
            "required": ["command"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if !cx.terminal_approved {
            return Err(ToolError::Message("running commands needs the user's approval, and none was given".into()));
        }
        let args: RunTerminalArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let cwd = match args.cwd.as_deref() {
            Some(path) => cx.ensure_inside_workspace(std::path::Path::new(path))?,
            None => cx.workspace_root.clone(),
        };

        #[cfg(windows)]
        let mut command = {
            let mut command = Command::new("cmd");
            command.arg("/C").arg(&args.command);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = Command::new("sh");
            command.arg("-c").arg(&args.command);
            command
        };
        // No console window, no waiting on input, and the process dies with a timed-out or stopped run.
        command.current_dir(&cwd).stdin(Stdio::null());
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        if args.is_background {
            command.stdout(Stdio::null()).stderr(Stdio::null());
            let child = command.spawn()?;
            return Ok(ToolOutcome::ok(format!("started in the background (process {})", child.id().unwrap_or_default())));
        }
        command.kill_on_drop(true);

        let output = timeout(Duration::from_millis(args.timeout_ms), command.output())
            .await
            .map_err(|_| ToolError::Message(format!("timed out after {} ms", args.timeout_ms)))?
            .map_err(ToolError::from)?;

        let mut body = String::new();
        body.push_str(&String::from_utf8_lossy(&output.stdout));
        if !output.stderr.is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&String::from_utf8_lossy(&output.stderr));
        }
        let body = shorten(body);
        let status = output.status.code().unwrap_or(-1);
        if output.status.success() {
            Ok(ToolOutcome::ok(body))
        } else {
            Ok(ToolOutcome::err(format!("exit {status}\n{body}")))
        }
    }
}
