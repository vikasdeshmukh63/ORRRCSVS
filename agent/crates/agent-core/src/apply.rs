//! Applying a lazy edit, as Cursor's `edit_file` does: the model writes only the code that changes, with a little
//! unchanged context around it, and stands for the code it leaves out with a comment such as
//! `// ... existing code ...`. This module merges such an edit into the file.
//!
//! Cursor runs a separate apply model for the merge. Here a deterministic merge comes first: each part of the edit is
//! placed by its unchanged context lines, and a fragment of a minified file by unique text at its two ends. When
//! neither finds the place, an [`ApplyModel`] (the chat model itself, by default) rewrites the whole file.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;

use crate::provider::{ChatRequest, Provider, ProviderStream};
use crate::types::{Message, Role};

/// Largest file the apply model is asked to rewrite whole.
const APPLY_MODEL_MAX_CHARS: usize = 60_000;

/// How far past a part's first anchor its last anchor is looked for, in lines: `factor * part + slack`.
const TAIL_WINDOW_FACTOR: usize = 3;
const TAIL_WINDOW_SLACK: usize = 30;

/// A line that stands for unchanged code: `// ... existing code ...`, `<!-- ... -->`, `# ... rest of file ...`.
pub fn is_marker_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.len() > 120 {
        return false;
    }
    let inner = trimmed
        .trim_start_matches(|c: char| matches!(c, '/' | '#' | '*' | '<' | '!' | '-' | '{' | '(' | ';' | '%' | '"' | '\'' | ' '))
        .trim_end_matches(|c: char| matches!(c, '/' | '*' | '>' | '-' | '}' | ')' | ' '))
        .trim();
    let lower = inner.to_lowercase();
    if lower == "..." || lower == "…" {
        return true;
    }
    let dotted = lower.starts_with("...") || lower.starts_with('…') || lower.ends_with("...") || lower.ends_with('…');
    let words = ["existing", "unchanged", "rest of", "remaining", "same as before", "previous code", "other code", "keep ", "omitted"];
    dotted && words.iter().any(|word| lower.contains(word)) || lower.contains("existing code") && lower.len() < 60
}

/// Whether `code_edit` leaves code out with marker comments.
pub fn has_markers(code_edit: &str) -> bool {
    code_edit.lines().any(is_marker_line)
}

fn same(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

/// A line that can place a part: long enough and with a word in it, so not `}` or a blank.
fn distinctive(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 4 && trimmed.chars().any(char::is_alphanumeric)
}

fn is_uniform_crlf(text: &str) -> bool {
    text.contains("\r\n") && text.matches('\n').count() == text.matches("\r\n").count()
}

/// Merge `code_edit` into `original` without a model. `Err` says why the place of the edit could not be found.
pub fn merge_code_edit(original: &str, code_edit: &str) -> Result<String, String> {
    let crlf = is_uniform_crlf(original);
    let doc = original.replace("\r\n", "\n");
    let edit = code_edit.replace("\r\n", "\n");
    let trailing_newline = doc.ends_with('\n') || doc.is_empty();
    let merged = if doc.trim().is_empty() {
        strip_markers(&edit)
    } else if has_markers(&edit) {
        merge_parts(&doc, &edit)?
    } else {
        merge_unmarked(&doc, &edit)?
    };
    let mut merged = merged;
    if trailing_newline && !merged.ends_with('\n') {
        merged.push('\n');
    }
    Ok(if crlf { merged.replace('\n', "\r\n") } else { merged })
}

fn strip_markers(edit: &str) -> String {
    edit.lines().filter(|line| !is_marker_line(line)).collect::<Vec<_>>().join("\n")
}

/// An edit without markers: the whole file, one part placed by its context lines, or a fragment of a long line.
fn merge_unmarked(doc: &str, edit: &str) -> Result<String, String> {
    let original: Vec<&str> = doc.split('\n').collect();
    let lines: Vec<&str> = trim_blank_ends(edit.split('\n').collect());
    if lines.is_empty() {
        return Err("code_edit is empty".into());
    }
    if let Ok(merged) = place_parts(&original, &[lines.clone()]) {
        return Ok(merged);
    }
    if lines.len() <= 3 {
        if let Some(merged) = splice_fragment(doc, &lines.join("\n")) {
            return Ok(merged);
        }
    }
    // No line of the edit is in the file: a complete rewrite when it is about as long as the file.
    let content_lines = |list: &[&str]| list.iter().filter(|line| !line.trim().is_empty()).count();
    let joined = lines.join("\n");
    if content_lines(&lines) * 10 >= content_lines(&original) * 8 && joined.len() * 10 >= doc.trim().len() * 6 {
        return Ok(joined);
    }
    Err("could not find where this code goes in the file: include two or three unchanged lines from the file above and below the change".into())
}

fn trim_blank_ends(mut lines: Vec<&str>) -> Vec<&str> {
    while lines.first().is_some_and(|line| line.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    lines
}

/// An edit with markers: the parts between them, each placed after the one before.
fn merge_parts(doc: &str, edit: &str) -> Result<String, String> {
    let original: Vec<&str> = doc.split('\n').collect();
    let mut parts: Vec<Vec<&str>> = vec![Vec::new()];
    for line in edit.split('\n') {
        if is_marker_line(line) {
            parts.push(Vec::new());
        } else {
            parts.last_mut().expect("never empty").push(line);
        }
    }
    let parts: Vec<Vec<&str>> = parts.into_iter().map(trim_blank_ends).filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return Err("code_edit has only `... existing code ...` comments and no code".into());
    }
    let placed = place_parts(&original, &parts);
    if placed.is_err() && parts.len() == 1 && parts[0].len() <= 3 {
        if let Some(merged) = splice_fragment(doc, &parts[0].join("\n")) {
            return Ok(merged);
        }
    }
    placed
}

/// Place each part in `original` after the previous one: its first line that is in the file starts the replaced range,
/// and the end of the range is the place where the part's last lines match the file again. Lines of a part with no
/// match after its last anchor are inserted, never used to delete.
fn place_parts(original: &[&str], parts: &[Vec<&str>]) -> Result<String, String> {
    let mut out: Vec<&str> = Vec::new();
    let mut cursor = 0;
    for (number, part) in parts.iter().enumerate() {
        let Some((mut first, mut head)) = part.iter().enumerate().filter(|(_, line)| distinctive(line)).find_map(|(at, line)| {
            original[cursor..].iter().position(|candidate| same(candidate, line)).map(|offset| (at, cursor + offset))
        }) else {
            return Err(format!(
                "could not find where part {} of the edit goes: none of its lines is in the file. Include unchanged lines from the file around each change",
                number + 1
            ));
        };
        while first > 0 && head > cursor && same(original[head - 1], part[first - 1]) {
            first -= 1;
            head -= 1;
        }
        let mut run = 0;
        while first + run < part.len() && head + run < original.len() && same(part[first + run], original[head + run]) {
            run += 1;
        }
        let end = if first + run == part.len() {
            head + run
        } else {
            tail_end(original, part, first + run, head + run).unwrap_or(head + run)
        };
        out.extend_from_slice(&original[cursor..head]);
        out.extend_from_slice(part);
        cursor = end;
    }
    out.extend_from_slice(&original[cursor..]);
    Ok(out.join("\n"))
}

/// Where the part's changed middle ends in the file: the candidate position of the part's last line whose run of
/// matching lines backwards is longest and whose length is closest to the part's. None when the part's last line is
/// not near; then its unmatched lines are an insertion.
fn tail_end(original: &[&str], part: &[&str], part_from: usize, file_from: usize) -> Option<usize> {
    let last = part.len() - 1;
    let window_end = original.len().min(file_from + TAIL_WINDOW_FACTOR * part.len() + TAIL_WINDOW_SLACK);
    let mut best: Option<(i64, usize)> = None;
    for at in file_from..window_end {
        if !same(original[at], part[last]) {
            continue;
        }
        let mut run = 0;
        let mut found_word = false;
        while last >= part_from + run && at >= file_from + run && same(part[last - run], original[at - run]) {
            found_word |= distinctive(part[last - run]);
            run += 1;
        }
        let replaced = at + 1 - file_from;
        let written = part.len() - part_from;
        // A lone `}` far away is no anchor: without a word in the run, only a range about the part's size counts.
        if !found_word && replaced > written + 2 {
            continue;
        }
        let score = run as i64 * 10 - (replaced as i64 - written as i64).abs();
        if best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, at + 1));
        }
    }
    best.map(|(_, end)| end)
}

/// A short fragment placed by text: the shortest start of it found once in the file, and the shortest end of it found
/// once after that. For minified files, where one line holds everything.
fn splice_fragment(doc: &str, fragment: &str) -> Option<String> {
    let fragment = fragment.trim();
    if fragment.len() < 8 {
        return None;
    }
    let boundaries: Vec<usize> = fragment.char_indices().map(|(at, _)| at).chain(std::iter::once(fragment.len())).collect();
    let prefix_end = boundaries.iter().copied().filter(|&end| end >= 4).find(|&end| doc.matches(&fragment[..end]).count() <= 1)?;
    let prefix = &fragment[..prefix_end];
    let start = doc.find(prefix)?;
    let after = start + prefix.len();
    let suffix_start = boundaries.iter().rev().copied().filter(|&begin| fragment.len() - begin >= 4 && begin >= prefix_end).find(|&begin| doc[after..].matches(&fragment[begin..]).count() <= 1)?;
    let suffix = &fragment[suffix_start..];
    let end = after + doc[after..].find(suffix)? + suffix.len();
    if end - start > fragment.len() * 2 + 200 {
        return None;
    }
    Some(format!("{}{}{}", &doc[..start], fragment, &doc[end..]))
}

/// A model that rewrites a whole file to apply an edit (Cursor's "apply model").
#[async_trait]
pub trait ApplyModel: Send + Sync {
    async fn apply(&self, path: &str, original: &str, instructions: &str, code_edit: &str) -> Result<String, String>;
}

/// The chat model used as the apply model.
pub struct ProviderApply {
    provider: Arc<dyn Provider>,
    model: String,
}

impl ProviderApply {
    pub fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Self { provider, model: model.into() }
    }
}

const APPLY_SYSTEM: &str = "You apply a code edit to a file. The edit shows the code that changes; comments such as `// ... existing code ...` stand for unchanged code that is left out. Reply with the complete updated file in one fenced code block and nothing else. Keep every line the edit does not change exactly as it is.";

#[async_trait]
impl ApplyModel for ProviderApply {
    async fn apply(&self, path: &str, original: &str, instructions: &str, code_edit: &str) -> Result<String, String> {
        if original.chars().count() > APPLY_MODEL_MAX_CHARS {
            return Err(format!("`{path}` is too long to rewrite whole; edit it with search_replace"));
        }
        let user = format!("File `{path}`:\n```\n{original}\n```\n\nInstructions: {instructions}\n\nEdit:\n```\n{code_edit}\n```");
        let request = ChatRequest { messages: vec![Message::text(Role::System, APPLY_SYSTEM), Message::text(Role::User, user)], tools: Vec::new(), model: self.model.clone() };
        let mut stream = self.provider.complete(request).await.map_err(|error| error.to_string())?;
        let mut reply = String::new();
        while let Some(item) = stream.next().await {
            match item.map_err(|error| error.to_string())? {
                ProviderStream::Finished(message) => reply = message.plain_text(),
                ProviderStream::Delta(_) | ProviderStream::ToolsUnsupported => {}
            }
        }
        let rewritten = longest_fenced_block(&reply).unwrap_or_else(|| reply.trim().to_owned());
        if rewritten.trim().is_empty() || has_markers(&rewritten) {
            return Err("the apply model did not return the whole file".into());
        }
        if original.len() > 400 && rewritten.len() * 10 < original.len() * 3 {
            return Err("the apply model returned much less than the file; it was not applied".into());
        }
        let mut rewritten = rewritten;
        if original.ends_with('\n') && !rewritten.ends_with('\n') {
            rewritten.push('\n');
        }
        Ok(if is_uniform_crlf(original) && !rewritten.contains("\r\n") { rewritten.replace('\n', "\r\n") } else { rewritten })
    }
}

/// The body of the longest fenced code block in `text`.
fn longest_fenced_block(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut best: Option<String> = None;
    let mut index = 0;
    while index < lines.len() {
        if lines[index].trim_start().starts_with("```") {
            let close = (index + 1..lines.len()).find(|&at| lines[at].trim() == "```").unwrap_or(lines.len());
            let body = lines[index + 1..close].join("\n");
            if best.as_ref().is_none_or(|current| body.len() > current.len()) {
                best = Some(body);
            }
            index = close + 1;
        } else {
            index += 1;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_in_common_comment_styles() {
        for line in ["// ... existing code ...", "  # ... rest of the file ...", "<!-- ... existing code ... -->", "/* ... unchanged ... */", "...", "{/* ... existing code ... */}"] {
            assert!(is_marker_line(line), "{line}");
        }
        for line in ["let x = [1, 2, ...rest];", "}", "// existing behaviour is kept because the cache is warm", "console.log('...')"] {
            assert!(!is_marker_line(line), "{line}");
        }
    }

    #[test]
    fn a_change_between_markers_replaces_its_lines() {
        let doc = "import a\n\nfunction render() {\n  const title = \"Old\";\n  return title;\n}\n\nfunction other() {\n  return 1;\n}\n";
        let edit = "// ... existing code ...\nfunction render() {\n  const title = \"New\";\n  return title;\n}\n// ... existing code ...";
        assert_eq!(
            merge_code_edit(doc, edit).unwrap(),
            "import a\n\nfunction render() {\n  const title = \"New\";\n  return title;\n}\n\nfunction other() {\n  return 1;\n}\n"
        );
    }

    #[test]
    fn two_parts_each_find_their_place() {
        let doc = "a1\nkeep one\na2\nmiddle\nb1\nkeep two\nb2\n";
        let edit = "// ... existing code ...\nkeep one\nNEW ONE\n// ... existing code ...\nkeep two\nNEW TWO\n// ... existing code ...";
        assert_eq!(merge_code_edit(doc, edit).unwrap(), "a1\nkeep one\nNEW ONE\na2\nmiddle\nb1\nkeep two\nNEW TWO\nb2\n");
    }

    #[test]
    fn lines_after_the_last_anchor_are_inserted_not_used_to_delete() {
        let doc = "fn a() {\n    one();\n}\n\nfn b() {\n    two();\n}\n";
        let edit = "fn a() {\n    one();\n    added();\n// ... existing code ...";
        assert_eq!(merge_code_edit(doc, edit).unwrap(), "fn a() {\n    one();\n    added();\n}\n\nfn b() {\n    two();\n}\n");
    }

    #[test]
    fn the_whole_file_without_markers_replaces_it() {
        let doc = "<html>\n<title>Old</title>\n</html>\n";
        let edit = "<html>\n<title>New</title>\n</html>";
        assert_eq!(merge_code_edit(doc, edit).unwrap(), "<html>\n<title>New</title>\n</html>\n");
    }

    #[test]
    fn a_fragment_of_a_minified_file_is_spliced_in() {
        let doc = "<!doctype html><html><head><meta charset=\"UTF-8\"/><title>City Twin Intelligence</title></head><body></body></html>";
        let merged = merge_code_edit(doc, "<title>Digital Twin</title>").unwrap();
        assert_eq!(merged, "<!doctype html><html><head><meta charset=\"UTF-8\"/><title>Digital Twin</title></head><body></body></html>");
        // The edit qwen2.5-coder wrote: the fragment and a marker.
        assert_eq!(merge_code_edit(doc, "<title>Digital Twin</title>\n// ... existing code ...").unwrap(), merged);
    }

    #[test]
    fn a_part_with_no_line_in_the_file_is_an_error() {
        let doc = "one\ntwo\nthree\nfour\nfive\nsix\n";
        assert!(merge_code_edit(doc, "// ... existing code ...\nnothing like it\n// ... existing code ...").is_err());
    }

    #[test]
    fn crlf_is_kept() {
        let doc = "a line\r\nb line\r\nc line\r\n";
        assert_eq!(merge_code_edit(doc, "a line\nB LINE\nc line").unwrap(), "a line\r\nB LINE\r\nc line\r\n");
    }

    #[test]
    fn a_new_file_drops_the_markers() {
        assert_eq!(merge_code_edit("", "// ... existing code ...\nfn main() {}\n").unwrap(), "fn main() {}\n");
    }

    #[test]
    fn longest_block_is_the_file() {
        assert_eq!(longest_fenced_block("Sure:\n```html\n<a>\n<b>\n```\nand ```x```").as_deref(), Some("<a>\n<b>"));
    }
}
