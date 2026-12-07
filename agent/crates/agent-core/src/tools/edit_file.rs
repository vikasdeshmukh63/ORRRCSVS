//! The editing tools, as Cursor's agent has them: `edit_file` (a lazy edit merged into the file by the apply step),
//! `search_replace` (an exact replacement) and `reapply` (the last `edit_file` of a file again, through the apply model).

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::fs_util::{WriteTarget, commit, is_uniform_crlf, read_text, resolve_write_target, stats_text, with_warning};
use super::{LastEdit, Tool, ToolContext, ToolError, ToolOutcome};
use crate::apply::{has_markers, is_marker_line, merge_code_edit};
use crate::diff::unified_diff;

/// Characters of the applied diff returned to the model, so it can check the edit.
const RESULT_DIFF_CHARS: usize = 4_000;

#[derive(Debug, Deserialize)]
pub struct EditFileArgs {
    #[serde(alias = "target_file", alias = "file_path", alias = "file")]
    pub path: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default, alias = "code", alias = "content", alias = "contents")]
    pub code_edit: Option<String>,
    /// The older exact-replacement form, still accepted.
    #[serde(default)]
    pub old_string: Option<String>,
    #[serde(default)]
    pub new_string: Option<String>,
    #[serde(default)]
    pub replace_all: bool,
}

#[derive(Debug, Deserialize)]
pub struct SearchReplaceArgs {
    #[serde(alias = "path", alias = "target_file", alias = "file")]
    pub file_path: String,
    pub old_string: String,
    pub new_string: String,
    #[serde(default)]
    pub replace_all: bool,
}

#[derive(Debug, Deserialize)]
pub struct ReapplyArgs {
    #[serde(alias = "path", alias = "file_path", alias = "file")]
    pub target_file: String,
}

pub struct EditFileTool;
pub struct SearchReplaceTool;
pub struct ReapplyTool;

fn parse<T: for<'de> Deserialize<'de>>(arguments: Value) -> Result<T, ToolError> {
    serde_json::from_value(arguments).map_err(|error| ToolError::Message(error.to_string()))
}

/// What a write tool tells the model: the stats and the diff it made.
fn edit_result(verb: &str, target: &WriteTarget, before: &str, after: &str, stats: &str) -> String {
    let diff = unified_diff(&target.rel, before, after, 2);
    let mut shown: String = diff.chars().take(RESULT_DIFF_CHARS).collect();
    if diff.chars().count() > RESULT_DIFF_CHARS {
        shown.push_str("\n… (diff cut)");
    }
    with_warning(format!("{verb} {} ({stats})\n\nThe applied change:\n```diff\n{shown}\n```", target.rel), target)
}

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn description(&self) -> &str {
        "Propose an edit to an existing file or create a new file. The edit is applied by a less capable apply step, so make it clear and unambiguous. \
         In code_edit, write only the lines you change, with two or three unchanged lines around each change so it can be placed, and stand for each \
         stretch of unchanged code you leave out with a comment `// ... existing code ...` (in the file's comment style, e.g. `<!-- ... existing code ... -->`). \
         Never leave code out without that comment, or it is deleted. For a new file, write the whole file. Give one sentence of instructions saying what the edit does. \
         The result shows the diff that was applied: check it."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target_file": { "type": "string", "description": "The file to edit or create, relative to the workspace" },
                "instructions": { "type": "string", "description": "One sentence, in the first person, saying what the edit does, e.g. 'I am renaming the title.'" },
                "code_edit": { "type": "string", "description": "Only the changed lines with a little context, and `// ... existing code ...` comments for unchanged code" }
            },
            "required": ["target_file", "instructions", "code_edit"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: EditFileArgs = parse(arguments)?;
        if let Some(old) = &args.old_string {
            let new = args.new_string.clone().unwrap_or_default();
            return search_replace(cx, &args.path, old, &new, args.replace_all).await;
        }
        let Some(code_edit) = args.code_edit.filter(|code| !code.trim().is_empty()) else {
            return Err(ToolError::Message("code_edit is empty: write the changed code, with `// ... existing code ...` for unchanged parts".into()));
        };
        let target = resolve_write_target(cx, &args.path)?;
        let Some(before) = read_text(&target.full, &target.rel).await? else {
            if has_markers(&code_edit) && code_edit.lines().filter(|line| !is_marker_line(line) && !line.trim().is_empty()).count() < 3 {
                return Err(ToolError::Message(format!("`{}` does not exist. To create it, write the whole file in code_edit", target.rel)));
            }
            let contents: String = code_edit.lines().filter(|line| !is_marker_line(line)).collect::<Vec<_>>().join("\n") + "\n";
            let summary = commit(cx, &target, None, Some(contents.clone()), "edit_file").await?;
            return Ok(ToolOutcome::ok(edit_result("created", &target, "", &contents, &stats_text(&summary))));
        };

        let after = match merge_code_edit(&before, &code_edit) {
            Ok(after) => after,
            Err(reason) => match &cx.apply_model {
                Some(model) => model
                    .apply(&target.rel, &before, &args.instructions, &code_edit)
                    .await
                    .map_err(|error| ToolError::Message(format!("{reason}. The apply model failed too: {error}")))?,
                None => return Err(ToolError::Message(reason)),
            },
        };
        if after == before {
            return Err(ToolError::Message(format!(
                "the edit made no change to `{}`: the code in code_edit is already there, or it could not be placed. Read the file and try again",
                target.rel
            )));
        }
        cx.remember_edit(&target.rel, LastEdit { before: before.clone(), instructions: args.instructions.clone(), code_edit });
        let summary = commit(cx, &target, Some(before.clone()), Some(after.clone()), "edit_file").await?;
        Ok(ToolOutcome::ok(edit_result("edited", &target, &before, &after, &stats_text(&summary))))
    }
}

#[async_trait]
impl Tool for SearchReplaceTool {
    fn name(&self) -> &str {
        "search_replace"
    }

    fn description(&self) -> &str {
        "Replace one exact piece of text in a file. old_string must be copied exactly from the file (indentation included) and be unique in it: \
         include three to five lines of context around the change, or set replace_all. Best for small, precise edits; use edit_file for bigger ones."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": { "type": "string", "description": "The file, relative to the workspace" },
                "old_string": { "type": "string", "description": "The exact text to replace, unique in the file" },
                "new_string": { "type": "string", "description": "The text to put in its place" },
                "replace_all": { "type": "boolean", "description": "Replace every occurrence" }
            },
            "required": ["file_path", "old_string", "new_string"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: SearchReplaceArgs = parse(arguments)?;
        search_replace(cx, &args.file_path, &args.old_string, &args.new_string, args.replace_all).await
    }
}

async fn search_replace(cx: &ToolContext, path: &str, old: &str, new: &str, replace_all: bool) -> Result<ToolOutcome, ToolError> {
    let target = resolve_write_target(cx, path)?;
    let before = read_text(&target.full, &target.rel)
        .await?
        .ok_or_else(|| ToolError::Message(format!("`{}` does not exist; create it with edit_file", target.rel)))?;
    let edited = apply_edit(&before, old, new, replace_all, &target.rel)?;
    let summary = commit(cx, &target, Some(before.clone()), Some(edited.text.clone()), "search_replace").await?;
    let count = edited.replacements;
    let stats = format!("{}, {count} replacement{}", stats_text(&summary), if count == 1 { "" } else { "s" });
    Ok(ToolOutcome::ok(edit_result("edited", &target, &before, &edited.text, &stats)))
}

#[async_trait]
impl Tool for ReapplyTool {
    fn name(&self) -> &str {
        "reapply"
    }

    fn description(&self) -> &str {
        "Apply the last edit_file of a file again with the smarter apply model. Use it right after an edit_file whose diff is not what you meant."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "target_file": { "type": "string", "description": "The file whose last edit to apply again" } },
            "required": ["target_file"],
        })
    }

    async fn call(&self, arguments: Value, cx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ReapplyArgs = parse(arguments)?;
        let target = resolve_write_target(cx, &args.target_file)?;
        let Some(last) = cx.last_edit(&target.rel) else {
            return Err(ToolError::Message(format!("no edit_file of `{}` in this run to apply again", target.rel)));
        };
        let Some(model) = &cx.apply_model else {
            return Err(ToolError::Message("no apply model is available".into()));
        };
        let current = read_text(&target.full, &target.rel).await?.unwrap_or_default();
        let after = model.apply(&target.rel, &last.before, &last.instructions, &last.code_edit).await.map_err(ToolError::Message)?;
        let summary = commit(cx, &target, Some(current.clone()), Some(after.clone()), "reapply").await?;
        Ok(ToolOutcome::ok(edit_result("reapplied", &target, &current, &after, &stats_text(&summary))))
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
        return Err(ToolError::Message("old_string is empty; use edit_file to create or rewrite a file".into()));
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
