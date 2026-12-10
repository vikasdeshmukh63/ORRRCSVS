//! Coerce tool arguments written by text-protocol / weak tool-calling models.
//!
//! Local models often emit `"merge": "false"` or `"todos": "[{...}]"` (strings) instead of
//! real JSON booleans and arrays. Without coercion, serde fails and the UI paints a red tool_error.

use serde_json::Value;

/// Recursively coerce stringified JSON literals inside a tool-arguments object.
pub fn coerce_tool_arguments(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, coerce_value(v))).collect()),
        Value::Array(items) => Value::Array(items.into_iter().map(coerce_value).collect()),
        other => coerce_value(other),
    }
}

fn coerce_value(value: Value) -> Value {
    match value {
        Value::String(text) => coerce_string(text),
        Value::Array(items) => Value::Array(items.into_iter().map(coerce_value).collect()),
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, coerce_value(v))).collect()),
        other => other,
    }
}

fn coerce_string(text: String) -> Value {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Value::String(text);
    }
    if trimmed.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if trimmed.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }
    if trimmed.eq_ignore_ascii_case("null") {
        return Value::Null;
    }
    // JSON object / array encoded as a string.
    if (trimmed.starts_with('{') && trimmed.ends_with('}')) || (trimmed.starts_with('[') && trimmed.ends_with(']')) {
        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            return coerce_value(parsed);
        }
    }
    // Quoted JSON string (e.g. "\"false\"").
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        if let Ok(inner) = serde_json::from_str::<String>(trimmed) {
            return coerce_string(inner);
        }
    }
    // Do not coerce numeric-looking strings: ids like "1" must stay strings.
    Value::String(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn coerces_string_bools_and_json_arrays() {
        let raw = json!({
            "merge": "false",
            "todos": "[{\"id\":\"1\",\"content\":\"Read\",\"status\":\"in_progress\"}]"
        });
        let coerced = coerce_tool_arguments(raw);
        assert_eq!(coerced["merge"], json!(false));
        assert!(coerced["todos"].is_array(), "{coerced}");
        assert_eq!(coerced["todos"][0]["id"], json!("1"));
    }

    #[test]
    fn coerces_merge_true_string() {
        let coerced = coerce_tool_arguments(json!({ "merge": "true", "todos": [] }));
        assert_eq!(coerced["merge"], json!(true));
    }
}
