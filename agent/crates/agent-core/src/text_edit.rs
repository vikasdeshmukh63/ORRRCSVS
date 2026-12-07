//! Text edit protocol for models without tool calling (e.g. Ollama `llama3`).
//!
//! The model writes SEARCH/REPLACE blocks (Aider's format); the loop turns each block into an
//! `edit_file` or `write_file` call, so the same tools, permissions and change tracking apply.
//!
//! ````text
//! src/main.rs
//! ```
//! <<<<<<< SEARCH
//! old text
//! =======
//! new text
//! >>>>>>> REPLACE
//! ```
//! ````
//!
//! An empty SEARCH section creates the file (or replaces it) with the REPLACE text.

use serde_json::json;

use crate::types::ToolCall;

/// The instruction appended to the system prompt when the model can not call tools.
pub const PROTOCOL_PROMPT: &str = "\
## Editing files\n\
This model can not call tools, so edit files by writing SEARCH/REPLACE blocks in your reply. Every block starts with \
the file path on its own line, then a fenced block:\n\n\
path/to/file.ext\n\
```\n\
<<<<<<< SEARCH\n\
exact existing lines to replace (copy them character for character, with their indentation)\n\
=======\n\
the new lines\n\
>>>>>>> REPLACE\n\
```\n\n\
Rules: SEARCH must match the file exactly and appear once, so include enough surrounding lines to be unique. \
Keep blocks small. To create a new file or replace a whole one, leave SEARCH empty and put the complete file in \
REPLACE. Use several blocks for several changes. Do not paste whole files outside blocks when changing code. \
Paths are relative to the workspace root.\n\n";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub path: String,
    pub search: String,
    pub replace: String,
}

const SEARCH_MARKER: &str = "<<<<<<< SEARCH";
const DIVIDER: &str = "=======";
const REPLACE_MARKER: &str = ">>>>>>> REPLACE";

/// Parse every complete SEARCH/REPLACE block of `text`, in order. Blocks without a resolvable path are
/// returned with an empty `path` so the caller can report them.
pub fn parse_text_edits(text: &str) -> Vec<TextEdit> {
    let lines: Vec<&str> = text.lines().collect();
    let mut edits = Vec::new();
    let mut last_path = String::new();
    let mut index = 0;
    while index < lines.len() {
        if lines[index].trim() != SEARCH_MARKER {
            index += 1;
            continue;
        }
        let Some(divider) = (index + 1..lines.len()).find(|&at| lines[at].trim() == DIVIDER) else { break };
        let Some(end) = (divider + 1..lines.len()).find(|&at| lines[at].trim() == REPLACE_MARKER) else { break };

        if let Some(path) = path_above(&lines, index) {
            last_path = path;
        }
        edits.push(TextEdit {
            path: last_path.clone(),
            search: join_lines(&lines[index + 1..divider]),
            replace: join_lines(&lines[divider + 1..end]),
        });
        index = end + 1;
    }
    edits
}

fn join_lines(lines: &[&str]) -> String {
    if lines.is_empty() { String::new() } else { format!("{}\n", lines.join("\n")) }
}

/// The file name above a block: the nearest non-empty line, skipping one opening code fence.
fn path_above(lines: &[&str], marker: usize) -> Option<String> {
    let mut at = marker;
    if at > 0 && lines[at - 1].trim_start().starts_with("```") {
        at -= 1;
    }
    while at > 0 {
        at -= 1;
        let candidate = lines[at].trim();
        if candidate.is_empty() {
            continue;
        }
        if candidate.starts_with("```") {
            return None;
        }
        let cleaned = candidate.trim_matches(|c: char| matches!(c, '`' | '*' | ':' | '#' | '"' | '\'' | ' ')).trim();
        let cleaned = cleaned.strip_prefix("File:").or_else(|| cleaned.strip_prefix("file:")).unwrap_or(cleaned).trim();
        let looks_like_path = !cleaned.is_empty() && !cleaned.contains(char::is_whitespace) && (cleaned.contains('.') || cleaned.contains('/'));
        return looks_like_path.then(|| cleaned.to_owned());
    }
    None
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
}
