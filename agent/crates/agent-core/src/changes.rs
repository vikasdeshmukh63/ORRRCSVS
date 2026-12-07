//! Change tracking (A7): every file the agent writes is recorded with its original and current text,
//! so the IDE can show a diff, keep the change, or undo it without git.
//!
//! The tracker is a cheap `Clone` handle (shared state behind a mutex). The loop's tools record into it;
//! the UI holds another handle and lists, diffs, keeps and undoes.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::diff::{DiffHunk, DiffStats, diff_hunks, diff_stats, select_hunk_text, unified_diff};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Created,
    Modified,
    Deleted,
}

impl ChangeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
        }
    }
}

/// One row of the "changes" list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeSummary {
    /// Workspace-relative, `/`-separated.
    pub path: String,
    pub kind: ChangeKind,
    pub added: usize,
    pub removed: usize,
}

#[derive(Clone, Debug)]
struct Entry {
    /// Text before the agent's first edit (`None`: the file did not exist).
    before: Option<String>,
    /// Text after its latest edit (`None`: the agent deleted it).
    after: Option<String>,
}

impl Entry {
    fn kind(&self) -> ChangeKind {
        match (&self.before, &self.after) {
            (None, _) => ChangeKind::Created,
            (_, None) => ChangeKind::Deleted,
            _ => ChangeKind::Modified,
        }
    }

    fn stats(&self) -> DiffStats {
        diff_stats(self.before.as_deref().unwrap_or(""), self.after.as_deref().unwrap_or(""))
    }

    fn summary(&self, path: &str) -> ChangeSummary {
        let stats = self.stats();
        ChangeSummary { path: path.to_owned(), kind: self.kind(), added: stats.added, removed: stats.removed }
    }
}

#[derive(Clone, Default)]
pub struct ChangeTracker {
    inner: Arc<Mutex<BTreeMap<String, Entry>>>,
}

impl std::fmt::Debug for ChangeTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChangeTracker").field("files", &self.lock().len()).finish()
    }
}

impl ChangeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Entry>> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Record one write. `before` is the disk text just before the write, `after` the text written
    /// (`None` for a delete). The earliest `before` of a pending file is kept, so the diff is cumulative.
    /// Returns the file's summary, or `None` when the net change is nothing (the edit was reverted by a later one).
    pub fn record(&self, path: &str, before: Option<String>, after: Option<String>) -> Option<ChangeSummary> {
        let path = path.replace('\\', "/");
        let mut files = self.lock();
        let original = files.get(&path).map_or(before, |entry| entry.before.clone());
        let entry = Entry { before: original, after };
        if entry.before == entry.after {
            files.remove(&path);
            return None;
        }
        let summary = entry.summary(&path);
        files.insert(path, entry);
        Some(summary)
    }

    pub fn list(&self) -> Vec<ChangeSummary> {
        self.lock().iter().map(|(path, entry)| entry.summary(path)).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Unified diff of the file's original text against its current text.
    pub fn diff(&self, path: &str) -> Option<String> {
        let files = self.lock();
        let entry = files.get(&path.replace('\\', "/"))?;
        Some(unified_diff(path, entry.before.as_deref().unwrap_or(""), entry.after.as_deref().unwrap_or(""), 3))
    }

    /// Raw `(before, after)` text snapshot for opening VSRustium's native `DiffEditor` / `MultiDiffEditor`.
    pub fn snapshot(&self, path: &str) -> Option<(Option<String>, Option<String>)> {
        let files = self.lock();
        let entry = files.get(&path.replace('\\', "/"))?;
        Some((entry.before.clone(), entry.after.clone()))
    }

    /// Structured diff hunks (`context = 3`) for per-hunk UI review (`B4`).
    pub fn hunks(&self, path: &str) -> Vec<DiffHunk> {
        let files = self.lock();
        let Some(entry) = files.get(&path.replace('\\', "/")) else {
            return Vec::new();
        };
        diff_hunks(entry.before.as_deref().unwrap_or(""), entry.after.as_deref().unwrap_or(""), 3)
    }

    /// Accept a single hunk (`hunk_index`) by advancing `before` to include that hunk's edits.
    /// Returns `Ok(None)` when accepting this hunk leaves zero remaining unaccepted hunks for `path`.
    pub fn accept_hunk(&self, path: &str, hunk_index: usize) -> Result<Option<ChangeSummary>, String> {
        let key = path.replace('\\', "/");
        let mut files = self.lock();
        let entry = files.get_mut(&key).ok_or_else(|| format!("`{key}` has no pending agent change"))?;
        let before_str = entry.before.as_deref().unwrap_or("");
        let after_str = entry.after.as_deref().unwrap_or("");
        let next_before = select_hunk_text(before_str, after_str, 3, hunk_index, true)
            .ok_or_else(|| format!("hunk #{hunk_index} out of range for `{key}`"))?;
        entry.before = if next_before.is_empty() && entry.before.is_none() && entry.after.is_none() {
            None
        } else {
            Some(next_before)
        };
        if entry.before.as_deref().unwrap_or("") == entry.after.as_deref().unwrap_or("") {
            files.remove(&key);
            Ok(None)
        } else {
            Ok(Some(entry.summary(&key)))
        }
    }

    /// Revert a single hunk (`hunk_index`) on disk and in `after` while preserving all other hunks in `path`.
    pub fn revert_hunk(&self, workspace_root: &Path, path: &str, hunk_index: usize) -> Result<Option<ChangeSummary>, String> {
        let key = path.replace('\\', "/");
        let mut files = self.lock();
        let entry = files.get(&key).cloned().ok_or_else(|| format!("`{key}` has no pending agent change"))?;
        let target = workspace_root.join(&key);
        let current = read_if_exists(&target)?;
        if current != entry.after {
            return Err(format!("`{key}` was edited outside the agent; undo hunk refused to avoid losing edits"));
        }
        let before_str = entry.before.as_deref().unwrap_or("");
        let after_str = entry.after.as_deref().unwrap_or("");
        let next_after = select_hunk_text(before_str, after_str, 3, hunk_index, false)
            .ok_or_else(|| format!("hunk #{hunk_index} out of range for `{key}`"))?;

        if next_after.is_empty() && entry.before.is_none() {
            let _ = std::fs::remove_file(&target);
            files.remove(&key);
            return Ok(None);
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
        }
        std::fs::write(&target, &next_after).map_err(|e| format!("cannot write `{key}`: {e}"))?;

        if next_after == before_str {
            files.remove(&key);
            Ok(None)
        } else {
            let updated = Entry { before: entry.before, after: Some(next_after) };
            let summary = updated.summary(&key);
            files.insert(key, updated);
            Ok(Some(summary))
        }
    }

    /// Accept the change: the file leaves the list and later edits diff from its current text.
    pub fn keep(&self, path: &str) -> bool {
        self.lock().remove(&path.replace('\\', "/")).is_some()
    }

    pub fn keep_all(&self) {
        self.lock().clear();
    }

    /// Put the file back as it was before the agent touched it.
    ///
    /// Refuses when the file no longer holds what the agent wrote (someone edited it since) unless `force`.
    pub fn undo(&self, workspace_root: &Path, path: &str, force: bool) -> Result<ChangeSummary, String> {
        let key = path.replace('\\', "/");
        let entry = self.lock().get(&key).cloned().ok_or_else(|| format!("`{key}` has no pending agent change"))?;
        let target = workspace_root.join(&key);
        if !force {
            let current = read_if_exists(&target)?;
            if current != entry.after {
                return Err(format!("`{key}` was edited after the agent changed it; undo would discard those edits"));
            }
        }
        match &entry.before {
            Some(text) => {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| format!("cannot create `{}`: {error}", parent.display()))?;
                }
                std::fs::write(&target, text).map_err(|error| format!("cannot restore `{key}`: {error}"))?;
            }
            None => match std::fs::remove_file(&target) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("cannot remove `{key}`: {error}")),
            },
        }
        let summary = entry.summary(&key);
        self.lock().remove(&key);
        Ok(summary)
    }

    /// Undo every pending change; returns what was undone and the failures.
    pub fn undo_all(&self, workspace_root: &Path, force: bool) -> (Vec<ChangeSummary>, Vec<String>) {
        let paths: Vec<String> = self.lock().keys().cloned().collect();
        let (mut undone, mut failed) = (Vec::new(), Vec::new());
        for path in paths {
            match self.undo(workspace_root, &path, force) {
                Ok(summary) => undone.push(summary),
                Err(message) => failed.push(message),
            }
        }
        (undone, failed)
    }
}

fn read_if_exists(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot read `{}`: {error}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("agent-changes-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn keeps_the_first_before_across_edits() {
        let tracker = ChangeTracker::new();
        tracker.record("a.txt", Some("one\n".into()), Some("two\n".into()));
        let summary = tracker.record("a.txt", Some("two\n".into()), Some("three\n".into())).unwrap();
        assert_eq!((summary.kind, summary.added, summary.removed), (ChangeKind::Modified, 1, 1));
        let diff = tracker.diff("a.txt").unwrap();
        assert!(diff.contains("-one") && diff.contains("+three") && !diff.contains("two"), "{diff}");
    }

    #[test]
    fn an_edit_reverted_by_a_later_one_leaves_no_change() {
        let tracker = ChangeTracker::new();
        tracker.record("a.txt", Some("one".into()), Some("two".into()));
        assert!(tracker.record("a.txt", Some("two".into()), Some("one".into())).is_none());
        assert!(tracker.is_empty());
    }

    #[test]
    fn kinds_follow_before_and_after() {
        let tracker = ChangeTracker::new();
        assert_eq!(tracker.record("new.txt", None, Some("x\n".into())).unwrap().kind, ChangeKind::Created);
        assert_eq!(tracker.record("gone.txt", Some("x\n".into()), None).unwrap().kind, ChangeKind::Deleted);
        assert_eq!(tracker.list().len(), 2);
    }

    #[test]
    fn undo_restores_a_modified_file_and_removes_a_created_one() {
        let dir = temp("undo");
        std::fs::write(dir.join("a.txt"), "after").unwrap();
        std::fs::write(dir.join("new.txt"), "fresh").unwrap();
        let tracker = ChangeTracker::new();
        tracker.record("a.txt", Some("before".into()), Some("after".into()));
        tracker.record("new.txt", None, Some("fresh".into()));

        tracker.undo(&dir, "a.txt", false).unwrap();
        tracker.undo(&dir, "new.txt", false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "before");
        assert!(!dir.join("new.txt").exists());
        assert!(tracker.is_empty());
    }

    #[test]
    fn undo_refuses_when_the_file_was_edited_since() {
        let dir = temp("conflict");
        std::fs::write(dir.join("a.txt"), "user edit").unwrap();
        let tracker = ChangeTracker::new();
        tracker.record("a.txt", Some("before".into()), Some("after".into()));

        assert!(tracker.undo(&dir, "a.txt", false).unwrap_err().contains("edited after"));
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "user edit");
        tracker.undo(&dir, "a.txt", true).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "before");
    }

    #[test]
    fn undo_brings_back_a_deleted_file() {
        let dir = temp("deleted");
        let tracker = ChangeTracker::new();
        tracker.record("gone.txt", Some("content".into()), None);
        tracker.undo(&dir, "gone.txt", false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("gone.txt")).unwrap(), "content");
    }

    #[test]
    fn keep_drops_the_entry_without_touching_disk() {
        let tracker = ChangeTracker::new();
        tracker.record("a.txt", Some("one".into()), Some("two".into()));
        assert!(tracker.keep("a.txt"));
        assert!(!tracker.keep("a.txt"));
        assert!(tracker.is_empty());
    }
}
