//! `web_search`: search the web for up-to-date information, as Cursor's agent can. Uses DuckDuckGo's HTML endpoint,
//! which needs no key; asks the user first, like every tool that goes to the network.

use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

use super::web_fetch::html_to_text;
use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct WebSearchArgs {
    #[serde(alias = "query", alias = "q")]
    pub search_term: String,
}

const RESULTS: usize = 8;

pub struct WebSearchTool;

/// `%xx` escapes and `+` decoded.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|byte| (*byte as char).to_digit(16));
        match bytes[index] {
            b'%' => match (hex(index + 1), hex(index + 2)) {
                (Some(high), Some(low)) => {
                    out.push((high * 16 + low) as u8);
                    index += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            other => out.push(other),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The target of a DuckDuckGo result link (`//duckduckgo.com/l/?uddg=<address>&…`).
fn result_address(href: &str) -> String {
    let href = href.replace("&amp;", "&");
    if let Some(at) = href.find("uddg=") {
        let encoded = href[at + 5..].split('&').next().unwrap_or("");
        return percent_decode(encoded);
    }
    if href.starts_with("//") { format!("https:{href}") } else { href }
}

/// Title, address and snippet of each result on a DuckDuckGo HTML page.
pub(super) fn parse_results(html: &str) -> Vec<(String, String, String)> {
    let link = Regex::new(r#"(?s)<a[^>]*class="result__a"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).expect("static regex");
    let snippet = Regex::new(r#"(?s)class="result__snippet"[^>]*>(.*?)</(?:a|div|td)>"#).expect("static regex");
    let snippets: Vec<String> = snippet.captures_iter(html).map(|capture| html_to_text(&capture[1])).collect();
    link.captures_iter(html)
        .enumerate()
        .map(|(index, capture)| (html_to_text(&capture[2]), result_address(&capture[1]), snippets.get(index).cloned().unwrap_or_default()))
        .filter(|(title, address, _)| !title.is_empty() && address.starts_with("http"))
        .take(RESULTS)
        .collect()
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }

    fn description(&self) -> &str {
        "Search the web for current information that is not in the workspace or that may have changed: library versions, documentation, \
         error messages. Returns titles, addresses and snippets; read a page with web_fetch. Asks the user first."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "search_term": { "type": "string", "description": "What to search for; be specific and include versions or dates when they matter" },
                "explanation": { "type": "string", "description": "One sentence on why this tool is used" }
            },
            "required": ["search_term"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if !cx.terminal_approved {
            return Err(ToolError::Message("searching the web needs the user's approval, and none was given".into()));
        }
        let args: WebSearchArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let term = args.search_term.trim();
        if term.is_empty() {
            return Err(ToolError::Message("search_term is empty".into()));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("Mozilla/5.0 (compatible; orca-agent)")
            .build()
            .map_err(|error| ToolError::Message(error.to_string()))?;
        let response = client
            .get("https://html.duckduckgo.com/html/")
            .query(&[("q", term)])
            .send()
            .await
            .map_err(|error| ToolError::Message(format!("search failed: {error}")))?;
        if !response.status().is_success() {
            return Err(ToolError::Message(format!("search failed: HTTP {}", response.status())));
        }
        let html = response.text().await.map_err(|error| ToolError::Message(format!("search failed: {error}")))?;
        let results = parse_results(&html);
        if results.is_empty() {
            return Ok(ToolOutcome::ok(format!("no results for `{term}`")));
        }
        let lines: Vec<String> =
            results.iter().enumerate().map(|(index, (title, address, snippet))| format!("{}. {title}\n   {address}\n   {snippet}", index + 1)).collect();
        Ok(ToolOutcome::ok(lines.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_are_read_from_the_page() {
        let html = r#"<div class="result"><h2><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Fserde&amp;rut=x">Serde &amp; docs</a></h2>
            <a class="result__snippet" href="x">Serde is a <b>framework</b></a></div>"#;
        assert_eq!(parse_results(html), vec![("Serde & docs".to_owned(), "https://docs.rs/serde".to_owned(), "Serde is a framework".to_owned())]);
    }

    #[test]
    fn needs_approval() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let cx = ToolContext::new(std::env::temp_dir(), crate::mode::AgentMode::Agent);
        let error = runtime.block_on(WebSearchTool.call(json!({ "search_term": "rust" }), &cx)).unwrap_err();
        assert!(error.to_string().contains("approval"));
    }
}
