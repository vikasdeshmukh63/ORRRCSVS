use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::fs_util::{commit, read_text, resolve_write_target, with_warning};
use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct MoveFileArgs {
    pub from: String,
    pub to: String,
}

pub struct MoveFileTool;

#[async_trait]
impl Tool for MoveFileTool {
    fn name(&self) -> &str {
        "move_file"
    }

    fn description(&self) -> &str {
        "Move or rename one text file inside the workspace (creates the target folder). Fails if the target exists. The user can undo it from the change list."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "from": { "type": "string", "description": "Existing path relative to the workspace" },
                "to": { "type": "string", "description": "New path relative to the workspace" }
            },
            "required": ["from", "to"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: MoveFileArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let source = resolve_write_target(cx, &args.from)?;
        let target = resolve_write_target(cx, &args.to)?;
        if source.full == target.full {
            return Err(ToolError::Message("from and to are the same path".into()));
        }
        if source.full.is_dir() {
            return Err(ToolError::Message(format!("`{}` is a folder; move_file moves single files", source.rel)));
        }
        if target.full.exists() {
            return Err(ToolError::Message(format!("`{}` already exists", target.rel)));
        }
        let text = read_text(&source.full, &source.rel).await?.ok_or_else(|| ToolError::Message(format!("`{}` does not exist", source.rel)))?;
        // Recorded as a create and a delete, so each half is shown and can be undone.
        commit(cx, &target, None, Some(text.clone()), "move_file").await?;
        commit(cx, &source, Some(text), None, "move_file").await?;
        Ok(ToolOutcome::ok(with_warning(with_warning(format!("moved {} to {}", source.rel, target.rel), &source), &target)))
    }
}
