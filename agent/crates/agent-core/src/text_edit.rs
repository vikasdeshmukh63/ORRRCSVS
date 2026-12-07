//! Text protocol for models without tool calling (e.g. Ollama `llama3`).
//!
//! The model writes its actions in the reply and the loop runs them through the normal tools, so permissions,
//! approvals and change tracking apply unchanged. Two kinds of action:
//!
//! - **Edits**, Aider's SEARCH/REPLACE blocks, which become `edit_file` or `write_file` calls:
//!
//!   ````text
//!   src/main.rs
//!   ```
//!   <<<<<<< SEARCH
//!   old text
//!   =======
//!   new text
//!   >>>>>>> REPLACE
//!   ```
//!   ````
//!
//!   An empty SEARCH section creates the file (or replaces it) with the REPLACE text.
//!
//! - **Tool calls**, a fenced `tool` block holding one JSON object (or a list of them), which run any other tool:
//!
//!   ````text
//!   ```tool
//!   {"name": "read_file", "arguments": {"path": "src/main.rs"}}
//!   ```
//!   ````
//!
//! The parser is forgiving, since the models that need it are the small ones: marker lines of 6 to 9 characters,
//! a path above a fence of its own, `@file` and `**file**` spellings, `parameters` for `arguments`.

use serde_json::{Value, json};

use crate::mode::AgentMode;
use crate::types::ToolCall;

/// Tools the text protocol does not list: edits have their own blocks, `echo` is a test tool.
const NOT_LISTED: &[&str] = &["edit_file", "write_file", "apply_patch", "echo"];

/// The instruction appended to the system prompt when the model can not call tools. `tools` are the
/// definitions offered in `mode` (`ToolRegistry::definitions_for`).
pub fn protocol_prompt(mode: AgentMode, tools: &[Value]) -> String {
    let mut text = String::from("## How to act\nThis model can not call tools, so Orca runs the actions you write in your reply as fenced blocks. Answer in plain text when no action is needed.\n\n");

    let mut listed = String::new();
    for tool in tools {
        let function = &tool["function"];
        let name = function["name"].as_str().unwrap_or_default();
        if name.is_empty() || NOT_LISTED.contains(&name) {
            continue;
        }
        let required: Vec<&str> = function["parameters"]["required"].as_array().map(|list| list.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let mut arguments = Vec::new();
        if let Some(properties) = function["parameters"]["properties"].as_object() {
            for key in properties.keys() {
                arguments.push(if required.contains(&key.as_str()) { key.clone() } else { format!("{key}?") });
            }
        }
        listed.push_str(&format!("- {name}({}): {}\n", arguments.join(", "), function["description"].as_str().unwrap_or_default()));
    }
    if !listed.is_empty() {
        text.push_str("### Tools\nTo use a tool, write a block like this (one JSON object, or a list of them). Orca runs it and sends you the result in the next message; then continue.\n\n");
        text.push_str("```tool\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"src/app.js\"}}\n```\n\n");
        text.push_str("Arguments marked `?` are optional. Available tools:\n");
        text.push_str(&listed);
        text.push('\n');
    }

    if mode == AgentMode::Agent {
        text.push_str(
            "### Editing files\n\
Edit a file with a SEARCH/REPLACE block. Write the real path of the file on its own line as plain text, directly above the opening fence (not inside a code block, no @), then the fenced block:\n\n\
src/app.js\n\
```\n\
<<<<<<< SEARCH\n\
const title = \"Old\";\n\
=======\n\
const title = \"New\";\n\
>>>>>>> REPLACE\n\
```\n\n\
Rules: SEARCH must match the file exactly (copy it character for character, with its indentation) and appear once, so include enough neighbouring text to be unique. Keep blocks small; use several blocks for several changes. To create a file or replace one completely, leave SEARCH empty and put the whole file in REPLACE. \
The path is relative to the workspace root; when the user names a file with @, use that file's path. If you have not seen the file's text, read it with the read_file tool first. \
Do not paste code into the chat instead of editing, and never use the example path above. \
Keep changes focused, and after the edits say in a sentence or two what you changed.\n\n",
        );
    } else {
        text.push_str("This mode can not change files: explain or plan instead.\n\n");
    }
    text
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub path: String,
    pub search: String,
    pub replace: String,
}

/// A tool call written as a fenced `tool` block.
#[derive(Clone, Debug, PartialEq)]
pub struct TextToolCall {
    pub name: String,
    pub arguments: Value,
}

/// One action found in a reply, in the order the model wrote them.
#[derive(Clone, Debug, PartialEq)]
pub enum TextAction {
    Edit(TextEdit),
    Tool(TextToolCall),
}

fn is_search_marker(line: &str) -> bool {
    let line = line.trim();
    let marks = line.chars().take_while(|&c| c == '<').count();
    (6..=9).contains(&marks) && line[marks..].trim().eq_ignore_ascii_case("search")
}

fn is_divider(line: &str) -> bool {
    let line = line.trim();
    (6..=9).contains(&line.len()) && line.chars().all(|c| c == '=')
}

fn is_replace_marker(line: &str) -> bool {
    let line = line.trim();
    let marks = line.chars().take_while(|&c| c == '>').count();
    if !(6..=9).contains(&marks) {
        return false;
    }
    let rest = line[marks..].trim();
    rest.is_empty() || rest.eq_ignore_ascii_case("replace")
}

fn is_fence(line: &str) -> bool {
    line.trim_start().starts_with("```")
}

/// Every complete SEARCH/REPLACE block of `text`, in order. A block without a resolvable path has an empty `path`.
pub fn parse_text_edits(text: &str) -> Vec<TextEdit> {
    parse_text_actions(text, |_| false)
        .into_iter()
        .filter_map(|action| match action {
            TextAction::Edit(edit) => Some(edit),
            TextAction::Tool(_) => None,
        })
        .collect()
}

/// The edits and tool calls of a reply. A `tool` block is a call when it holds JSON with a `name`; a `json` or
/// unlabelled block only when that name is one `is_tool` knows (other JSON is just an example the model showed).
pub fn parse_text_actions(text: &str, is_tool: impl Fn(&str) -> bool) -> Vec<TextAction> {
    let lines: Vec<&str> = text.lines().collect();
    let mut actions = Vec::new();
    let mut last_path = String::new();
    // Set while inside a fence that holds SEARCH/REPLACE blocks: its closing line is not a new fence.
    let mut inside_edit_fence = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if is_search_marker(line) {
            let Some(divider) = (index + 1..lines.len()).find(|&at| is_divider(lines[at])) else { break };
            let Some(end) = (divider + 1..lines.len()).find(|&at| is_replace_marker(lines[at])) else { break };
            if let Some(path) = path_above(&lines, index) {
                last_path = path;
            }
            actions.push(TextAction::Edit(TextEdit { path: last_path.clone(), search: join_lines(&lines[index + 1..divider]), replace: join_lines(&lines[divider + 1..end]) }));
            index = end + 1;
            continue;
        }
        if inside_edit_fence && line.trim() == "```" {
            inside_edit_fence = false;
            index += 1;
            continue;
        }
        if is_fence(line) {
            let close = (index + 1..lines.len()).find(|&at| lines[at].trim() == "```");
            let body_end = close.unwrap_or(lines.len());
            let body = &lines[index + 1..body_end];
            // A fence around SEARCH/REPLACE blocks is walked into, not skipped.
            if body.iter().any(|inner| is_search_marker(inner)) {
                inside_edit_fence = true;
                index += 1;
                continue;
            }
            let info = line.trim_start().trim_start_matches('`').trim().to_ascii_lowercase();
            let labelled = matches!(info.as_str(), "tool" | "tool_call" | "tool_use" | "tools");
            let candidate = labelled || matches!(info.as_str(), "" | "json" | "jsonc");
            if candidate && close.is_some() {
                for call in parse_tool_json(&body.join("\n")) {
                    if labelled || is_tool(&call.name) {
                        actions.push(TextAction::Tool(call));
                    }
                }
            }
            index = body_end + 1;
            continue;
        }
        index += 1;
    }
    actions
}

/// `text` without the blocks that are actions (SEARCH/REPLACE edits with their path line and fence, `tool` blocks), for
/// showing a reply whose actions appear as cards of their own. A block still being written is hidden too.
pub fn strip_actions(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut keep = vec![true; lines.len()];
    let fence_info = |line: &str| line.trim_start().trim_start_matches('`').trim().to_ascii_lowercase();
    let is_tool_label = |info: &str| matches!(info, "tool" | "tool_call" | "tool_use" | "tools");
    let drop_path_line_above = |keep: &mut Vec<bool>, from: usize| {
        let mut at = from;
        while at > 0 {
            at -= 1;
            let candidate = lines[at].trim();
            if candidate.is_empty() {
                continue;
            }
            if keep[at] && clean_path(candidate).is_some() {
                keep[at] = false;
            }
            break;
        }
    };
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if is_fence(line) {
            let close = (index + 1..lines.len()).find(|&at| lines[at].trim() == "```");
            let body_end = close.unwrap_or(lines.len());
            let body = &lines[index + 1..body_end];
            let info = fence_info(line);
            let holds_edit = body.iter().any(|inner| is_search_marker(inner));
            // A fence that only names the file, right before the fence with the block (a habit of small models).
            let names_file = body.iter().filter(|inner| !inner.trim().is_empty()).count() == 1 && body.iter().any(|inner| clean_path(inner.trim()).is_some()) && {
                let next = (body_end + 1..lines.len()).find(|&at| !lines[at].trim().is_empty());
                next.is_some_and(|at| is_fence(lines[at]) && (at + 1..lines.len()).take_while(|&k| lines[k].trim() != "```").any(|k| is_search_marker(lines[k])))
            };
            if holds_edit || is_tool_label(&info) || names_file {
                for flag in keep.iter_mut().take(body_end.saturating_add(1)).skip(index) {
                    *flag = false;
                }
                drop_path_line_above(&mut keep, index);
            }
            index = body_end.saturating_add(1);
            continue;
        }
        if is_search_marker(line) {
            let divider = (index + 1..lines.len()).find(|&at| is_divider(lines[at]));
            let end = divider.and_then(|divider| (divider + 1..lines.len()).find(|&at| is_replace_marker(lines[at])));
            let last = end.unwrap_or(lines.len() - 1);
            for flag in keep.iter_mut().take(last + 1).skip(index) {
                *flag = false;
            }
            drop_path_line_above(&mut keep, index);
            index = last + 1;
            continue;
        }
        index += 1;
    }
    let mut out: Vec<&str> = Vec::new();
    for (line, keep) in lines.iter().zip(&keep) {
        if !keep {
            continue;
        }
        if line.trim().is_empty() && out.last().is_none_or(|previous| previous.trim().is_empty()) {
            continue;
        }
        out.push(line);
    }
    out.join("\n").trim().to_owned()
}

fn join_lines(lines: &[&str]) -> String {
    if lines.is_empty() { String::new() } else { format!("{}\n", lines.join("\n")) }
}

fn parse_tool_json(body: &str) -> Vec<TextToolCall> {
    let body = body.trim();
    if !(body.starts_with('{') || body.starts_with('[')) {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_str::<Value>(body) else { return Vec::new() };
    let items = match value {
        Value::Array(items) => items,
        other => vec![other],
    };
    items
        .into_iter()
        .filter_map(|item| {
            let object = item.as_object()?;
            let name = object.get("name").or_else(|| object.get("tool")).and_then(Value::as_str)?.to_owned();
            let arguments = ["arguments", "parameters", "args", "input"].iter().find_map(|key| object.get(*key)).cloned().unwrap_or_else(|| json!({}));
            // Some models send the arguments as a JSON string.
            let arguments = match arguments {
                Value::String(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({})),
                other => other,
            };
            Some(TextToolCall { name, arguments })
        })
        .collect()
}

/// The file name above a block: the nearest line that is not blank or a fence, when it reads like a path.
fn path_above(lines: &[&str], marker: usize) -> Option<String> {
    let mut at = marker;
    while at > 0 {
        at -= 1;
        let candidate = lines[at].trim();
        if candidate.is_empty() || candidate.starts_with("```") {
            continue;
        }
        return clean_path(candidate);
    }
    None
}

/// `**@src/a.rs**`, `File: src/a.rs`, `## src/a.rs:` and the like → `src/a.rs`; None when the line is prose.
pub fn clean_path(line: &str) -> Option<String> {
    let strip = |text: &str| text.trim_matches(|c: char| matches!(c, '`' | '*' | ':' | '#' | '"' | '\'' | '(' | ')' | '[' | ']' | ' ')).to_owned();
    let mut cleaned = strip(line);
    for prefix in ["file:", "filename:", "path:"] {
        if cleaned.len() > prefix.len() && cleaned[..prefix.len()].eq_ignore_ascii_case(prefix) {
            cleaned = strip(&cleaned[prefix.len()..]);
        }
    }
    // `@` marks a mention, not a name: `@a.html` and `path/to/@a.html` mean `a.html`.
    let mut cleaned = cleaned.replace('\\', "/").split('/').map(|segment| segment.trim_start_matches('@')).collect::<Vec<_>>().join("/");
    while let Some(rest) = cleaned.strip_prefix("./") {
        cleaned = rest.to_owned();
    }
    let reads_like_path = !cleaned.is_empty()
        && cleaned.len() < 240
        && !cleaned.contains(char::is_whitespace)
        && !cleaned.contains("://")
        && (cleaned.contains('.') || cleaned.contains('/'))
        && !cleaned.ends_with('.');
    reads_like_path.then_some(cleaned)
}

/// True for the placeholder paths a model copies from an example instead of naming a file.
pub fn is_placeholder_path(path: &str) -> bool {
    let path = path.trim_start_matches("./");
    path.is_empty() || path.starts_with("path/to/") || path.starts_with("/path/to/") || path.eq_ignore_ascii_case("file.ext") || path.starts_with("your/")
}

impl TextEdit {
    /// The tool call that applies this edit.
    pub fn to_tool_call(&self, id: String) -> ToolCall {
        if self.search.trim().is_empty() {
            ToolCall { id, name: "write_file".into(), arguments: json!({ "path": self.path, "contents": self.replace }) }
        } else {
            ToolCall {
                id,
                name: "edit_file".into(),
                arguments: json!({ "path": self.path, "old_string": self.search, "new_string": self.replace }),
            }
        }
    }

    /// The same edit without the line break `join_lines` puts after each section, for text that ends mid-line
    /// (a minified file). None when there is nothing to trim.
    pub fn without_trailing_newline(&self) -> Option<TextEdit> {
        if self.search.is_empty() || !self.search.ends_with('\n') {
            return None;
        }
        Some(TextEdit {
            path: self.path.clone(),
            search: self.search.trim_end_matches(['\n', '\r']).to_owned(),
            replace: self.replace.trim_end_matches(['\n', '\r']).to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_fenced_block_with_a_path_line() {
        let reply = "I'll fix it.\n\nsrc/main.rs\n```rust\n<<<<<<< SEARCH\nfn old() {}\n=======\nfn new() {}\n>>>>>>> REPLACE\n```\nDone.";
        let edits = parse_text_edits(reply);
        assert_eq!(edits, vec![TextEdit { path: "src/main.rs".into(), search: "fn old() {}\n".into(), replace: "fn new() {}\n".into() }]);
    }

    #[test]
    fn a_second_block_inherits_the_path_when_none_is_written() {
        let reply = "**a.txt**\n```\n<<<<<<< SEARCH\none\n=======\n1\n>>>>>>> REPLACE\n<<<<<<< SEARCH\ntwo\n=======\n2\n>>>>>>> REPLACE\n```";
        let edits = parse_text_edits(reply);
        assert_eq!(edits.len(), 2);
        assert!(edits.iter().all(|edit| edit.path == "a.txt"));
    }

    #[test]
    fn an_unclosed_block_is_ignored() {
        assert!(parse_text_edits("a.txt\n<<<<<<< SEARCH\none\n=======\n1\n").is_empty());
    }

    #[test]
    fn a_block_with_no_path_comes_back_with_an_empty_path() {
        let edits = parse_text_edits("Here:\n<<<<<<< SEARCH\nx\n=======\ny\n>>>>>>> REPLACE\n");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].path.is_empty());
    }

    #[test]
    fn empty_search_creates_a_file_and_non_empty_search_edits() {
        let create = TextEdit { path: "n.txt".into(), search: String::new(), replace: "hi\n".into() };
        assert_eq!(create.to_tool_call("1".into()).name, "write_file");
        let edit = TextEdit { path: "n.txt".into(), search: "a\n".into(), replace: "b\n".into() };
        assert_eq!(edit.to_tool_call("2".into()).name, "edit_file");
    }

    /// The reply that failed in the app: the path in a fenced block of its own, spelled with `@`.
    #[test]
    fn a_path_in_its_own_fence_with_an_at_sign_is_found() {
        let reply = "Here is the modified @index.html file:\n\n## @index.html\n\n```\npath/to/@index.html\n```\n\n```\n<<<<<<< SEARCH\n<title>City</title>\n=======\n<title>Digital Twin</title>\n>>>>>>> REPLACE\n<body></body>\n```\n";
        let edits = parse_text_edits(reply);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].path, "path/to/index.html");
        assert!(is_placeholder_path(&edits[0].path));
    }

    #[test]
    fn marker_lines_may_be_shorter_or_longer_and_any_case() {
        let reply = "a.txt\n<<<<<<<< Search\nx\n========\ny\n>>>>>>>>>\n";
        let edits = parse_text_edits(reply);
        assert_eq!(edits, vec![TextEdit { path: "a.txt".into(), search: "x\n".into(), replace: "y\n".into() }]);
    }

    #[test]
    fn clean_path_reads_common_spellings_and_rejects_prose() {
        assert_eq!(clean_path("**@src/a.rs**").as_deref(), Some("src/a.rs"));
        assert_eq!(clean_path("File: .\\src\\a.rs").as_deref(), Some("src/a.rs"));
        assert_eq!(clean_path("### `index.html`:").as_deref(), Some("index.html"));
        assert_eq!(clean_path("Here is the modified file:"), None);
        assert_eq!(clean_path("https://example.com/a.html"), None);
    }

    #[test]
    fn a_tool_block_parses_and_keeps_order_with_edits() {
        let reply = "Let me look.\n```tool\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"a.txt\"}}\n```\nThen:\na.txt\n```\n<<<<<<< SEARCH\none\n=======\n1\n>>>>>>> REPLACE\n```\n```tool\n[{\"name\":\"run_terminal\",\"parameters\":{\"command\":\"ls\"}}]\n```";
        let actions = parse_text_actions(reply, |_| false);
        assert_eq!(actions.len(), 3);
        assert!(matches!(&actions[0], TextAction::Tool(call) if call.name == "read_file" && call.arguments["path"] == "a.txt"));
        assert!(matches!(&actions[1], TextAction::Edit(edit) if edit.path == "a.txt"));
        assert!(matches!(&actions[2], TextAction::Tool(call) if call.name == "run_terminal" && call.arguments["command"] == "ls"));
    }

    #[test]
    fn json_in_an_unlabelled_block_runs_only_for_a_known_tool() {
        let known = "```json\n{\"name\": \"list_dir\", \"arguments\": {}}\n```";
        let example = "```json\n{\"name\": \"my-package\", \"version\": \"1.0.0\"}\n```";
        let is_tool = |name: &str| name == "list_dir";
        assert_eq!(parse_text_actions(known, is_tool).len(), 1);
        assert!(parse_text_actions(example, is_tool).is_empty());
        // A block the model labelled `tool` is a call even when the name is wrong, so the model hears about it.
        assert_eq!(parse_text_actions("```tool\n{\"name\": \"nope\"}\n```", is_tool).len(), 1);
    }

    #[test]
    fn arguments_as_a_json_string_are_decoded() {
        let actions = parse_text_actions("```tool\n{\"name\": \"read_file\", \"arguments\": \"{\\\"path\\\": \\\"a.txt\\\"}\"}\n```", |_| false);
        assert!(matches!(&actions[0], TextAction::Tool(call) if call.arguments["path"] == "a.txt"));
    }

    #[test]
    fn an_edit_that_ends_mid_line_has_a_variant_without_the_final_newline() {
        let edit = TextEdit { path: "i.html".into(), search: "<title>A</title></head>\n".into(), replace: "<title>B</title></head>\n".into() };
        let trimmed = edit.without_trailing_newline().unwrap();
        assert_eq!(trimmed.search, "<title>A</title></head>");
        assert_eq!(trimmed.replace, "<title>B</title></head>");
        assert!(TextEdit { path: "i".into(), search: String::new(), replace: "x\n".into() }.without_trailing_newline().is_none());
    }

    #[test]
    fn strip_actions_keeps_the_prose_and_drops_edit_and_tool_blocks() {
        let reply = "I'll change the title.\n\nsrc/a.html\n```html\n<<<<<<< SEARCH\nold\n=======\nnew\n>>>>>>> REPLACE\n```\n\nThen look:\n```tool\n{\"name\": \"list_dir\"}\n```\nDone.";
        assert_eq!(strip_actions(reply), "I'll change the title.\n\nThen look:\nDone.");
    }

    #[test]
    fn strip_actions_hides_a_block_that_is_still_streaming_and_the_path_only_fence() {
        assert_eq!(strip_actions("Working.\n\na.txt\n```\n<<<<<<< SEARCH\nhalf"), "Working.");
        let quirk = "Here:\n\n```\npath/to/@index.html\n```\n\n```\n<<<<<<< SEARCH\nx\n=======\ny\n>>>>>>> REPLACE\n```\nOK.";
        assert_eq!(strip_actions(quirk), "Here:\n\nOK.");
    }

    #[test]
    fn strip_actions_leaves_ordinary_code_alone() {
        let reply = "Use this:\n```rust\nfn main() {}\n```\nand `json`:\n```json\n{\"a\": 1}\n```";
        assert_eq!(strip_actions(reply), reply);
    }

    #[test]
    fn the_prompt_lists_tools_and_only_agent_mode_edits() {
        let tools = vec![
            json!({"type":"function","function":{"name":"read_file","description":"Read a file.","parameters":{"type":"object","properties":{"path":{},"max_bytes":{}},"required":["path"]}}}),
            json!({"type":"function","function":{"name":"edit_file","description":"Edit.","parameters":{}}}),
        ];
        let agent = protocol_prompt(AgentMode::Agent, &tools);
        assert!(agent.contains("- read_file(path, max_bytes?): Read a file."));
        assert!(!agent.contains("- edit_file("));
        assert!(agent.contains("SEARCH/REPLACE"));
        let ask = protocol_prompt(AgentMode::Ask, &tools);
        assert!(ask.contains("read_file") && !ask.contains("SEARCH/REPLACE"));
    }
}
