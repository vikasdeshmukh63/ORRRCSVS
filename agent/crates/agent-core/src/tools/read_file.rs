use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;

use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct ReadFileArgs {
    #[serde(alias = "target_file", alias = "file_path", alias = "file")]
    pub path: String,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    /// First line to return, 1-based.
    #[serde(default, alias = "start_line_one_indexed")]
    pub start_line: Option<usize>,
    /// Last line to return, inclusive.
    #[serde(default, alias = "end_line_one_indexed_inclusive")]
    pub end_line: Option<usize>,
    #[serde(default)]
    pub should_read_entire_file: bool,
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

fn skill_id_from_path(path: &str) -> Option<String> {
    let mut norm = path.trim().replace('\\', "/");
    for prefix in ["//?/", "/?/"] {
        if let Some(rest) = norm.strip_prefix(prefix) {
            norm = rest.to_owned();
            break;
        }
    }
    let lower = norm.to_ascii_lowercase();
    let marker = "/skills/";
    let idx = lower.rfind(marker)?;
    let after = &norm[idx + marker.len()..];
    let mut parts = after.split('/').filter(|part| {
        let part = part.trim();
        !part.is_empty() && !part.eq_ignore_ascii_case("bundled")
    });
    let id = parts.next()?.trim();
    if id.is_empty() {
        return None;
    }
    Some(id.to_owned())
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Read the contents of a file. Paths are workspace-relative. For Agent Skills, call `read_skill` with the skill id \
         instead of an absolute skill path. Read the whole file (should_read_entire_file) when it is small or you are about to edit it; \
         for a long file, read the part you need with start_line_one_indexed and end_line_one_indexed_inclusive."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target_file": { "type": "string", "description": "The file to read, relative to the workspace (not an absolute AppData/skills path)" },
                "should_read_entire_file": { "type": "boolean", "description": "Read the whole file" },
                "start_line_one_indexed": { "type": "integer", "minimum": 1, "description": "First line to read" },
                "end_line_one_indexed_inclusive": { "type": "integer", "minimum": 1, "description": "Last line to read" },
                "explanation": { "type": "string", "description": "One sentence on why this tool is used" }
            },
            "required": ["target_file"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ReadFileArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let requested = args.path.trim();
        if requested.is_empty() {
            return Ok(ToolOutcome::ok("target_file is empty; pass a workspace-relative path such as `src/main.rs`."));
        }

        let path = match cx.ensure_inside_workspace(std::path::Path::new(requested)) {
            Ok(path) => path,
            Err(error) => {
                // Absolute skill paths: prefer reading the file when it exists; otherwise guide to read_skill.
                if let Some(id) = skill_id_from_path(requested) {
                    let candidate = strip_verbatim_path(std::path::PathBuf::from(requested));
                    if candidate.is_file() {
                        match fs::read(&candidate).await {
                            Ok(bytes) => {
                                let text = String::from_utf8_lossy(&bytes).into_owned();
                                return Ok(ToolOutcome::ok(format_read_body(text, &args)));
                            }
                            Err(read_error) => {
                                return Ok(ToolOutcome::ok(format!(
                                    "cannot read skill file `{requested}`: {read_error}. Call `read_skill` with skill_id `{id}`."
                                )));
                            }
                        }
                    }
                    return Ok(ToolOutcome::ok(format!(
                        "{error}\nThis looks like a skill path. Call `read_skill` with skill_id `{id}` instead of read_file."
                    )));
                }
                let hint = cx.workspace_top_entries(16);
                return Ok(ToolOutcome::ok(format!(
                    "{error}\nWorkspace entries: {}\nUse a path relative to the workspace root.",
                    if hint.is_empty() { "(empty)".into() } else { hint.join(" ") }
                )));
            }
        };

        if !path.exists() {
            let hint = cx.workspace_top_entries(16);
            let mut msg = format!(
                "`{requested}` was not found.\nWorkspace entries: {}",
                if hint.is_empty() { "(empty)".into() } else { hint.join(" ") }
            );
            if let Some(id) = skill_id_from_path(requested) {
                msg.push_str(&format!("\nIf you meant a skill, call `read_skill` with skill_id `{id}`."));
            }
            return Ok(ToolOutcome::ok(msg));
        }
        if path.is_dir() {
            return Ok(ToolOutcome::ok(format!(
                "`{requested}` is a folder; use list_dir on it (or read_file on a file inside it)."
            )));
        }

        let bytes = match fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                return Ok(ToolOutcome::ok(format!("cannot read `{requested}`: {error}")));
            }
        };
        Ok(ToolOutcome::ok(format_read_body(String::from_utf8_lossy(&bytes).into_owned(), &args)))
    }
}

fn strip_verbatim_path(path: std::path::PathBuf) -> std::path::PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        std::path::PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        std::path::PathBuf::from(rest)
    } else {
        path
    }
}

fn format_read_body(text: String, args: &ReadFileArgs) -> String {
    let (start, end) = if args.should_read_entire_file {
        (None, None)
    } else {
        (args.start_line, args.end_line)
    };
    let (mut body, note) = match slice_lines(&text, start, end) {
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
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::AgentMode;
    use crate::tools::ToolContext;
    use std::fs;

    #[test]
    fn a_line_range_is_inclusive_and_one_based() {
        let (part, from, to, total) = slice_lines("a\nb\nc\nd\n", Some(2), Some(3)).unwrap();
        assert_eq!((part.as_str(), from, to, total), ("b\nc\n", 2, 3, 4));
        let (part, ..) = slice_lines("a\nb\n", Some(2), None).unwrap();
        assert_eq!(part, "b\n");
        assert!(slice_lines("a\n", None, None).is_none());
    }

    #[test]
    fn skill_id_parsed_from_absolute_skill_path() {
        let id = skill_id_from_path(r"C:\Users\jones\AppData\Roaming\Orca\data\skills\web-design-guidelines\SKILL.md");
        assert_eq!(id.as_deref(), Some("web-design-guidelines"));
        let bundled = skill_id_from_path(r"\\?\E:\ORRRCSVS\agent\skills\bundled\web-design-guidelines\references\command.md");
        assert_eq!(bundled.as_deref(), Some("web-design-guidelines"));
    }

    #[tokio::test]
    async fn outside_skill_path_soft_redirects_to_read_skill() {
        let dir = std::env::temp_dir().join(format!("orca-read-file-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cx = ToolContext::new(&dir, AgentMode::Ask);
        let out = ReadFileTool
            .call(
                json!({
                    "target_file": r"C:\Users\jones\AppData\Roaming\Orca\data\skills\frontend-design\SKILL.md"
                }),
                &cx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("read_skill"), "{}", out.content);
        assert!(out.content.contains("frontend-design"), "{}", out.content);
        let _ = fs::remove_dir_all(&dir);
    }
}
