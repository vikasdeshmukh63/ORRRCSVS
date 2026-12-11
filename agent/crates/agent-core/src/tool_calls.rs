//! Tool calls a model wrote as text instead of making them. Local models served through an OpenAI-compatible API
//! (Ollama `qwen2.5-coder`, for one) often answer a request that has tools with the call as JSON in the reply:
//! a bare object, a ```json block, `<tool_call>…</tool_call>`, or OpenAI's own `tool_calls` shape. The loop runs
//! those like real calls. The JSON is often not quite JSON (a JavaScript backtick string, single quotes, raw newlines in
//! a string, a trailing comma), so a value that does not parse is repaired once before it is given up.

use serde_json::{Value, json};

use crate::text_edit::TextToolCall;

/// Largest reply searched for JSON calls.
const MAX_SCAN_BYTES: usize = 200_000;

/// The calls one JSON value describes: `{"name", "arguments"}` (or `parameters` / `args` / `input`), the OpenAI
/// `{"function": {"name", "arguments"}}` and `{"tool_calls": [...]}` shapes, or a list of those.
pub fn calls_from_value(value: &Value) -> Vec<TextToolCall> {
    match value {
        Value::Array(items) => items.iter().flat_map(calls_from_value).collect(),
        Value::Object(object) => {
            if let Some(calls) = object.get("tool_calls") {
                return calls_from_value(calls);
            }
            if let Some(function) = object.get("function").filter(|function| function.is_object()) {
                return calls_from_value(function);
            }
            let Some(name) = object.get("name").or_else(|| object.get("tool")).or_else(|| object.get("tool_name")).and_then(Value::as_str) else {
                return Vec::new();
            };
            let arguments = ["arguments", "parameters", "args", "input"].iter().find_map(|key| object.get(*key)).cloned().unwrap_or_else(|| json!({}));
            // Some models send the arguments as a JSON string, and nested values as stringified
            // booleans / arrays (`"merge": "false"`, `"todos": "[{...}]"`).
            let arguments = match arguments {
                Value::String(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({})),
                other => other,
            };
            let arguments = crate::tools::coerce_tool_arguments(arguments);
            vec![TextToolCall { name: name.to_owned(), arguments }]
        }
        _ => Vec::new(),
    }
}

/// The tool calls written in `text` whose names `is_tool` knows, and the text without them. None when there are none.
pub fn recover_tool_calls(text: &str, is_tool: impl Fn(&str) -> bool) -> Option<(Vec<TextToolCall>, String)> {
    if text.len() > MAX_SCAN_BYTES || !text.contains('{') {
        return None;
    }
    let mut calls = Vec::new();
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    let mut at = 0;
    while let Some(offset) = text[at..].find(['{', '[']) {
        let start = at + offset;
        // Only a value that opens with an object key or an object can be a call; skip `{x}` in code quickly.
        let rest = text[start + 1..].trim_start();
        if !(rest.starts_with(['"', '{', '\''])) {
            at = start + 1;
            continue;
        }
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        let parsed = match stream.next() {
            Some(Ok(value)) => Some((value, start + stream.byte_offset())),
            _ => relaxed_value(&text[start..]).map(|(value, length)| (value, start + length)),
        };
        match parsed {
            Some((value, end)) => {
                let found: Vec<TextToolCall> = calls_from_value(&value).into_iter().filter(|call| is_tool(&call.name)).collect();
                if found.is_empty() {
                    at = start + 1;
                } else {
                    calls.extend(found);
                    cuts.push((start, end));
                    at = end;
                }
            }
            None => at = start + 1,
        }
    }
    if calls.is_empty() {
        return None;
    }
    let mut remaining = String::new();
    let mut from = 0;
    for (start, end) in cuts {
        remaining.push_str(&text[from..start]);
        from = end;
    }
    remaining.push_str(&text[from..]);
    Some((calls, tidy(&remaining)))
}

/// The known tool a reply tried to call when no call could be read from it: `"name": "edit_file"` or a
/// `<tool_call>` tag. The loop asks the model to send the call again.
pub fn attempted_tool_call(text: &str, is_tool: impl Fn(&str) -> bool) -> Option<String> {
    let mut rest = text;
    while let Some(at) = rest.find("\"name\"") {
        rest = &rest[at + 6..];
        let value = rest.trim_start().strip_prefix(':').map(str::trim_start).and_then(|value| value.strip_prefix('"'));
        if let Some(name) = value.and_then(|value| value.split('"').next()) {
            if is_tool(name) {
                return Some(name.to_owned());
            }
        }
    }
    text.contains("<tool_call>").then(|| "a tool".to_owned())
}

/// A short reply that says what the model is about to do ("I'll update the title") rather than what it did: in Agent
/// mode, with no tool called, the loop sends the model back to do it.
pub fn announces_action(text: &str) -> bool {
    let text = text.trim().to_lowercase().replace('\u{2019}', "'");
    if text.is_empty() || text.len() > 600 {
        return false;
    }
    let text = text.replace("let me know", "");
    ["i'll ", "i will ", "let me ", "i'm going to ", "i am going to ", "i'm updating ", "i am updating ", "i'll now ", "now i'll ", "next, i'll "].iter().any(|phrase| text.contains(phrase))
}

/// The value at the start of `text` read leniently, and the bytes it took: strings in backticks, single or triple quotes,
/// raw control characters inside strings, unknown escapes, trailing commas and Python's `True`/`False`/`None`.
fn relaxed_value(text: &str) -> Option<(Value, usize)> {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        match ch {
            '{' | '[' => {
                depth += 1;
                out.push(ch);
            }
            '}' | ']' => {
                while out.ends_with(|c: char| c.is_whitespace()) {
                    out.pop();
                }
                if out.ends_with(',') {
                    out.pop();
                }
                out.push(ch);
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    let value = serde_json::from_str(&out).ok()?;
                    return Some((value, at + ch.len_utf8()));
                }
            }
            '"' if text[at..].starts_with("\"\"\"") => {
                chars.next();
                chars.next();
                let body_start = at + 3;
                let close = text[body_start..].find("\"\"\"")?;
                out.push_str(&serde_json::to_string(text[body_start..body_start + close].trim_start_matches('\n')).ok()?);
                while chars.peek().is_some_and(|(index, _)| *index < body_start + close + 3) {
                    chars.next();
                }
            }
            '"' | '\'' | '`' => {
                let mut body = String::new();
                loop {
                    let (_, next) = chars.next()?;
                    match next {
                        '\\' => {
                            let (_, escaped) = chars.next()?;
                            match escaped {
                                'n' => body.push('\n'),
                                't' => body.push('\t'),
                                'r' => body.push('\r'),
                                'u' if ch == '"' => {
                                    let hex: String = (0..4).filter_map(|_| chars.next().map(|(_, c)| c)).collect();
                                    match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                                        Some(decoded) => body.push(decoded),
                                        None => {
                                            body.push_str("\\u");
                                            body.push_str(&hex);
                                        }
                                    }
                                }
                                '"' | '\'' | '`' | '\\' | '/' => body.push(escaped),
                                other => {
                                    body.push('\\');
                                    body.push(other);
                                }
                            }
                        }
                        close if close == ch => break,
                        other => body.push(other),
                    }
                }
                out.push_str(&serde_json::to_string(&body).ok()?);
            }
            'T' if text[at..].starts_with("True") => {
                out.push_str("true");
                chars.nth(2);
            }
            'F' if text[at..].starts_with("False") => {
                out.push_str("false");
                chars.nth(3);
            }
            'N' if text[at..].starts_with("None") => {
                out.push_str("null");
                chars.nth(2);
            }
            other => out.push(other),
        }
    }
    None
}

/// What is left once the calls are cut out: no `<tool_call>` tags and no fences left empty.
fn tidy(text: &str) -> String {
    let text = text.replace("<tool_call>", "").replace("</tool_call>", "").replace("<|tool_call|>", "");
    let lines: Vec<&str> = text.lines().collect();
    let mut keep = vec![true; lines.len()];
    let mut index = 0;
    while index < lines.len() {
        if lines[index].trim_start().starts_with("```") {
            if let Some(close) = (index + 1..lines.len()).find(|&at| lines[at].trim() == "```") {
                if lines[index + 1..close].iter().all(|line| line.trim().is_empty()) {
                    for flag in keep.iter_mut().take(close + 1).skip(index) {
                        *flag = false;
                    }
                }
                index = close + 1;
                continue;
            }
        }
        index += 1;
    }
    let kept: Vec<&str> = lines.iter().zip(&keep).filter(|(_, keep)| **keep).map(|(line, _)| *line).collect();
    kept.join("\n").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(name: &str) -> bool {
        matches!(name, "edit_file" | "read_file")
    }

    /// The reply that did nothing in the app: two bare objects back to back.
    #[test]
    fn bare_objects_back_to_back_are_calls() {
        let reply = r#"{"name": "edit_file", "arguments": {"path": "@root/@index.html", "old_string": "a", "new_string": "b"}}{"name": "read_file", "arguments": {"path": "x"}}"#;
        let (calls, rest) = recover_tool_calls(reply, known).unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].arguments["new_string"], "b");
        assert_eq!(rest, "");
    }

    #[test]
    fn fenced_tagged_and_openai_shapes() {
        let fenced = "I'll read it.\n```json\n{\"name\": \"read_file\", \"parameters\": {\"path\": \"a\"}}\n```";
        let (calls, rest) = recover_tool_calls(fenced, known).unwrap();
        assert_eq!((calls.len(), rest.as_str()), (1, "I'll read it."));
        let tagged = "<tool_call>\n{\"name\": \"read_file\", \"arguments\": \"{\\\"path\\\": \\\"a\\\"}\"}\n</tool_call>";
        assert_eq!(recover_tool_calls(tagged, known).unwrap().0[0].arguments["path"], "a");
        let openai = r#"{"tool_calls": [{"type": "function", "function": {"name": "read_file", "arguments": "{\"path\": \"b\"}"}}]}"#;
        assert_eq!(recover_tool_calls(openai, known).unwrap().0[0].arguments["path"], "b");
    }

    /// qwen2.5-coder's call that did nothing: the edit as a JavaScript template string.
    #[test]
    fn near_json_calls_are_repaired() {
        let reply = "I'll update the page title.\n\n{\"name\": \"edit_file\", \"arguments\": {\n  \"target_file\": \"/index.html\",\n  \"instructions\": \"Change it.\",\n  \"code_edit\": `<title>Digital Twin</title>\\n<!-- ... existing code ... -->`\n}}";
        let (calls, rest) = recover_tool_calls(reply, known).unwrap();
        assert_eq!(calls[0].arguments["code_edit"], "<title>Digital Twin</title>\n<!-- ... existing code ... -->");
        assert_eq!(rest, "I'll update the page title.");
        let single = "{'name': 'read_file', 'arguments': {'path': 'a.rs',}, 'extra': True}";
        assert_eq!(recover_tool_calls(single, known).unwrap().0[0].arguments["path"], "a.rs");
        let raw_newline = "{\"name\": \"edit_file\", \"arguments\": {\"code_edit\": \"line one\nline \\\"two\\\"\"}}";
        assert_eq!(recover_tool_calls(raw_newline, known).unwrap().0[0].arguments["code_edit"], "line one\nline \"two\"");
        let triple = "{\"name\": \"edit_file\", \"arguments\": {\"code_edit\": \"\"\"\n<h1>Hi</h1>\n\"\"\"}}";
        assert_eq!(recover_tool_calls(triple, known).unwrap().0[0].arguments["code_edit"], "<h1>Hi</h1>\n");
    }

    #[test]
    fn a_promise_is_told_from_a_report() {
        assert!(announces_action("I'll update the page title in index.html to \"New Title\" based on your study."));
        assert!(announces_action("Let me read the file first."));
        assert!(!announces_action("I have updated the page title in `index.html`."));
        assert!(!announces_action("Done. Let me know if you want more changes."));
    }

    #[test]
    fn an_unreadable_call_is_noticed() {
        assert_eq!(attempted_tool_call("{\"name\": \"edit_file\", \"arguments\": {oops", known).as_deref(), Some("edit_file"));
        assert_eq!(attempted_tool_call("{\"name\": \"my-package\"}", known), None);
    }

    #[test]
    fn json_that_is_not_a_known_call_is_left_alone() {
        assert!(recover_tool_calls("```json\n{\"name\": \"my-package\", \"version\": \"1.0.0\"}\n```", known).is_none());
        assert!(recover_tool_calls("fn main() { let x = {1}; }", known).is_none());
    }

    #[test]
    fn stringified_bool_args_are_coerced() {
        let value = json!({
            "name": "todo_write",
            "arguments": { "merge": "false", "todos": [{ "id": "1", "content": "Read", "status": "pending" }] }
        });
        let calls = calls_from_value(&value);
        assert_eq!(calls[0].arguments["merge"], json!(false));
        assert_eq!(calls[0].arguments["todos"][0]["id"], json!("1"));
    }
}
