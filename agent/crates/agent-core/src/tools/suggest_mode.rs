use async_trait::async_trait;
use serde_json::{json, Value};

use super::{Tool, ToolContext, ToolError, ToolOutcome};

/// Offered to the model; the agent loop handles the call (HITL confirm + live mode update).
pub struct SuggestModeTool;

#[async_trait]
impl Tool for SuggestModeTool {
    fn name(&self) -> &str {
        "suggest_mode"
    }

    fn description(&self) -> &str {
        "Propose switching the session mode (ask, plan, debug, or agent) when the current mode cannot finish the task. The user must confirm before the switch. Prefer this over attempting blocked write tools in Ask/Plan."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["ask", "plan", "debug", "agent"],
                    "description": "Mode to switch to"
                },
                "reason": {
                    "type": "string",
                    "description": "Short reason shown to the user"
                }
            },
            "required": ["mode", "reason"]
        })
    }

    async fn call(&self, _arguments: Value, _cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        Ok(ToolOutcome::ok(
            "suggest_mode is handled by the agent loop; if you see this, the call was not intercepted.",
        ))
    }
}
