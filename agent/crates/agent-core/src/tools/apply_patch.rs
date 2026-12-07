use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;

use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct ApplyPatchArgs {
    pub path: String,
    /// Full new file contents (MVP). Hunk-based patches come in phase 4.
    pub contents: String,
}

pub struct ApplyPatchTool;

#[async_trait]
impl Tool for ApplyPatchTool {
    fn name(&self) -> &str {
        "apply_patch"
    }

    fn description(&self) -> &str {
        "Write or overwrite a file under the workspace with the given contents."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "contents": { "type": "string" }
            },
            "required": ["path", "contents"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ApplyPatchArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let path = cx.resolve(std::path::Path::new(&args.path));
        let root = cx.workspace_root.canonicalize().unwrap_or_else(|_| cx.workspace_root.clone());
        let parent = path.parent().unwrap_or(std::path::Path::new("."));
        fs::create_dir_all(parent).await?;
        // After create_dir_all, ensure the final path stays under the workspace.
        let full = if path.exists() {
            path.canonicalize().unwrap_or(path.clone())
        } else {
            let parent = parent.canonicalize().unwrap_or_else(|_| parent.to_path_buf());
            parent.join(path.file_name().unwrap_or_default())
        };
        if !full.starts_with(&root) {
            return Err(ToolError::Message(format!("path `{}` is outside the workspace", args.path)));
        }
        let relative = full.strip_prefix(&root).unwrap_or(&full);
        let rel_str = relative.display().to_string().replace('\\', "/");
        let warning = match cx.path_policy.check_write(relative) {
            Ok(warning) => warning,
            Err(message) => return Err(ToolError::Message(message)),
        };
        let mut checkpoint_note = String::new();
        if cx.auto_checkpoint {
            let store = crate::checkpoint::CheckpointStore::in_workspace(&cx.workspace_root);
            match store.create(format!("before apply_patch {rel_str}"), &[rel_str.clone()]).await {
                Ok(meta) => checkpoint_note = format!("\ncheckpoint: {}", meta.id),
                Err(error) => checkpoint_note = format!("\ncheckpoint skipped: {error}"),
            }
        }
        fs::write(&full, args.contents.as_bytes()).await?;
        let mut summary = format!("wrote {} bytes to {rel_str}{checkpoint_note}", args.contents.len());
        if let Some(warning) = warning {
            summary.push_str("\nwarning: ");
            summary.push_str(&warning);
        }
        Ok(ToolOutcome::ok(summary))
    }
}
