use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::fs_util::{commit, is_uniform_crlf, read_text, resolve_write_target, stats_text, with_warning};
use super::{Tool, ToolContext, ToolError, ToolOutcome};

#[derive(Debug, Deserialize)]
pub struct EditFileArgs {
    pub path: String,
    pub old_string: String,
    pub new_string: String,
    #[serde(default)]
    pub replace_all: bool,
}

pub struct EditFileTool;

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn description(&self) -> &str {
        "Edit an existing file by replacing old_string with new_string. old_string must match the file exactly \
         (indentation included) and be unique in it: include a few surrounding lines, or set replace_all. \
         Read the file first. Prefer this over write_file for changes to existing files."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path relative to the workspace" },
                "old_string": { "type": "string", "description": "Exact text to replace; must be unique unless replace_all" },
                "new_string": { "type": "string", "description": "Replacement text" },
                "replace_all": { "type": "boolean", "description": "Replace every occurrence" }
            },
            "required": ["path", "old_string", "new_string"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: EditFileArgs = serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))?;
        let target = resolve_write_target(cx, &args.path)?;
        let before = read_text(&target.full, &target.rel)
            .await?
            .ok_or_else(|| ToolError::Message(format!("`{}` does not exist; use write_file to create it", target.rel)))?;

        let after = apply_edit(&before, &args.old_string, &args.new_string, args.replace_all, &target.rel)?;
        let summary = commit(cx, &target, Some(before), Some(after.text), "edit_file").await?;
        let count = after.replacements;
        Ok(ToolOutcome::ok(with_warning(
            format!("edited {} ({}, {count} replacement{})", target.rel, stats_text(&summary), if count == 1 { "" } else { "s" }),
            &target,
        )))
    }
}

#[derive(Debug)]
pub(super) struct Edited {
    pub text: String,
    pub replacements: usize,
}

/// Replace `old` with `new` in `before`, working in LF and restoring CRLF when the file is uniformly CRLF.
pub(super) fn apply_edit(before: &str, old: &str, new: &str, replace_all: bool, shown: &str) -> Result<Edited, ToolError> {
    if old.is_empty() {
        return Err(ToolError::Message("old_string is empty; use write_file to create or replace a whole file".into()));
    }
    if old == new {
        return Err(ToolError::Message("old_string and new_string are identical".into()));
    }
    let crlf = is_uniform_crlf(before);
    let doc = before.replace("\r\n", "\n");
    let old = old.replace("\r\n", "\n");
    let new = new.replace("\r\n", "\n");

    let exact = doc.matches(&old).count();
    let (text, replacements) = match exact {
        0 => {
            let found = find_trimmed_lines(&doc, &old);
            match found.as_slice() {
                [] => return Err(ToolError::Message(not_found(&doc, &old, shown))),
                [(start, end)] => (replace_lines(&doc, *start, *end, &new), 1),
                many => {
                    return Err(ToolError::Message(format!(
                        "old_string matches {} places in `{shown}` once whitespace is ignored; add surrounding lines to make it unique",
                        many.len()
                    )));
                }
            }
        }
        1 => (doc.replacen(&old, &new, 1), 1),
        many if replace_all => (doc.replace(&old, &new), many),
        many => {
            return Err(ToolError::Message(format!(
                "old_string matches {many} places in `{shown}`; add surrounding lines to make it unique, or set replace_all"
            )));
        }
    };
    Ok(Edited { text: if crlf { text.replace('\n', "\r\n") } else { text }, replacements })
}

/// Line ranges (`start..end`) of `doc` whose lines equal the lines of `old` when both are trimmed.
fn find_trimmed_lines(doc: &str, old: &str) -> Vec<(usize, usize)> {
    let wanted: Vec<&str> = old.trim_matches('\n').split('\n').map(str::trim).collect();
    if wanted.iter().all(|line| line.is_empty()) {
        return Vec::new();
    }
    let lines: Vec<&str> = doc.split('\n').collect();
    if wanted.len() > lines.len() {
        return Vec::new();
    }
    (0..=lines.len() - wanted.len())
        .filter(|&start| wanted.iter().enumerate().all(|(offset, line)| lines[start + offset].trim() == *line))
        .map(|start| (start, start + wanted.len()))
        .collect()
}

/// Replace lines `start..end` of `doc` with `new`, keeping the line structure around them.
fn replace_lines(doc: &str, start: usize, end: usize, new: &str) -> String {
    let lines: Vec<&str> = doc.split('\n').collect();
    let mut out: Vec<&str> = lines[..start].to_vec();
    let replacement = new.trim_matches('\n');
    if !replacement.is_empty() || new.contains('\n') {
        out.extend(replacement.split('\n'));
    }
    out.extend(&lines[end..]);
    out.join("\n")
}

fn not_found(doc: &str, old: &str, shown: &str) -> String {
    let first = old.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
    let hint = doc
        .lines()
        .position(|line| !first.is_empty() && line.trim() == first)
        .map(|index| format!(" The first line of old_string does appear at line {}; the lines after it differ.", index + 1))
        .unwrap_or_default();
    format!("old_string was not found in `{shown}`. It must match the file exactly, including indentation; read the file again and copy the lines.{hint}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_a_unique_match() {
        let edited = apply_edit("a\nb\nc\n", "b", "B", false, "f").unwrap();
        assert_eq!((edited.text.as_str(), edited.replacements), ("a\nB\nc\n", 1));
    }

    #[test]
    fn an_ambiguous_match_is_refused_unless_replace_all() {
        let error = apply_edit("x\nx\n", "x", "y", false, "f").unwrap_err().to_string();
        assert!(error.contains("2 places"), "{error}");
        let edited = apply_edit("x\nx\n", "x", "y", true, "f").unwrap();
        assert_eq!((edited.text.as_str(), edited.replacements), ("y\ny\n", 2));
    }

    #[test]
    fn a_missing_match_hints_where_the_first_line_is() {
        let error = apply_edit("fn a() {\n    one();\n}\n", "fn a() {\n    two();\n}", "x", false, "f.rs").unwrap_err().to_string();
        assert!(error.contains("not found") || error.contains("not found in"), "{error}");
        assert!(error.contains("line 1"), "{error}");
    }

    #[test]
    fn crlf_files_stay_crlf_and_match_lf_arguments() {
        let edited = apply_edit("a\r\nb\r\nc\r\n", "a\nb", "a\nB", false, "f").unwrap();
        assert_eq!(edited.text, "a\r\nB\r\nc\r\n");
    }

    #[test]
    fn indentation_drift_is_tolerated_when_unique() {
        let doc = "fn main() {\n    let x = 1;\n    run(x);\n}\n";
        let edited = apply_edit(doc, "let x = 1;\nrun(x);", "    let x = 2;\n    run(x);", false, "f").unwrap();
        assert_eq!(edited.text, "fn main() {\n    let x = 2;\n    run(x);\n}\n");
    }

    #[test]
    fn identical_or_empty_strings_are_errors() {
        assert!(apply_edit("a", "a", "a", false, "f").is_err());
        assert!(apply_edit("a", "", "b", false, "f").is_err());
    }
}
