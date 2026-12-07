use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::fs_util::{commit, read_text, resolve_write_target, with_warning};
use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct DeleteFileArgs {
    #[serde(alias = "target_file", alias = "file_path", alias = "file")]
    pub path: String,
}

pub struct DeleteFileTool;

#[async_trait]
impl Tool for DeleteFileTool {
    fn name(&self) -> &str {
        "delete_file"
    }

    fn description(&self) -> &str {
        "Delete a file. Fails gracefully when the file does not exist or can not be deleted. The user can undo it from the change list."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target_file": { "type": "string", "description": "The file to delete, relative to the workspace" },
                "explanation": { "type": "string", "description": "One sentence on why this tool is used" }
            },
            "required": ["target_file"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: DeleteFileArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let target = resolve_write_target(cx, &args.path)?;
        if target.full.is_dir() {
            return Err(ToolError::Message(format!("`{}` is a folder; delete_file removes single files", target.rel)));
        }
        let before = read_text(&target.full, &target.rel).await?.ok_or_else(|| ToolError::Message(format!("`{}` does not exist", target.rel)))?;
        commit(cx, &target, Some(before), None, "delete_file").await?;
        Ok(ToolOutcome::ok(with_warning(format!("deleted {}", target.rel), &target)))
    }
}
