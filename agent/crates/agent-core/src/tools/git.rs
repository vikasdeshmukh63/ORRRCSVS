use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::process::Command;
use tokio::time::{Duration, timeout};

use super::{Tool, ToolContext, ToolError, ToolOutcome};

pub struct GitTool;

/// Subcommands that only read.
const ALLOWED: &[&str] = &["status", "diff", "log", "show", "blame", "ls-files", "rev-parse", "describe", "branch"];

/// Flags that write files, run configured programs or point git somewhere else.
const DENIED_FLAGS: &[&str] = &["--output", "-o", "--ext-diff", "--textconv", "-c", "-C", "--exec-path", "--git-dir", "--work-tree", "--upload-pack", "--open-files-in-pager", "-O", "--no-index"];

const MAX_OUTPUT: usize = 24_000;

/// The arguments after `git`, checked: a read-only subcommand and no flag that writes or redirects.
pub(super) fn check_args(arguments: &Value) -> Result<Vec<String>, ToolError> {
    let args: Vec<String> = match arguments.get("args").or_else(|| arguments.get("command")) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        // Small models write the whole command line as one string.
        Some(Value::String(line)) => line.split_whitespace().map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    let args: Vec<String> = if args.first().is_some_and(|first| first == "git") { args[1..].to_vec() } else { args };
    let Some(subcommand) = args.first() else {
        return Err(ToolError::Message("args is empty; try [\"status\", \"--short\"]".into()));
    };
    if !ALLOWED.contains(&subcommand.as_str()) {
        return Err(ToolError::Message(format!("git `{subcommand}` is not allowed here; read-only: {}. Use run_terminal for the rest", ALLOWED.join(", "))));
    }
    for arg in &args[1..] {
        let flag = arg.split('=').next().unwrap_or(arg);
        if DENIED_FLAGS.contains(&flag) || arg.starts_with("--output") {
            return Err(ToolError::Message(format!("git flag `{arg}` is not allowed")));
        }
        // `git branch <name>` would create one: only flags are allowed.
        if subcommand == "branch" && !arg.starts_with('-') {
            return Err(ToolError::Message("git branch only lists branches here (flags like -a, -r, -v)".into()));
        }
    }
    Ok(args)
}

#[async_trait]
impl Tool for GitTool {
    fn name(&self) -> &str {
        "git"
    }

    fn description(&self) -> &str {
        "Read-only git in the workspace: status, diff, log, show, blame, ls-files, rev-parse, describe, branch (list). `args` is the list after `git`, e.g. [\"diff\", \"--stat\"]."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "args": { "type": "array", "items": { "type": "string" }, "description": "Arguments after `git`, e.g. [\"log\", \"--oneline\", \"-10\"]" }
            },
            "required": ["args"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args = check_args(&arguments)?;
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(&cx.workspace_root)
            .arg("--no-pager")
            .args(&args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);

        let output = timeout(Duration::from_secs(20), command.output())
            .await
            .map_err(|_| ToolError::Message("git timed out after 20 s".into()))?
            .map_err(|error| ToolError::Message(format!("could not run git: {error}")))?;
        let mut body = String::from_utf8_lossy(&output.stdout).into_owned();
        if body.chars().count() > MAX_OUTPUT {
            body = body.chars().take(MAX_OUTPUT).collect();
            body.push_str("\n… output cut; narrow it with a path or a limit like -n 20");
        }
        if output.status.success() {
            if body.trim().is_empty() {
                body = "(no output)".into();
            }
            Ok(ToolOutcome::ok(body))
        } else {
            Ok(ToolOutcome::err(format!("git exited with {}\n{}{}", output.status.code().unwrap_or(-1), body, String::from_utf8_lossy(&output.stderr))))
        }
    }
}

/// Approval-gated local git workflow tool (`add`, `commit`, `checkout`, `switch`, `branch`, `stash`, `restore`).
/// Remote pushes and destructive flags (`--force`, `-f`, `reset --hard`, `clean`) are always refused.
pub struct GitWriteTool;

const WRITE_ALLOWED: &[&str] = &["add", "commit", "checkout", "switch", "branch", "stash", "restore"];
const WRITE_DENIED_FLAGS: &[&str] = &[
    "--force",
    "-f",
    "--hard",
    "--exec-path",
    "--git-dir",
    "--work-tree",
    "--upload-pack",
    "-c",
    "-C",
];

pub(super) fn check_write_args(arguments: &Value) -> Result<Vec<String>, ToolError> {
    let args: Vec<String> = match arguments.get("args").or_else(|| arguments.get("command")) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        Some(Value::String(line)) => line.split_whitespace().map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    let args: Vec<String> = if args.first().is_some_and(|first| first == "git") { args[1..].to_vec() } else { args };
    let Some(subcommand) = args.first() else {
        return Err(ToolError::Message("args is empty; try [\"stash\", \"list\"] or [\"checkout\", \"-b\", \"feat/x\"]".into()));
    };
    if !WRITE_ALLOWED.contains(&subcommand.as_str()) {
        return Err(ToolError::Message(format!(
            "git_write `{subcommand}` is not allowed; permitted subcommands: {}",
            WRITE_ALLOWED.join(", ")
        )));
    }
    for arg in &args[1..] {
        let flag = arg.split('=').next().unwrap_or(arg);
        if WRITE_DENIED_FLAGS.contains(&flag) {
            return Err(ToolError::Message(format!("destructive or unsafe git flag `{arg}` is refused")));
        }
    }
    Ok(args)
}

#[async_trait]
impl Tool for GitWriteTool {
    fn name(&self) -> &str {
        "git_write"
    }

    fn description(&self) -> &str {
        "Approval-gated local git operations: add, commit, checkout, switch, branch, stash, restore. Never pushes or force-resets. `args` is the list after `git`."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "args": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Arguments after `git`, e.g. [\"checkout\", \"-b\", \"feat/auth\"] or [\"commit\", \"-m\", \"feat: add auth\"]"
                }
            },
            "required": ["args"]
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if !cx.terminal_approved {
            return Err(ToolError::Message("git_write requires user approval".into()));
        }
        let mut args = check_write_args(&arguments)?;
        // Cursor-compatible commit attribution (Source Control → attributeCommitsToAgent).
        if args.first().map(String::as_str) == Some("commit") {
            let user_home = std::env::var_os("ORCA_USER_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME")
                        .or_else(|| std::env::var_os("USERPROFILE"))
                        .map(|h| PathBuf::from(h).join(".orca").join("User"))
                });
            if let Some(home) = user_home {
                if let Some(trailer) = crate::AgentSettings::load(&home).source_control.commit_coauthor_trailer() {
                    if !args.iter().any(|a| a.contains("Co-authored-by:")) {
                        args.push("--trailer".into());
                        args.push(trailer.to_owned());
                    }
                }
            }
        }
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(&cx.workspace_root)
            .arg("--no-pager")
            .args(&args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);

        let output = timeout(Duration::from_secs(25), command.output())
            .await
            .map_err(|_| ToolError::Message("git_write timed out after 25 s".into()))?
            .map_err(|error| ToolError::Message(format!("could not run git: {error}")))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{stdout}{stderr}");
        if output.status.success() {
            Ok(ToolOutcome::ok(if combined.trim().is_empty() { "(ok)".into() } else { combined }))
        } else {
            Ok(ToolOutcome::err(format!("git exited with {}\n{combined}", output.status.code().unwrap_or(-1))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_subcommands_pass() {
        assert_eq!(check_args(&json!({ "args": ["status", "--short"] })).unwrap(), ["status", "--short"]);
        assert_eq!(check_args(&json!({ "args": "git log --oneline -5" })).unwrap(), ["log", "--oneline", "-5"]);
        assert!(check_args(&json!({ "args": ["branch", "-a"] })).is_ok());
    }

    #[test]
    fn writing_subcommands_and_flags_are_refused() {
        for args in [json!(["commit", "-m", "x"]), json!(["push"]), json!(["diff", "--output=out.txt"]), json!(["-c", "core.pager=sh", "log"]), json!(["branch", "new-branch"]), json!(["log", "-o", "x"]), json!([])] {
            assert!(check_args(&json!({ "args": args })).is_err(), "{args}");
        }
        assert!(check_write_args(&json!({ "args": ["commit", "-m", "feat: test"] })).is_ok());
        assert!(check_write_args(&json!({ "args": ["push", "origin", "main"] })).is_err());
        assert!(check_write_args(&json!({ "args": ["checkout", "--force", "main"] })).is_err());
    }
}
