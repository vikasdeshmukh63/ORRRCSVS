//! Shared by the file-writing tools: path safety, UTF-8 reads, CRLF-aware writes, checkpoint and change recording.

use std::path::{Component, Path, PathBuf};

use tokio::fs;

use super::{ToolContext, ToolError};
use crate::changes::ChangeSummary;
use crate::diff::{diff_stats, unified_diff};
use crate::loop_::AgentEvent;

/// A path the tool may write: inside the workspace and not blocked by the protected-path policy.
pub(super) struct WriteTarget {
    pub full: PathBuf,
    /// Workspace-relative, `/`-separated.
    pub rel: String,
    /// Protected-prefix warning to pass on to the model.
    pub warning: Option<String>,
}

/// Collapse `.` and `..` without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve `raw` against the workspace, refusing anything that ends up outside it (`..`, absolute paths,
/// symlinks). Nothing is created here, so a refused path leaves no trace on disk.
pub(super) fn resolve_write_target(cx: &ToolContext, raw: &str) -> Result<WriteTarget, ToolError> {
    if raw.trim().is_empty() {
        return Err(ToolError::Message("path is empty".into()));
    }
    let root = cx.workspace_root.canonicalize().unwrap_or_else(|_| cx.workspace_root.clone());
    let wanted = normalize(&cx.resolve(Path::new(raw)));
    let mut ancestor = wanted.as_path();
    while !ancestor.exists() {
        ancestor = ancestor.parent().ok_or_else(|| ToolError::Message(format!("path `{raw}` is outside the workspace")))?;
    }
    let canonical = ancestor.canonicalize()?;
    let tail = wanted.strip_prefix(ancestor).unwrap_or(Path::new(""));
    // `join("")` would add a trailing separator, which is not a valid file name.
    let full = if tail.as_os_str().is_empty() { canonical } else { canonical.join(tail) };
    let relative = full.strip_prefix(&root).map_err(|_| ToolError::Message(format!("path `{raw}` is outside the workspace")))?;
    if relative.as_os_str().is_empty() {
        return Err(ToolError::Message("path is the workspace root".into()));
    }
    let rel = relative.display().to_string().replace('\\', "/");
    let warning = cx.path_policy.check_write(relative).map_err(ToolError::Message)?;
    Ok(WriteTarget { full, rel, warning })
}

/// Current text of a file: `None` when it does not exist, an error when it is not UTF-8 text.
pub(super) async fn read_text(path: &Path, shown: &str) -> Result<Option<String>, ToolError> {
    match fs::read(path).await {
        Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(|_| ToolError::Message(format!("`{shown}` is not valid UTF-8 text"))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// True when every line break of `text` is `\r\n`.
pub(super) fn is_uniform_crlf(text: &str) -> bool {
    text.contains("\r\n") && text.matches('\n').count() == text.matches("\r\n").count()
}

/// Write `after` over `target`, recording the change. `before` is the text read just before.
pub(super) async fn commit(cx: &ToolContext, target: &WriteTarget, before: Option<String>, after: Option<String>, label: &str) -> Result<Option<ChangeSummary>, ToolError> {
    if cx.auto_checkpoint && before.is_some() {
        let store = crate::checkpoint::CheckpointStore::in_workspace(&cx.workspace_root);
        // A checkpoint is a convenience on top of the tracker: failing to take one never blocks the edit.
        let _ = store.create(format!("before {label} {}", target.rel), std::slice::from_ref(&target.rel)).await;
    }
    match &after {
        Some(text) => {
            if let Some(parent) = target.full.parent() {
                fs::create_dir_all(parent).await?;
            }
            fs::write(&target.full, text.as_bytes()).await?;
        }
        None => fs::remove_file(&target.full).await?,
    }
    // The event describes this one edit; the tracker's summary is the file's net change since the run began.
    let edit_diff = unified_diff(&target.rel, before.as_deref().unwrap_or(""), after.as_deref().unwrap_or(""), 3);
    let edit_stats = diff_stats(before.as_deref().unwrap_or(""), after.as_deref().unwrap_or(""));
    let kind = match (&before, &after) {
        (None, _) => crate::changes::ChangeKind::Created,
        (_, None) => crate::changes::ChangeKind::Deleted,
        _ => crate::changes::ChangeKind::Modified,
    };
    let summary = cx.changes.record(&target.rel, before, after);
    if let Some(events) = &cx.events {
        if !edit_diff.is_empty() {
            let _ = events.send(AgentEvent::FileChanged { path: target.rel.clone(), kind, added: edit_stats.added, removed: edit_stats.removed, diff: edit_diff });
        }
    }
    Ok(summary)
}

/// `+a -r` for a tool result.
pub(super) fn stats_text(summary: &Option<ChangeSummary>) -> String {
    summary.as_ref().map_or_else(|| "no net change".to_owned(), |summary| format!("+{} -{}", summary.added, summary.removed))
}

pub(super) fn with_warning(mut message: String, target: &WriteTarget) -> String {
    if let Some(warning) = &target.warning {
        message.push_str("\nwarning: ");
        message.push_str(warning);
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::AgentMode;

    fn workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agent-fsutil-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "x").unwrap();
        dir
    }

    #[test]
    fn resolves_an_existing_file_without_a_trailing_separator() {
        let dir = workspace("existing");
        let cx = ToolContext::new(&dir, AgentMode::Agent);
        let target = resolve_write_target(&cx, "src/a.rs").unwrap();
        assert_eq!(target.rel, "src/a.rs");
        assert!(target.full.is_file(), "{}", target.full.display());
    }

    #[test]
    fn resolves_a_new_file_in_a_new_folder_and_creates_nothing() {
        let dir = workspace("new");
        let cx = ToolContext::new(&dir, AgentMode::Agent);
        let target = resolve_write_target(&cx, "deep/er/b.rs").unwrap();
        assert_eq!(target.rel, "deep/er/b.rs");
        assert!(!dir.join("deep").exists());
    }

    #[test]
    fn refuses_paths_that_leave_the_workspace() {
        let dir = workspace("escape");
        let cx = ToolContext::new(&dir, AgentMode::Agent);
        for raw in ["../outside.txt", "src/../../outside.txt", ""] {
            assert!(resolve_write_target(&cx, raw).is_err(), "{raw}");
        }
        let outside = std::env::temp_dir().join("agent-fsutil-outside.txt");
        assert!(resolve_write_target(&cx, &outside.display().to_string()).is_err());
    }

    #[test]
    fn protected_prefixes_warn_by_default() {
        let dir = workspace("protected");
        std::fs::create_dir_all(dir.join("native")).unwrap();
        let cx = ToolContext::new(&dir, AgentMode::Agent);
        let target = resolve_write_target(&cx, "native/x.rs").unwrap();
        assert!(target.warning.is_some());
    }
}
