use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct WebFetchArgs {
    pub url: String,
    #[serde(default)]
    pub max_chars: Option<usize>,
}

const DEFAULT_CHARS: usize = 20_000;
const MAX_CHARS: usize = 60_000;
/// Bytes read from the network before the text is cut down.
const MAX_BODY_BYTES: usize = 2_000_000;

pub struct WebFetchTool;

/// Page text without markup: scripts, styles and tags dropped, the common entities decoded, blank runs collapsed.
pub(super) fn html_to_text(html: &str) -> String {
    let drop_blocks = Regex::new(r"(?is)<(script|style|noscript|svg|head)\b.*?</(script|style|noscript|svg|head)>").expect("static regex");
    let breaks = Regex::new(r"(?i)</?(p|div|br|li|tr|h[1-6]|section|article|header|footer|ul|ol|table|pre)\b[^>]*>").expect("static regex");
    let tags = Regex::new(r"(?s)<[^>]*>").expect("static regex");
    let text = drop_blocks.replace_all(html, " ");
    let text = breaks.replace_all(&text, "\n");
    let text = tags.replace_all(&text, "");
    let text = text.replace("&nbsp;", " ").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'");
    let lines: Vec<String> = text.lines().map(|line| line.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|line| !line.is_empty()).collect();
    lines.join("\n")
}

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }

    fn description(&self) -> &str {
        "Download one web page or text file (http or https GET) and return its text. Asks the user first."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "http:// or https:// address" },
                "max_chars": { "type": "integer", "minimum": 1000 }
            },
            "required": ["url"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if !cx.terminal_approved {
            return Err(ToolError::Message("fetching a page needs the user's approval, and none was given".into()));
        }
        let args: WebFetchArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let url = args.url.trim().to_owned();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(ToolError::Message("only http:// and https:// addresses can be fetched".into()));
        }
        let limit = args.max_chars.unwrap_or(DEFAULT_CHARS).clamp(1000, MAX_CHARS);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("orca-agent")
            .build()
            .map_err(|error| ToolError::Message(error.to_string()))?;
        let mut response = client.get(&url).send().await.map_err(|error| ToolError::Message(format!("request failed: {error}")))?;
        let status = response.status();
        let content_type = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|value| value.to_str().ok()).unwrap_or("").to_owned();
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| ToolError::Message(format!("download failed: {error}")))? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() >= MAX_BODY_BYTES {
                break;
            }
        }
        let body = String::from_utf8_lossy(&bytes).into_owned();
        let text = if content_type.contains("html") || body.trim_start().starts_with("<!") || body.trim_start().starts_with("<html") { html_to_text(&body) } else { body };
        let mut shown: String = text.chars().take(limit).collect();
        if text.chars().count() > limit {
            shown.push_str(&format!("\n… cut at {limit} characters"));
        }
        let header = format!("GET {url} -> {} ({})\n\n", status.as_u16(), if content_type.is_empty() { "unknown type" } else { &content_type });
        if status.is_success() { Ok(ToolOutcome::ok(format!("{header}{shown}"))) } else { Ok(ToolOutcome::err(format!("{header}{shown}"))) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_becomes_readable_text() {
        let html = "<html><head><title>T</title><style>p{}</style></head><body><h1>Hello &amp; welcome</h1><p>One   two</p><script>x()</script><ul><li>a</li><li>b</li></ul></body></html>";
        assert_eq!(html_to_text(html), "Hello & welcome\nOne two\na\nb");
    }

    #[test]
    fn a_non_http_address_is_refused() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut cx = ToolContext::new(std::env::temp_dir(), crate::mode::AgentMode::Agent);
        cx.terminal_approved = true;
        let error = runtime.block_on(WebFetchTool.call(json!({ "url": "file:///etc/passwd" }), &cx)).unwrap_err();
        assert!(error.to_string().contains("http"));
        cx.terminal_approved = false;
        let error = runtime.block_on(WebFetchTool.call(json!({ "url": "https://example.com" }), &cx)).unwrap_err();
        assert!(error.to_string().contains("approval"));
    }
}
