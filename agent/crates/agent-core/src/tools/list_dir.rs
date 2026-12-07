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
        "List the contents of a folder. A quick way to discover the layout before using more targeted tools like grep_search or reading files. Folders end with `/`; depth 1-3."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "relative_workspace_path": { "type": "string", "description": "Folder relative to the workspace; default the root" },
                "depth": { "type": "integer", "minimum": 1, "maximum": 3 }
            },
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ListDirArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let base = cx.ensure_inside_workspace(std::path::Path::new(args.path.as_deref().unwrap_or(".")))?;
        if !base.is_dir() {
            return Err(ToolError::Message(format!("`{}` is not a folder", args.path.as_deref().unwrap_or("."))));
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
        Ok(ToolOutcome::ok(body))
    }
}
