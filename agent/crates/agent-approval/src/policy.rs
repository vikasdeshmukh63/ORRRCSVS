//! Deterministic policy evaluator (outside the LLM).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::ActionCategory;

/// Standing operator preferences for auto-allow / always-ask categories.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyConfig {
    /// Domains that may be fetched without HITL.
    #[serde(default)]
    pub trusted_web_domains: Vec<String>,
    /// When true, any computer.* action always asks.
    #[serde(default = "default_true")]
    pub ask_every_desktop_action: bool,
    /// When true, git push / force always asks.
    #[serde(default = "default_true")]
    pub ask_git_push: bool,
    /// Absolute or workspace-relative roots considered in-bounds.
    #[serde(default)]
    pub workspace_root: Option<PathBuf>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyVerdict {
    /// Run without creating an approval row.
    Allow,
    /// Previously approved for this task scope.
    TrustedForTask,
    /// Create / await HITL approval.
    RequireApproval { reason: String },
    /// Hard deny; do not offer approval.
    Deny { reason: String },
}

#[derive(Clone, Debug)]
pub struct ActionRequest {
    pub tool_name: String,
    pub category: ActionCategory,
    pub target_resource: String,
    pub arguments: Value,
    pub task_id: Option<String>,
}

/// Stateless policy engine shared by runtime + Command Center.
#[derive(Clone, Debug, Default)]
pub struct PolicyEngine {
    config: PolicyConfig,
}

impl PolicyEngine {
    pub fn new(config: PolicyConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &PolicyConfig {
        &self.config
    }

    pub fn with_workspace(mut self, root: impl Into<PathBuf>) -> Self {
        self.config.workspace_root = Some(root.into());
        self
    }

    /// Evaluate one proposed action. `task_scope_approved` is true when an
    /// `approve_for_task` grant already covers `(task_id, action_category)`.
    pub fn evaluate(
        &self,
        request: &ActionRequest,
        task_scope_approved: bool,
    ) -> PolicyVerdict {
        if task_scope_approved {
            return PolicyVerdict::TrustedForTask;
        }

        if let Some(root) = &self.config.workspace_root {
            for key in ["path", "file_path", "target_file", "cwd"] {
                if let Some(raw) = request.arguments.get(key).and_then(|v| v.as_str()) {
                    if escapes_workspace(root, raw) {
                        return PolicyVerdict::Deny {
                            reason: format!("`{raw}` escapes workspace root"),
                        };
                    }
                }
            }
            if !request.target_resource.is_empty()
                && looks_like_path(&request.target_resource)
                && escapes_workspace(root, &request.target_resource)
            {
                return PolicyVerdict::Deny {
                    reason: format!(
                        "target `{}` escapes workspace root",
                        request.target_resource
                    ),
                };
            }
        }

        let name = request.tool_name.to_ascii_lowercase();
        match request.category {
            ActionCategory::Payment => PolicyVerdict::RequireApproval {
                reason: "payment / checkout actions always require confirmation".into(),
            },
            ActionCategory::Computer if self.config.ask_every_desktop_action => {
                PolicyVerdict::RequireApproval {
                    reason: "desktop automation requires confirmation".into(),
                }
            }
            ActionCategory::Browser if name.contains("submit") || name.contains("checkout") => {
                PolicyVerdict::RequireApproval {
                    reason: "browser submit / checkout requires confirmation".into(),
                }
            }
            ActionCategory::Git => {
                let args = flatten_args(&request.arguments);
                if args.iter().any(|a| a == "push" || a == "--force" || a == "-f")
                    && self.config.ask_git_push
                {
                    PolicyVerdict::RequireApproval {
                        reason: "git push / force requires confirmation".into(),
                    }
                } else if args.iter().any(|a| a == "commit" || a == "checkout") {
                    PolicyVerdict::RequireApproval {
                        reason: format!("git {} requires confirmation", args.join(" ")),
                    }
                } else {
                    PolicyVerdict::Allow
                }
            }
            ActionCategory::Terminal => {
                if is_destructive_shell(&request.arguments) {
                    PolicyVerdict::RequireApproval {
                        reason: "destructive / package-install shell command".into(),
                    }
                } else {
                    PolicyVerdict::Allow
                }
            }
            ActionCategory::Filesystem if name.contains("delete") => {
                PolicyVerdict::RequireApproval {
                    reason: format!("delete {}", request.target_resource),
                }
            }
            ActionCategory::Network => {
                if let Some(host) = host_of(
                    request
                        .arguments
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&request.target_resource),
                ) {
                    if domain_listed(&host, &self.config.trusted_web_domains) {
                        return PolicyVerdict::Allow;
                    }
                }
                if name.contains("post") || name.contains("put") || name.contains("delete") {
                    PolicyVerdict::RequireApproval {
                        reason: "mutating HTTP egress requires confirmation".into(),
                    }
                } else {
                    PolicyVerdict::Allow
                }
            }
            ActionCategory::ToolRecovery => PolicyVerdict::RequireApproval {
                reason: "ambiguous crash recovery requires operator choice".into(),
            },
            _ => PolicyVerdict::Allow,
        }
    }
}

fn looks_like_path(s: &str) -> bool {
    s.contains('/') || s.contains('\\') || s.starts_with('.')
}

pub fn escapes_workspace(root: &Path, raw: &str) -> bool {
    let path = raw.trim().replace('\\', "/");
    if path.is_empty() {
        return false;
    }
    if is_absolute(&path) {
        let root_text = root
            .display()
            .to_string()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase();
        let lower = path.to_ascii_lowercase();
        return !(lower == root_text || lower.starts_with(&format!("{root_text}/")));
    }
    let mut depth: i64 = 0;
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            _ => depth += 1,
        }
    }
    false
}

fn is_absolute(path: &str) -> bool {
    path.starts_with('/') || path.as_bytes().get(1) == Some(&b':')
}

fn flatten_args(arguments: &Value) -> Vec<String> {
    if let Some(arr) = arguments.get("args").and_then(|v| v.as_array()) {
        return arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
    }
    arguments
        .get("command")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn is_destructive_shell(arguments: &Value) -> bool {
    let cmd = arguments
        .get("command")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    cmd.contains("rm -rf")
        || cmd.contains("del /s")
        || cmd.contains("npm install")
        || cmd.contains("pip install")
        || cmd.contains("cargo install")
}

fn host_of(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host = rest.split('/').next()?.split('@').next_back()?;
    let host = host.split(':').next()?.trim().to_ascii_lowercase();
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

fn domain_listed(host: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|d| {
        let d = d.trim().trim_start_matches('.').to_ascii_lowercase();
        host == d || host.ends_with(&format!(".{d}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn denies_workspace_escape() {
        let engine = PolicyEngine::new(PolicyConfig::default()).with_workspace("/ws");
        let v = engine.evaluate(
            &ActionRequest {
                tool_name: "delete_file".into(),
                category: ActionCategory::Filesystem,
                target_resource: "../etc/passwd".into(),
                arguments: json!({ "path": "../etc/passwd" }),
                task_id: None,
            },
            false,
        );
        assert!(matches!(v, PolicyVerdict::Deny { .. }));
    }

    #[test]
    fn payment_always_asks() {
        let engine = PolicyEngine::default();
        let v = engine.evaluate(
            &ActionRequest {
                tool_name: "browser.submit".into(),
                category: ActionCategory::Payment,
                target_resource: "checkout".into(),
                arguments: json!({}),
                task_id: None,
            },
            false,
        );
        assert!(matches!(v, PolicyVerdict::RequireApproval { .. }));
    }
}
