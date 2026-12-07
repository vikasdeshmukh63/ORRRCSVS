//! Tool calls a model wrote as text instead of making them. Local models served through an OpenAI-compatible API
//! (Ollama `qwen2.5-coder`, for one) often answer a request that has tools with the call as JSON in the reply:
//! a bare object, a ```json block, `<tool_call>…</tool_call>`, or OpenAI's own `tool_calls` shape. The loop runs
//! those like real calls.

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
            // Some models send the arguments as a JSON string.
            let arguments = match arguments {
                Value::String(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({})),
                other => other,
            };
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
        if !(rest.starts_with('"') || rest.starts_with('{')) {
            at = start + 1;
            continue;
        }
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                let end = start + stream.byte_offset();
                let found: Vec<TextToolCall> = calls_from_value(&value).into_iter().filter(|call| is_tool(&call.name)).collect();
                if found.is_empty() {
                    at = start + 1;
                } else {
                    calls.extend(found);
                    cuts.push((start, end));
                    at = end;
                }
            }
            _ => at = start + 1,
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

    #[test]
    fn json_that_is_not_a_known_call_is_left_alone() {
        assert!(recover_tool_calls("```json\n{\"name\": \"my-package\", \"version\": \"1.0.0\"}\n```", known).is_none());
        assert!(recover_tool_calls("fn main() { let x = {1}; }", known).is_none());
    }
}
