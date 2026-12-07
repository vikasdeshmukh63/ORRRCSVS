use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct EchoArgs {
    pub input: String,
}

pub struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Return the input string unchanged (harness smoke tool)."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "input": { "type": "string" } },
            "required": ["input"],
        })
    }

    async fn call(&self, arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: EchoArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        Ok(ToolOutcome::ok(args.input))
    }
}
