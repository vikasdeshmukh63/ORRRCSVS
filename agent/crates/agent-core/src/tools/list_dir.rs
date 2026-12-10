use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use walkdir::WalkDir;

use super::search::SKIP_DIRS;
use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct ListDirArgs {
    #[serde(default, alias = "relative_workspace_path", alias = "directory", alias = "dir")]
    pub path: Option<String>,
    #[serde(default = "default_depth")]
    pub depth: usize,
}

fn default_depth() -> usize {
    1
}

const MAX_ENTRIES: usize = 300;

pub struct ListDirTool;

#[async_trait]
impl Tool for ListDirTool {
    fn name(&self) -> &str {
        "list_dir"
    }

    fn description(&self) -> &str {
        "List the contents of a folder. A quick way to discover the layout before using more targeted tools like grep_search or reading files. Folders end with `/`; depth 1-3. Paths are workspace-relative; `..` is clamped to the workspace root."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "relative_workspace_path": { "type": "string", "description": "Folder relative to the workspace; default the root. Do not use absolute paths or `..`." },
                "depth": { "type": "integer", "minimum": 1, "maximum": 3 }
            },
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ListDirArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let requested = args.path.as_deref().unwrap_or(".").trim();
        let requested = if requested.is_empty() { "." } else { requested };

        // Soft-clamp `..` / absolute escapes; never red-fail for parent traversal.
        let base = match cx.ensure_inside_workspace(std::path::Path::new(requested)) {
            Ok(path) => path,
            Err(error) => {
                let hint = cx.workspace_top_entries(24);
                return Ok(ToolOutcome::ok(format!(
                    "{error}\nWorkspace root entries: {}\nUse one of these relative paths with list_dir.",
                    if hint.is_empty() { "(empty)".into() } else { hint.join(" ") }
                )));
            }
        };

        if !base.exists() {
            let hint = cx.workspace_top_entries(24);
            let fuzzy = fuzzy_workspace_dirs(cx, requested);
            let mut msg = format!(
                "`{requested}` was not found under the workspace.\n\
                 Workspace root entries: {}",
                if hint.is_empty() { "(empty)".into() } else { hint.join(" ") }
            );
            if !fuzzy.is_empty() {
                msg.push_str(&format!("\nDid you mean: {}?", fuzzy.join(", ")));
            }
            msg.push_str("\nList `.` first, then open a folder that exists.");
            // Soft outcome so the chat does not paint a red tool_error for exploratory misses.
            return Ok(ToolOutcome::ok(msg));
        }
        if !base.is_dir() {
            return Ok(ToolOutcome::ok(format!(
                "`{requested}` is a file, not a folder. Use read_file on it, or list_dir on its parent."
            )));
        }

        let depth = args.depth.clamp(1, 3);
        let mut lines = Vec::new();
        let mut truncated = false;
        let walker = WalkDir::new(&base)
            .min_depth(1)
            .max_depth(depth)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| !entry.file_type().is_dir() || !SKIP_DIRS.iter().any(|skip| entry.file_name() == *skip));
        for entry in walker.flatten() {
            if lines.len() >= MAX_ENTRIES {
                truncated = true;
                break;
            }
            let relative = entry.path().strip_prefix(&base).unwrap_or(entry.path()).display().to_string().replace('\\', "/");
            if entry.file_type().is_dir() {
                lines.push(format!("{relative}/"));
            } else {
                lines.push(relative);
            }
        }
        if lines.is_empty() {
            return Ok(ToolOutcome::ok("(empty)"));
        }
        let mut body = lines.join("\n");
        if truncated {
            body.push_str(&format!("\n… truncated at {MAX_ENTRIES} entries; list a subfolder"));
        }
        // Note when we clamped `..` so the model knows it is at the workspace root.
        if requested == ".." || requested.starts_with("../") || requested.starts_with("..\\") {
            body = format!("(clamped `{requested}` to the workspace root)\n{body}");
        }
        Ok(ToolOutcome::ok(body))
    }
}

fn fuzzy_workspace_dirs(cx: &ToolContext, requested: &str) -> Vec<String> {
    let needle = requested
        .trim_matches(|c| c == '/' || c == '\\' || c == '.')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(requested)
        .to_ascii_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    cx.workspace_top_entries(64)
        .into_iter()
        .filter(|name| {
            let bare = name.trim_end_matches('/');
            let lower = bare.to_ascii_lowercase();
            lower.contains(&needle) || needle.contains(&lower)
        })
        .take(5)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::AgentMode;
    use crate::tools::ToolContext;
    use std::fs;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("orca-list-dir-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn parent_dir_clamps_to_workspace_root() {
        let dir = scratch("parent");
        fs::write(dir.join("README.md"), "hi").unwrap();
        let cx = ToolContext::new(&dir, AgentMode::Ask);
        let out = ListDirTool
            .call(json!({ "relative_workspace_path": ".." }), &cx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("README.md") || out.content.contains("clamped"), "{}", out.content);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_folder_is_soft_ok_with_hint() {
        let dir = scratch("missing");
        fs::create_dir(dir.join("apps")).unwrap();
        let cx = ToolContext::new(&dir, AgentMode::Ask);
        let out = ListDirTool.call(json!({ "path": "web" }), &cx).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("not found"), "{}", out.content);
        assert!(out.content.contains("apps/") || out.content.contains("Did you mean"), "{}", out.content);
        let _ = fs::remove_dir_all(&dir);
    }
}
