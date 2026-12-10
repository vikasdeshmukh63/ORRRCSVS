use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::fs_util::{commit, is_uniform_crlf, read_text, resolve_write_target, stats_text, with_warning};
use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct ApplyPatchArgs {
    #[serde(alias = "target_file", alias = "file_path", alias = "file")]
    pub path: String,
    /// Full new file contents.
    #[serde(alias = "content", alias = "code", alias = "code_edit")]
    pub contents: String,
}

async fn write_contents(args: ApplyPatchArgs, cx: &ToolContext, label: &str) -> Result<ToolOutcome, ToolError> {
    let target = resolve_write_target(cx, &args.path)?;
    let before = read_text(&target.full, &target.rel).await?;
    // Keep a CRLF file CRLF: models write LF, and mixed endings would turn the whole file into a diff.
    let contents = match &before {
        Some(text) if is_uniform_crlf(text) && !args.contents.contains("\r\n") => args.contents.replace('\n', "\r\n"),
        _ => args.contents,
    };
    let created = before.is_none();
    let summary = commit(cx, &target, before, Some(contents.clone()), label).await?;
    let verb = if created { "created" } else { "wrote" };
    Ok(ToolOutcome::ok(with_warning(format!("{verb} {} ({}, {} bytes)", target.rel, stats_text(&summary), contents.len()), &target)))
}

/// Create a file or replace it whole.
pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        "Create a file, or replace an existing file completely, with the given contents. Parent folders are created. \
         To change part of an existing file use edit_file instead."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path relative to the workspace" },
                "contents": { "type": "string", "description": "The complete new file contents" }
            },
            "required": ["path", "contents"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ApplyPatchArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        write_contents(args, cx, "write_file").await
    }

    /// Cursor's agent creates files with edit_file; this stays callable by name for the text protocol and old scripts.
    fn hidden(&self) -> bool {
        true
    }
}

/// The original whole-file writer, kept under its first name for existing scripts and the mock provider.
pub struct ApplyPatchTool;

#[async_trait]
impl Tool for ApplyPatchTool {
    fn name(&self) -> &str {
        "apply_patch"
    }

    fn description(&self) -> &str {
        "Write or overwrite a file under the workspace with the given contents (same as write_file)."
    }

    fn parameters_schema(&self) -> Value {
        WriteFileTool.parameters_schema()
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ApplyPatchArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        write_contents(args, cx, "apply_patch").await
    }

    fn hidden(&self) -> bool {
        true
    }
}
