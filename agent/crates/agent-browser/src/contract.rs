//! Universal tool execution contracts for browser (and sibling) runtimes (Section 11).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Shared metadata every Agent OS tool should expose to the registry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolContract {
    pub tool_id: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Value,
    pub permission: ToolPermission,
    pub timeout_ms: u64,
    pub retry: RetryPolicy,
    pub resource_limits: ResourceLimits,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPermission {
    Trusted,
    Ask,
    DenyOutsideWorkspace,
    SensitiveExternal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub backoff_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 1,
            backoff_ms: 250,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResourceLimits {
    pub max_output_bytes: usize,
    pub max_concurrent: u32,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_output_bytes: 256_000,
            max_concurrent: 2,
        }
    }
}

pub fn browser_tool_contracts() -> Vec<ToolContract> {
    vec![
        ToolContract {
            tool_id: "browser.navigate".into(),
            name: "browser_navigate".into(),
            description: "Open or navigate a browser tab to a URL".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string" },
                    "url": { "type": "string" }
                },
                "required": ["session_id", "url"]
            }),
            output_schema: serde_json::json!({ "type": "object" }),
            permission: ToolPermission::Ask,
            timeout_ms: 60_000,
            retry: RetryPolicy::default(),
            resource_limits: ResourceLimits::default(),
        },
        ToolContract {
            tool_id: "browser.snapshot".into(),
            name: "browser_snapshot".into(),
            description: "Capture an accessibility/DOM snapshot with stable element refs".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "session_id": { "type": "string" } },
                "required": ["session_id"]
            }),
            output_schema: serde_json::json!({ "type": "object" }),
            permission: ToolPermission::Trusted,
            timeout_ms: 30_000,
            retry: RetryPolicy::default(),
            resource_limits: ResourceLimits::default(),
        },
        ToolContract {
            tool_id: "browser.click".into(),
            name: "browser_click".into(),
            description: "Click a DOM element by snapshot ref".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string" },
                    "ref_id": { "type": "string" },
                    "confirm_sensitive": { "type": "boolean" }
                },
                "required": ["session_id", "ref_id"]
            }),
            output_schema: serde_json::json!({ "type": "object" }),
            permission: ToolPermission::SensitiveExternal,
            timeout_ms: 30_000,
            retry: RetryPolicy {
                max_retries: 0,
                backoff_ms: 0,
            },
            resource_limits: ResourceLimits::default(),
        },
    ]
}
