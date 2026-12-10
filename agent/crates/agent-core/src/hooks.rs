//! Cursor-compatible agent hooks (`.cursor/hooks.json` / `.orca/hooks.json`).
//!
//! Observation (REA on Cursor 3.33.34 `cursor-agent-host`): hooks are versioned JSON with a
//! `hooks` map of event name → command entries (`command`, `matcher`, `timeout`, `failClosed`).
//! Events include `preToolUse`, `postToolUse`, `postToolUseFailure`, `beforeSubmitPrompt`,
//! `stop`, `afterAgentResponse`, `sessionStart`, and shell/MCP/file variants.
//!
//! ORRRCSVS runs **command** hooks only (prompt hooks deferred). Stdin is JSON; stdout may
//! return `permission` (`allow`/`deny`/`ask`), `user_message`, `agent_message`,
//! `additional_context`, or `updated_input`. Exit `2` denies; other failures fail open unless
//! `failClosed` is true.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Known hook event names (Cursor / Claude-compatible spellings).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HookEvent {
    SessionStart,
    SessionEnd,
    PreToolUse,
    PostToolUse,
    PostToolUseFailure,
    BeforeShellExecution,
    AfterShellExecution,
    BeforeMcpExecution,
    AfterMcpExecution,
    BeforeReadFile,
    AfterFileEdit,
    BeforeSubmitPrompt,
    Stop,
    AfterAgentResponse,
    AfterAgentThought,
    SubagentStart,
    SubagentStop,
}

impl HookEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "sessionStart",
            Self::SessionEnd => "sessionEnd",
            Self::PreToolUse => "preToolUse",
            Self::PostToolUse => "postToolUse",
            Self::PostToolUseFailure => "postToolUseFailure",
            Self::BeforeShellExecution => "beforeShellExecution",
            Self::AfterShellExecution => "afterShellExecution",
            Self::BeforeMcpExecution => "beforeMCPExecution",
            Self::AfterMcpExecution => "afterMCPExecution",
            Self::BeforeReadFile => "beforeReadFile",
            Self::AfterFileEdit => "afterFileEdit",
            Self::BeforeSubmitPrompt => "beforeSubmitPrompt",
            Self::Stop => "stop",
            Self::AfterAgentResponse => "afterAgentResponse",
            Self::AfterAgentThought => "afterAgentThought",
            Self::SubagentStart => "subagentStart",
            Self::SubagentStop => "subagentStop",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "sessionStart" => Self::SessionStart,
            "sessionEnd" => Self::SessionEnd,
            "preToolUse" | "PreToolUse" => Self::PreToolUse,
            "postToolUse" | "PostToolUse" => Self::PostToolUse,
            "postToolUseFailure" => Self::PostToolUseFailure,
            "beforeShellExecution" => Self::BeforeShellExecution,
            "afterShellExecution" => Self::AfterShellExecution,
            "beforeMCPExecution" => Self::BeforeMcpExecution,
            "afterMCPExecution" => Self::AfterMcpExecution,
            "beforeReadFile" => Self::BeforeReadFile,
            "afterFileEdit" => Self::AfterFileEdit,
            "beforeSubmitPrompt" => Self::BeforeSubmitPrompt,
            "stop" => Self::Stop,
            "afterAgentResponse" => Self::AfterAgentResponse,
            "afterAgentThought" => Self::AfterAgentThought,
            "subagentStart" => Self::SubagentStart,
            "subagentStop" => Self::SubagentStop,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookDefinition {
    pub command: String,
    pub matcher: Option<String>,
    pub timeout_secs: u64,
    pub fail_closed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookConfig {
    pub version: u32,
    pub hooks: BTreeMap<String, Vec<HookDefinition>>,
    pub problems: Vec<String>,
    pub sources: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookDecision {
    pub permission: HookPermission,
    pub user_message: Option<String>,
    pub agent_message: Option<String>,
    pub additional_context: Option<String>,
    pub updated_input: Option<Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HookPermission {
    #[default]
    Allow,
    Deny,
    Ask,
}

impl HookPermission {
    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "deny" | "block" | "permission_denied" => Self::Deny,
            "ask" | "permission" => Self::Ask,
            _ => Self::Allow,
        }
    }
}

#[derive(Deserialize)]
struct HooksFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    hooks: BTreeMap<String, Vec<RawHook>>,
}

#[derive(Deserialize)]
struct RawHook {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    matcher: Option<String>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default, rename = "failClosed")]
    fail_closed: bool,
    #[serde(default, rename = "type")]
    hook_type: Option<String>,
}

impl HookConfig {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let file: HooksFile = serde_json::from_str(text).map_err(|e| e.to_string())?;
        if file.version == 0 {
            return Err("hooks.json missing numeric version".into());
        }
        let mut config = Self { version: file.version, hooks: BTreeMap::new(), problems: Vec::new(), sources: Vec::new() };
        for (event, entries) in file.hooks {
            if HookEvent::parse(&event).is_none() {
                config.problems.push(format!("unknown hook event `{event}` (kept for forward compatibility)"));
            }
            let mut defs = Vec::new();
            for raw in entries {
                if raw.hook_type.as_deref() == Some("prompt") {
                    config.problems.push(format!("prompt hook for `{event}` skipped (command hooks only)"));
                    continue;
                }
                let Some(command) = raw.command.filter(|c| !c.trim().is_empty()) else {
                    config.problems.push(format!("hook for `{event}` missing command"));
                    continue;
                };
                defs.push(HookDefinition {
                    command,
                    matcher: raw.matcher.filter(|m| !m.is_empty() && m != "*"),
                    timeout_secs: raw.timeout.unwrap_or(15).clamp(1, 300),
                    fail_closed: raw.fail_closed,
                });
            }
            if !defs.is_empty() {
                config.hooks.insert(event, defs);
            }
        }
        Ok(config)
    }

    /// Merge user (lowest) then project `.cursor` then `.orca` (highest).
    pub fn load(workspace_root: &Path, user_home: Option<&Path>) -> Self {
        let mut sources = Vec::new();
        if let Some(home) = user_home {
            sources.push(home.join(".cursor").join("hooks.json"));
            sources.push(home.join(".orca").join("hooks.json"));
        }
        sources.push(workspace_root.join(".cursor").join("hooks.json"));
        sources.push(workspace_root.join(".orca").join("hooks.json"));

        let mut merged = Self::empty();
        for path in sources {
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            match Self::parse(&text) {
                Ok(mut cfg) => {
                    merged.problems.extend(cfg.problems.drain(..));
                    merged.version = cfg.version.max(merged.version);
                    merged.sources.push(path);
                    for (event, defs) in cfg.hooks {
                        merged.hooks.entry(event).or_default().extend(defs);
                    }
                }
                Err(error) => merged.problems.push(format!("{}: {error}", path.display())),
            }
        }
        merged
    }

    pub fn for_event(&self, event: HookEvent) -> Vec<&HookDefinition> {
        self.hooks.get(event.as_str()).map(|v| v.iter().collect()).unwrap_or_default()
    }
}

/// Runner that executes matching command hooks for one workspace.
#[derive(Clone, Debug, Default)]
pub struct HookRunner {
    pub config: HookConfig,
    pub workspace_root: PathBuf,
}

impl HookRunner {
    pub fn load(workspace_root: impl Into<PathBuf>, user_home: Option<&Path>) -> Self {
        let workspace_root = workspace_root.into();
        let config = HookConfig::load(&workspace_root, user_home);
        Self { config, workspace_root }
    }

    pub async fn fire(&self, event: HookEvent, matcher_value: Option<&str>, payload: Value) -> HookDecision {
        let mut decision = HookDecision::default();
        let mut payload = payload;
        for def in self.config.for_event(event) {
            if let Some(matcher) = &def.matcher {
                let Some(value) = matcher_value else { continue };
                if !matcher_matches(matcher, value) {
                    continue;
                }
            }
            match run_command_hook(def, &self.workspace_root, &payload).await {
                HookRun::Ok(out) => {
                    if let Some(perm) = out.get("permission").and_then(Value::as_str) {
                        decision.permission = HookPermission::parse(perm);
                    }
                    if let Some(msg) = out.get("user_message").and_then(Value::as_str) {
                        decision.user_message = Some(msg.to_owned());
                    }
                    if let Some(msg) = out.get("agent_message").and_then(Value::as_str) {
                        decision.agent_message = Some(msg.to_owned());
                    }
                    if let Some(ctx) = out.get("additional_context").and_then(Value::as_str) {
                        let extra = ctx.to_owned();
                        decision.additional_context = Some(match decision.additional_context.take() {
                            Some(prev) => format!("{prev}\n{extra}"),
                            None => extra,
                        });
                    }
                    if let Some(updated) = out.get("updated_input").cloned() {
                        decision.updated_input = Some(updated.clone());
                        if let Some(obj) = payload.as_object_mut() {
                            obj.insert("tool_input".into(), updated);
                        }
                    }
                    if decision.permission == HookPermission::Deny {
                        return decision;
                    }
                }
                HookRun::Deny(message) => {
                    decision.permission = HookPermission::Deny;
                    decision.user_message = Some(message);
                    return decision;
                }
                HookRun::Fail(message) => {
                    if def.fail_closed {
                        decision.permission = HookPermission::Deny;
                        decision.user_message = Some(message);
                        return decision;
                    }
                }
            }
        }
        decision
    }

    pub fn tool_payload(tool: &str, tool_input: &Value, extra: Value) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("hook_event_name".into(), json!(HookEvent::PreToolUse.as_str()));
        map.insert("tool_name".into(), json!(tool));
        map.insert("tool_input".into(), tool_input.clone());
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj {
                map.insert(k.clone(), v.clone());
            }
        }
        Value::Object(map)
    }
}

enum HookRun {
    Ok(Value),
    Deny(String),
    Fail(String),
}

async fn run_command_hook(def: &HookDefinition, cwd: &Path, payload: &Value) -> HookRun {
    let command = resolve_command(&def.command, cwd);
    let mut child = match Command::new(if cfg!(windows) { "bash" } else { "sh" })
        .arg("-lc")
        .arg(&command)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return HookRun::Fail(format!("spawn hook `{command}`: {error}")),
    };

    if let Some(mut stdin) = child.stdin.take() {
        let body = payload.to_string();
        let _ = stdin.write_all(body.as_bytes()).await;
    }

    let timeout = Duration::from_secs(def.timeout_secs);
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return HookRun::Fail(format!("hook `{command}`: {error}")),
        Err(_) => return HookRun::Fail(format!("hook `{command}` timed out after {}s", def.timeout_secs)),
    };

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.status.code() == Some(2) {
        return HookRun::Deny(if stdout.is_empty() { stderr } else { stdout });
    }
    if !output.status.success() {
        return HookRun::Fail(if stderr.is_empty() { format!("exit {}", output.status) } else { stderr });
    }
    if stdout.is_empty() {
        return HookRun::Ok(json!({}));
    }
    match serde_json::from_str::<Value>(&stdout) {
        Ok(value) => HookRun::Ok(value),
        Err(_) => HookRun::Ok(json!({ "additional_context": stdout })),
    }
}

fn resolve_command(command: &str, cwd: &Path) -> String {
    let trimmed = command.trim();
    if trimmed.starts_with('.') || trimmed.starts_with('/') || trimmed.contains('/') || trimmed.contains('\\') {
        let path = cwd.join(trimmed);
        if path.exists() {
            return path.display().to_string().replace('\\', "/");
        }
    }
    trimmed.to_owned()
}

fn matcher_matches(pattern: &str, value: &str) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    match regex::Regex::new(pattern) {
        Ok(re) => re.is_match(value),
        Err(_) => value.contains(pattern),
    }
}

/// Helper used by the loop for shell-specific events.
pub fn shell_command_from_args(arguments: &Value) -> Option<&str> {
    arguments.get("command").and_then(Value::as_str).or_else(|| arguments.get("cmd").and_then(Value::as_str))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn parses_cursor_style_hooks_json() {
        let cfg = HookConfig::parse(
            r#"{
              "version": 1,
              "hooks": {
                "stop": [{ "command": ".cursor/hooks/graphify-update.sh", "timeout": 15 }],
                "preToolUse": [{ "command": "./deny.sh", "matcher": "Shell|run_terminal", "failClosed": true }]
              }
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.for_event(HookEvent::Stop).len(), 1);
        assert_eq!(cfg.for_event(HookEvent::PreToolUse)[0].fail_closed, true);
    }

    #[test]
    fn loads_project_hooks_from_disk() {
        let dir = std::env::temp_dir().join(format!("orca-hooks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".cursor")).unwrap();
        fs::write(
            dir.join(".cursor/hooks.json"),
            r#"{"version":1,"hooks":{"beforeSubmitPrompt":[{"command":"echo {}"}]}}"#,
        )
        .unwrap();
        let cfg = HookConfig::load(&dir, None);
        assert_eq!(cfg.for_event(HookEvent::BeforeSubmitPrompt).len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn matcher_uses_regex() {
        assert!(matcher_matches("run_terminal|Shell", "run_terminal_cmd"));
        assert!(!matcher_matches("^Shell$", "run_terminal_cmd"));
    }
}
