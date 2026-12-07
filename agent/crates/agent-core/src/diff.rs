//! Small line diff (no external crate, so the overlay never touches `native/Cargo.lock`).
//!
//! Prefix and suffix are trimmed, the middle is solved with an LCS table; a middle too large for the table
//! degrades to "delete all, insert all", which is still a correct (if coarse) diff.

use serde::{Deserialize, Serialize};

/// Largest `old_lines * new_lines` the LCS table is built for.
const MAX_TABLE_CELLS: usize = 4_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStats {
    pub added: usize,
    pub removed: usize,
}

/// One contiguous diff hunk between `before` and `after`, used for per-hunk inspection, Keep Hunk, and Undo Hunk (B4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub index: usize,
    pub header: String,
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub added: usize,
    pub removed: usize,
    pub lines: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect::<Vec<_>>()
}

/// Lines of `text` as a diff sees them: a trailing newline does not add an empty last line.
fn lines_of(text: &str) -> Vec<&str> {
    let mut lines = split_lines(text);
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn diff_ops(old: &[&str], new: &[&str]) -> Vec<Op> {
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len() - prefix && suffix < new.len() - prefix && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix] {
        suffix += 1;
    }

    let mut ops: Vec<Op> = (0..prefix).map(|index| Op::Equal(index, index)).collect();
    let old_mid = &old[prefix..old.len() - suffix];
    let new_mid = &new[prefix..new.len() - suffix];

    if old_mid.is_empty() || new_mid.is_empty() || old_mid.len().saturating_mul(new_mid.len()) > MAX_TABLE_CELLS {
        ops.extend((0..old_mid.len()).map(|index| Op::Delete(prefix + index)));
        ops.extend((0..new_mid.len()).map(|index| Op::Insert(prefix + index)));
    } else {
        let width = new_mid.len() + 1;
        let mut table = vec![0u32; (old_mid.len() + 1) * width];
        for row in (0..old_mid.len()).rev() {
            for column in (0..new_mid.len()).rev() {
                table[row * width + column] = if old_mid[row] == new_mid[column] {
                    table[(row + 1) * width + column + 1] + 1
                } else {
                    table[(row + 1) * width + column].max(table[row * width + column + 1])
                };
            }
        }
        let (mut row, mut column) = (0, 0);
        while row < old_mid.len() && column < new_mid.len() {
            if old_mid[row] == new_mid[column] {
                ops.push(Op::Equal(prefix + row, prefix + column));
                row += 1;
                column += 1;
            } else if table[(row + 1) * width + column] >= table[row * width + column + 1] {
                ops.push(Op::Delete(prefix + row));
                row += 1;
            } else {
                ops.push(Op::Insert(prefix + column));
                column += 1;
            }
        }
        ops.extend((row..old_mid.len()).map(|index| Op::Delete(prefix + index)));
        ops.extend((column..new_mid.len()).map(|index| Op::Insert(prefix + index)));
    }

    for index in 0..suffix {
        ops.push(Op::Equal(old.len() - suffix + index, new.len() - suffix + index));
    }
    ops
}

pub fn diff_stats(before: &str, after: &str) -> DiffStats {
    if before == after {
        return DiffStats::default();
    }
    let (old, new) = (lines_of(before), lines_of(after));
    let mut stats = DiffStats::default();
    for op in diff_ops(&old, &new) {
        match op {
            Op::Insert(_) => stats.added += 1,
            Op::Delete(_) => stats.removed += 1,
            Op::Equal(..) => {}
        }
    }
    stats
}

/// Unified diff of `before` → `after` with `context` lines around each change; empty when equal.
pub fn unified_diff(label: &str, before: &str, after: &str, context: usize) -> String {
    if before == after {
        return String::new();
    }
    let (old, new) = (lines_of(before), lines_of(after));
    let ops = diff_ops(&old, &new);

    let changed: Vec<usize> = ops.iter().enumerate().filter(|(_, op)| !matches!(op, Op::Equal(..))).map(|(index, _)| index).collect();
    let mut output = format!("--- a/{label}\n+++ b/{label}\n");
    let mut cursor = 0;
    while cursor < changed.len() {
        let mut start = changed[cursor].saturating_sub(context);
        let mut end = (changed[cursor] + context + 1).min(ops.len());
        cursor += 1;
        while cursor < changed.len() && changed[cursor].saturating_sub(context) <= end {
            end = (changed[cursor] + context + 1).min(ops.len());
            cursor += 1;
        }
        start = start.min(end);

        let slice = &ops[start..end];
        let old_start = slice.iter().find_map(|op| match op {
            Op::Equal(old_index, _) | Op::Delete(old_index) => Some(*old_index),
            Op::Insert(_) => None,
        });
        let new_start = slice.iter().find_map(|op| match op {
            Op::Equal(_, new_index) | Op::Insert(new_index) => Some(*new_index),
            Op::Delete(_) => None,
        });
        let old_count = slice.iter().filter(|op| !matches!(op, Op::Insert(_))).count();
        let new_count = slice.iter().filter(|op| !matches!(op, Op::Delete(_))).count();
        // A zero-length side points at the line before the hunk, as `diff -u` does.
        let old_from = old_start.map_or(preceding(&ops[..start], true), |index| index + 1);
        let new_from = new_start.map_or(preceding(&ops[..start], false), |index| index + 1);
        output.push_str(&format!("@@ -{old_from},{old_count} +{new_from},{new_count} @@\n"));
        for op in slice {
            match *op {
                Op::Equal(old_index, _) => push_line(&mut output, ' ', old[old_index]),
                Op::Delete(old_index) => push_line(&mut output, '-', old[old_index]),
                Op::Insert(new_index) => push_line(&mut output, '+', new[new_index]),
            }
        }
    }
    output
}

/// Count of old (or new) lines that come before a hunk.
fn preceding(ops: &[Op], old_side: bool) -> usize {
    ops.iter().filter(|op| if old_side { !matches!(op, Op::Insert(_)) } else { !matches!(op, Op::Delete(_)) }).count()
}

fn push_line(output: &mut String, marker: char, line: &str) {
    output.push(marker);
    output.push_str(line);
    output.push('\n');
}

fn hunk_ranges(ops: &[Op], context: usize) -> Vec<(usize, usize)> {
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| !matches!(op, Op::Equal(..)))
        .map(|(index, _)| index)
        .collect();
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while cursor < changed.len() {
        let start = changed[cursor].saturating_sub(context);
        let mut end = (changed[cursor] + context + 1).min(ops.len());
        cursor += 1;
        while cursor < changed.len() && changed[cursor].saturating_sub(context) <= end {
            end = (changed[cursor] + context + 1).min(ops.len());
            cursor += 1;
        }
        ranges.push((start.min(end), end));
    }
    ranges
}

/// Structured list of unified diff hunks between `before` and `after`.
pub fn diff_hunks(before: &str, after: &str, context: usize) -> Vec<DiffHunk> {
    if before == after {
        return Vec::new();
    }
    let (old, new) = (lines_of(before), lines_of(after));
    let ops = diff_ops(&old, &new);
    let ranges = hunk_ranges(&ops, context);
    ranges
        .into_iter()
        .enumerate()
        .map(|(index, (start, end))| {
            let slice = &ops[start..end];
            let old_start = slice.iter().find_map(|op| match op {
                Op::Equal(old_idx, _) | Op::Delete(old_idx) => Some(*old_idx),
                Op::Insert(_) => None,
            });
            let new_start = slice.iter().find_map(|op| match op {
                Op::Equal(_, new_idx) | Op::Insert(new_idx) => Some(*new_idx),
                Op::Delete(_) => None,
            });
            let old_count = slice.iter().filter(|op| !matches!(op, Op::Insert(_))).count();
            let new_count = slice.iter().filter(|op| !matches!(op, Op::Delete(_))).count();
            let old_from = old_start.map_or(preceding(&ops[..start], true), |i| i + 1);
            let new_from = new_start.map_or(preceding(&ops[..start], false), |i| i + 1);
            let header = format!("@@ -{old_from},{old_count} +{new_from},{new_count} @@");
            let mut added = 0;
            let mut removed = 0;
            let mut lines = Vec::with_capacity(slice.len());
            for op in slice {
                match *op {
                    Op::Equal(old_idx, _) => lines.push(format!(" {}", old[old_idx])),
                    Op::Delete(old_idx) => {
                        removed += 1;
                        lines.push(format!("-{}", old[old_idx]));
                    }
                    Op::Insert(new_idx) => {
                        added += 1;
                        lines.push(format!("+{}", new[new_idx]));
                    }
                }
            }
            DiffHunk {
                index,
                header,
                old_start: old_from,
                old_count,
                new_start: new_from,
                new_count,
                added,
                removed,
                lines,
            }
        })
        .collect()
}

/// Reconstructs text by applying ONLY `target_hunk` onto `before` (if `accept == true`)
/// or reverting ONLY `target_hunk` from `after` back to `before` (if `accept == false`).
pub fn select_hunk_text(before: &str, after: &str, context: usize, target_hunk: usize, accept: bool) -> Option<String> {
    if before == after {
        return None;
    }
    let (old, new) = (lines_of(before), lines_of(after));
    let ops = diff_ops(&old, &new);
    let ranges = hunk_ranges(&ops, context);
    if target_hunk >= ranges.len() {
        return None;
    }
    let (h_start, h_end) = ranges[target_hunk];
    let mut out_lines: Vec<&str> = Vec::new();
    for (op_idx, op) in ops.iter().enumerate() {
        let in_target = op_idx >= h_start && op_idx < h_end;
        let take_new = if accept { in_target } else { !in_target };
        match *op {
            Op::Equal(old_idx, _) => out_lines.push(old[old_idx]),
            Op::Delete(old_idx) => {
                if !take_new {
                    out_lines.push(old[old_idx]);
                }
            }
            Op::Insert(new_idx) => {
                if take_new {
                    out_lines.push(new[new_idx]);
                }
            }
        }
    }
    let reference = if accept {
        if !after.is_empty() { after } else { before }
    } else if !before.is_empty() {
        before
    } else {
        after
    };
    let eol = if reference.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing = reference.ends_with('\n') || reference.is_empty();
    if out_lines.is_empty() {
        return Some(String::new());
    }
    let mut joined = out_lines.join(eol);
    if trailing {
        joined.push_str(eol);
    }
    Some(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_text_has_no_diff() {
        assert_eq!(diff_stats("a\nb\n", "a\nb\n"), DiffStats::default());
        assert!(unified_diff("f", "a\n", "a\n", 3).is_empty());
    }

    #[test]
    fn counts_replaced_added_and_removed_lines() {
        assert_eq!(diff_stats("a\nb\nc\n", "a\nB\nc\nd\n"), DiffStats { added: 2, removed: 1 });
        assert_eq!(diff_stats("", "x\ny\n"), DiffStats { added: 2, removed: 0 });
        assert_eq!(diff_stats("x\ny\n", ""), DiffStats { added: 0, removed: 2 });
    }

    #[test]
    fn crlf_and_lf_files_diff_by_line_content() {
        assert_eq!(diff_stats("a\r\nb\r\n", "a\r\nc\r\n"), DiffStats { added: 1, removed: 1 });
    }

    #[test]
    fn unified_diff_marks_changes_with_context() {
        let before = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let after = "1\n2\n3\n4\nfive\n6\n7\n8\n9\n10\n";
        let diff = unified_diff("src/a.txt", before, after, 2);
        assert!(diff.starts_with("--- a/src/a.txt\n+++ b/src/a.txt\n"), "{diff}");
        assert!(diff.contains("@@ -3,5 +3,5 @@\n"), "{diff}");
        assert!(diff.contains("\n-5\n+five\n"), "{diff}");
        assert!(!diff.contains("\n 1\n"), "context is limited: {diff}");
    }

    #[test]
    fn distant_changes_make_separate_hunks() {
        let before: String = (1..=30).map(|n| format!("{n}\n")).collect();
        let after = before.replace("\n2\n", "\ntwo\n").replace("\n28\n", "\ntwenty-eight\n");
        let diff = unified_diff("f", &before, &after, 1);
        assert_eq!(diff.matches("@@").count() / 2, 2, "{diff}");
    }

    #[test]
    fn new_file_diff_is_all_additions() {
        let diff = unified_diff("new.txt", "", "a\nb\n", 3);
        assert!(diff.contains("@@ -0,0 +1,2 @@\n+a\n+b\n"), "{diff}");
    }

    #[test]
    fn per_hunk_accept_and_revert_isolate_individual_hunks() {
        let before: String = (1..=20).map(|n| format!("line {n}\n")).collect();
        let after = before
            .replace("line 2\n", "LINE TWO\n")
            .replace("line 19\n", "LINE NINETEEN\n");
        let hunks = diff_hunks(&before, &after, 1);
        assert_eq!(hunks.len(), 2);

        // Accept only hunk 0 into baseline: hunk 0 becomes LINE TWO, hunk 1 stays line 19.
        let baseline_after_accept = select_hunk_text(&before, &after, 1, 0, true).unwrap();
        assert!(baseline_after_accept.contains("LINE TWO\n"));
        assert!(baseline_after_accept.contains("line 19\n"));

        // Revert only hunk 0 from `after`: hunk 0 goes back to line 2, hunk 1 keeps LINE NINETEEN!
        let disk_after_revert = select_hunk_text(&before, &after, 1, 0, false).unwrap();
        assert!(disk_after_revert.contains("line 2\n"));
        assert!(disk_after_revert.contains("LINE NINETEEN\n"));
    }
}
