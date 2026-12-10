//! Universal tool contracts for the managed terminal runtime.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolContract {
    pub tool_id: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Value,
    pub permission: &'static str,
    pub timeout_ms: u64,
    pub max_retries: u32,
    pub max_output_bytes: usize,
}

pub fn terminal_tool_contracts() -> Vec<ToolContract> {
    vec![
        ToolContract {
            tool_id: "terminal.start".into(),
            name: "terminal_start".into(),
            description: "Start a managed shell command (policy-gated; Ask commands need approval)"
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string" },
                    "approved": { "type": "boolean" }
                },
                "required": ["command"]
            }),
            output_schema: serde_json::json!({ "type": "object" }),
            permission: "ask",
            timeout_ms: 0,
            max_retries: 0,
            max_output_bytes: 256_000,
        },
        ToolContract {
            tool_id: "terminal.poll".into(),
            name: "terminal_poll".into(),
            description: "Read stdout/stderr ring buffers and status for a managed session".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "session_id": { "type": "string" } },
                "required": ["session_id"]
            }),
            output_schema: serde_json::json!({ "type": "object" }),
            permission: "trusted",
            timeout_ms: 5_000,
            max_retries: 0,
            max_output_bytes: 256_000,
        },
        ToolContract {
            tool_id: "terminal.kill".into(),
            name: "terminal_kill".into(),
            description: "Kill a managed session and its process tree".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "session_id": { "type": "string" } },
                "required": ["session_id"]
            }),
            output_schema: serde_json::json!({ "type": "object" }),
            permission: "ask",
            timeout_ms: 15_000,
            max_retries: 0,
            max_output_bytes: 4_096,
        },
    ]
}
