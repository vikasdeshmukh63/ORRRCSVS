use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;

use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct ReadFileArgs {
    pub path: String,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Read a UTF-8 text file under the workspace root."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path relative to the workspace" },
                "max_bytes": { "type": "integer", "minimum": 1 }
            },
            "required": ["path"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ReadFileArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let path = cx.ensure_inside_workspace(std::path::Path::new(&args.path))?;
        let mut bytes = fs::read(&path).await?;
        if let Some(max) = args.max_bytes {
            if bytes.len() > max {
                bytes.truncate(max);
            }
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Ok(ToolOutcome::ok(text))
    }
}
