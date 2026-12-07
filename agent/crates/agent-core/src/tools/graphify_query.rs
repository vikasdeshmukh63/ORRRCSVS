use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::time::{Duration, timeout};

use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct GraphifyQueryArgs {
    pub question: String,
    #[serde(default = "default_budget")]
    pub budget: u32,
}

fn default_budget() -> u32 {
    1500
}

pub struct GraphifyQueryTool;

#[async_trait]
impl Tool for GraphifyQueryTool {
    fn name(&self) -> &str {
        "graphify_query"
    }

    fn description(&self) -> &str {
        "Query the workspace knowledge graph via `graphify query` (uses graphify-out/ when present)."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": { "type": "string" },
                "budget": { "type": "integer", "minimum": 100 }
            },
            "required": ["question"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: GraphifyQueryArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let graph = cx.workspace_root.join("graphify-out").join("graph.json");
        if !graph.is_file() {
            return Ok(ToolOutcome::err(
                "graphify-out/graph.json not found; run graphify update (Explorer: Build Codebase Graph) first",
            ));
        }

        let mut command = Command::new("graphify");
        command
            .arg("query")
            .arg(&args.question)
            .arg("--budget")
            .arg(args.budget.to_string())
            .current_dir(&cx.workspace_root);

        let output = timeout(Duration::from_secs(60), command.output())
            .await
            .map_err(|_| ToolError::Message("graphify query timed out".into()))?
            .map_err(|error| ToolError::Message(format!("failed to spawn graphify: {error}")))?;

        let mut body = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.stderr.is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&String::from_utf8_lossy(&output.stderr));
        }
        if output.status.success() {
            Ok(ToolOutcome::ok(body))
        } else {
            Ok(ToolOutcome::err(format!(
                "graphify exited {}: {body}",
                output.status.code().unwrap_or(-1)
            )))
        }
    }
}
