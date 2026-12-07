//! Soft-fork path hygiene (C3): warn/block edits under upstream-owned trees.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectedAction {
    /// Allow the write but surface a warning in the tool result.
    #[default]
    Warn,
    /// Refuse the write.
    Block,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PathPolicy {
    /// Path prefixes relative to the workspace root (forward-slash style).
    pub protected_prefixes: Vec<String>,
    pub on_write: ProtectedAction,
}

impl Default for PathPolicy {
    fn default() -> Self {
        Self {
            protected_prefixes: vec![
                "native/".into(),
                "port/".into(),
                "upstream/".into(),
                ".git/".into(),
            ],
            on_write: ProtectedAction::Warn,
        }
    }
}

impl PathPolicy {
    pub fn orrcsvs_default() -> Self {
        Self::default()
    }

    /// Relative path from workspace root using `/` separators, or `None` if outside.
    pub fn relative_to(&self, workspace_root: &Path, absolute: &Path) -> Option<PathBuf> {
        let root = workspace_root.canonicalize().unwrap_or_else(|_| workspace_root.to_path_buf());
        let full = absolute.canonicalize().unwrap_or_else(|_| absolute.to_path_buf());
        full.strip_prefix(&root).ok().map(Path::to_path_buf)
    }

    pub fn is_protected(&self, relative: &Path) -> bool {
        let normalized = normalize_relative(relative);
        self.protected_prefixes.iter().any(|prefix| {
            let p = prefix.trim_start_matches("./");
            normalized == p.trim_end_matches('/') || normalized.starts_with(p)
        })
    }

    /// Returns `Ok(Some(warning))`, `Ok(None)`, or `Err(message)` when blocked.
    pub fn check_write(&self, relative: &Path) -> Result<Option<String>, String> {
        if !self.is_protected(relative) {
            return Ok(None);
        }
        let path = relative.display().to_string().replace('\\', "/");
        let message = format!(
            "path `{path}` is under a soft-fork protected prefix (prefer `agent/` overlay; see AGENTS.overlay.md)"
        );
        match self.on_write {
            ProtectedAction::Warn => Ok(Some(message)),
            ProtectedAction::Block => Err(message),
        }
    }
}

fn normalize_relative(path: &Path) -> String {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    let joined = parts.join("/");
    if path.as_os_str().to_string_lossy().ends_with(['/', '\\']) && !joined.is_empty() {
        format!("{joined}/")
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_native_and_allows_agent() {
        let policy = PathPolicy::default();
        assert!(policy.is_protected(Path::new("native/crates/app/src/lib.rs")));
        assert!(policy.is_protected(Path::new("port/ledger.md")));
        assert!(policy.is_protected(Path::new("upstream/src/vs/code.ts")));
        assert!(!policy.is_protected(Path::new("agent/crates/agent-core/src/lib.rs")));
        assert!(!policy.is_protected(Path::new("README.md")));
    }

    #[test]
    fn block_mode_errors() {
        let mut policy = PathPolicy::default();
        policy.on_write = ProtectedAction::Block;
        assert!(policy.check_write(Path::new("port/notes.md")).is_err());
    }
}
