//! Pricing metadata from official YepAPI docs (llms.txt / billing). Estimates only when volume-priced.

use agent_provider::{ToolExecutionError, ToolExecutionResult};

use crate::catalog::{MCP_SEO_KEYWORDS, TOOL_SEO_KEYWORDS};

/// Flat / documented estimates for known MCP tools. Unknown tools return a conservative floor.
pub fn estimate_tool_cost_usd(tool_id_or_mcp: &str) -> f64 {
    let n = tool_id_or_mcp.to_ascii_lowercase();
    if n.contains(MCP_SEO_KEYWORDS) || n == TOOL_SEO_KEYWORDS || n.ends_with("seo.keywords") {
        return 0.15; // POST /v1/seo/keywords — $0.15/call (docs)
    }
    if n.contains("seo_serp") || n.contains("serp") {
        return 0.01; // per page floor
    }
    if n.contains("domain_overview") || n.contains("domain.overview") {
        return 0.08;
    }
    if n.contains("scrape_stealth") {
        return 0.05;
    }
    if n.contains("scrape") {
        return 0.01;
    }
    0.05
}

/// Map YepAPI `error.code` values to scrubbed internal results (never include secrets).
pub fn map_yepapi_error(provider: &str, tool_id: &str, code: &str, message: &str) -> ToolExecutionResult {
    let mapped = match code {
        "INVALID_API_KEY" | "REVOKED_API_KEY" => "PROVIDER_INVALID_API_KEY",
        "NO_CREDITS" => "PROVIDER_INSUFFICIENT_BALANCE",
        "VALIDATION_ERROR" => "PROVIDER_VALIDATION_ERROR",
        "UPSTREAM_ERROR" => "PROVIDER_UPSTREAM_ERROR",
        "UPSTREAM_TIMEOUT" | "REQUEST_TIMEOUT" => "PROVIDER_TIMEOUT",
        "RATE_LIMITED_UPSTREAM" => "PROVIDER_RATE_LIMITED",
        "NOT_FOUND" | "JOB_NOT_FOUND" | "JOB_EXPIRED" | "MEDIA_MODEL_NOT_FOUND" => "PROVIDER_NOT_FOUND",
        _ => "PROVIDER_ERROR",
    };
    ToolExecutionResult {
        success: false,
        provider: provider.to_owned(),
        tool_id: tool_id.to_owned(),
        data: None,
        error: Some(ToolExecutionError {
            code: mapped.into(),
            message: message.to_owned(),
        }),
        estimated_cost_usd: None,
        actual_cost_usd: None,
    }
}
