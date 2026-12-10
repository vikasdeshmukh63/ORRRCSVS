//! Category tags for UI grouping. Tool *definitions* come from MCP discovery / OpenAPI — not invented here.

/// Stable UI/catalog id for the first E2E tool (maps to MCP `seo_keywords`).
pub const TOOL_SEO_KEYWORDS: &str = "yepapi.seo.keywords";
pub const MCP_SEO_KEYWORDS: &str = "seo_keywords";

pub fn category_for(mcp_or_stable_name: &str) -> &'static str {
    let n = mcp_or_stable_name.to_ascii_lowercase();
    if n.contains("seo") || n.contains("keyword") || n.contains("backlink") || n.contains("domain") {
        "seo"
    } else if n.contains("serp") || n.contains("search") {
        "search"
    } else if n.contains("scrape") {
        "scraping"
    } else if n.contains("youtube") || n.contains("tiktok") || n.contains("instagram") || n.contains("reddit") || n.contains("twitter") {
        "social"
    } else if n.contains("amazon") || n.contains("walmart") {
        "commerce"
    } else if n.contains("maps") || n.contains("place") {
        "maps"
    } else if n.contains("email") {
        "email"
    } else if n.contains("ai") || n.contains("media") || n.contains("chat") || n.contains("image") || n.contains("video") {
        "ai"
    } else if n.contains("qr") || n.contains("pdf") || n.contains("whois") {
        "tools"
    } else {
        "other"
    }
}

pub fn stable_id_for_mcp(mcp_name: &str) -> String {
    if mcp_name == MCP_SEO_KEYWORDS {
        return TOOL_SEO_KEYWORDS.to_owned();
    }
    format!("yepapi.{}", mcp_name.replace('-', "_"))
}

pub fn mcp_name_for_stable(stable: &str) -> String {
    if stable == TOOL_SEO_KEYWORDS {
        return MCP_SEO_KEYWORDS.to_owned();
    }
    stable.strip_prefix("yepapi.").unwrap_or(stable).to_owned()
}
