use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;

use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct ReadFileArgs {
    pub path: String,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    /// First line to return, 1-based.
    #[serde(default)]
    pub start_line: Option<usize>,
    /// Last line to return, inclusive.
    #[serde(default)]
    pub end_line: Option<usize>,
}

/// What a read returns when the caller sets no limit: a big file must not flood the conversation.
const DEFAULT_MAX_BYTES: usize = 100_000;

pub struct ReadFileTool;

/// `text` limited to the 1-based inclusive line range, or None when no range is asked for.
fn slice_lines(text: &str, start: Option<usize>, end: Option<usize>) -> Option<(String, usize, usize, usize)> {
    if start.is_none() && end.is_none() {
        return None;
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let total = lines.len();
    let from = start.unwrap_or(1).max(1);
    let to = end.unwrap_or(total).min(total);
    if from > to {
        return Some((String::new(), from, to, total));
    }
    Some((lines[from - 1..to].concat(), from, to, total))
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Read a UTF-8 text file under the workspace root. Large files are cut; pass start_line and end_line (1-based) to read a part."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path relative to the workspace" },
                "start_line": { "type": "integer", "minimum": 1 },
                "end_line": { "type": "integer", "minimum": 1 },
                "max_bytes": { "type": "integer", "minimum": 1 }
            },
            "required": ["path"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ReadFileArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let path = cx.ensure_inside_workspace(std::path::Path::new(&args.path))?;
        if path.is_dir() {
            return Err(ToolError::Message(format!("`{}` is a folder; use list_dir", args.path)));
        }
        let bytes = fs::read(&path).await.map_err(|error| ToolError::Message(format!("cannot read `{}`: {error}", args.path)))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();

        let (mut body, note) = match slice_lines(&text, args.start_line, args.end_line) {
            Some((part, from, to, total)) => (part, Some(format!("\n[lines {from}-{to} of {total}]"))),
            None => (text, None),
        };
        let limit = args.max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
        let mut cut = false;
        if body.len() > limit {
            let mut end = limit;
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            body.truncate(end);
            cut = true;
        }
        if cut {
            body.push_str(&format!("\n[cut at {limit} bytes; read the rest with start_line and end_line]"));
        } else if let Some(note) = note {
            body.push_str(&note);
        }
        Ok(ToolOutcome::ok(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_range_is_inclusive_and_one_based() {
        let (part, from, to, total) = slice_lines("a\nb\nc\nd\n", Some(2), Some(3)).unwrap();
        assert_eq!((part.as_str(), from, to, total), ("b\nc\n", 2, 3, 4));
        let (part, ..) = slice_lines("a\nb\n", Some(2), None).unwrap();
        assert_eq!(part, "b\n");
        assert!(slice_lines("a\n", None, None).is_none());
    }
}
