//! Checkpoints (B5): snapshot workspace files before an agent wave; restore later.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use tokio::fs;
use uuid::Uuid;

use crate::error::{AgentError, AgentResult};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CheckpointId(Uuid);

impl CheckpointId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for CheckpointId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for CheckpointId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for CheckpointId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(Uuid::parse_str(s)?))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckpointMeta {
    pub id: CheckpointId,
    pub label: String,
    pub created_unix_ms: u128,
    pub files: Vec<String>,
    /// Git HEAD commit SHA when this checkpoint was recorded (if in a Git repository).
    #[serde(default)]
    pub git_head: Option<String>,
    /// Git branch name when recorded.
    #[serde(default)]
    pub git_branch: Option<String>,
    /// Optional FNV-1a 64-bit hashes of each file's contents after the agent wave finished,
    /// used by `restore_checked` to detect manual user edits made after the wave.
    #[serde(default)]
    pub post_hashes: BTreeMap<String, Option<u64>>,
}

#[derive(Clone, Debug)]
pub struct CheckpointStore {
    root: PathBuf,
}

impl CheckpointStore {
    /// Store under `<workspace>/.orca/checkpoints`.
    pub fn in_workspace(workspace_root: impl Into<PathBuf>) -> Self {
        Self { root: workspace_root.into().join(".orca").join("checkpoints") }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Snapshot the given relative paths (reads current disk contents). Missing files are recorded as absent.
    pub async fn create(&self, label: impl Into<String>, relative_paths: &[String]) -> AgentResult<CheckpointMeta> {
        let id = CheckpointId::new();
        let dir = self.root.join(id.to_string());
        fs::create_dir_all(&dir).await?;

        let mut files = Vec::new();
        let mut index: BTreeMap<String, Option<String>> = BTreeMap::new();
        for rel in relative_paths {
            let rel = rel.replace('\\', "/");
            let path = self.workspace_from_store().join(&rel);
            let contents = match fs::read_to_string(&path).await {
                Ok(text) => Some(text),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            index.insert(rel.clone(), contents);
            files.push(rel);
        }

        let workspace = self.workspace_from_store();
        let (git_head, git_branch) = git_head_and_branch(&workspace);
        let meta = CheckpointMeta {
            id,
            label: label.into(),
            created_unix_ms: now_ms(),
            files: files.clone(),
            git_head,
            git_branch,
            post_hashes: BTreeMap::new(),
        };
        fs::write(dir.join("meta.json"), serde_json::to_vec_pretty(&meta).map_err(|e| AgentError::Other(e.into()))?).await?;
        fs::write(dir.join("files.json"), serde_json::to_vec_pretty(&index).map_err(|e| AgentError::Other(e.into()))?).await?;
        Ok(meta)
    }

    /// Creates a new wave checkpoint (when `wave_id` is `None`) or appends `relative_path`'s pre-edit disk snapshot
    /// into the existing `wave_id` checkpoint if `relative_path` was not already captured in this wave.
    pub fn record_wave_before_sync(
        &self,
        wave_id: Option<CheckpointId>,
        label: &str,
        relative_path: &str,
    ) -> Option<CheckpointId> {
        let rel = relative_path.replace('\\', "/");
        let workspace = self.workspace_from_store();
        let disk_before = std::fs::read_to_string(workspace.join(&rel)).ok();

        let id = wave_id.unwrap_or_else(CheckpointId::new);
        let dir = self.root.join(id.to_string());
        if std::fs::create_dir_all(&dir).is_err() {
            return None;
        }
        let meta_path = dir.join("meta.json");
        let files_path = dir.join("files.json");

        let mut index: BTreeMap<String, Option<String>> = std::fs::read(&files_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if index.contains_key(&rel) {
            return Some(id);
        }
        index.insert(rel.clone(), disk_before);

        let mut meta: CheckpointMeta = std::fs::read(&meta_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| {
                let (git_head, git_branch) = git_head_and_branch(&workspace);
                CheckpointMeta {
                    id,
                    label: label.to_owned(),
                    created_unix_ms: now_ms(),
                    files: Vec::new(),
                    git_head,
                    git_branch,
                    post_hashes: BTreeMap::new(),
                }
            });
        if !meta.files.contains(&rel) {
            meta.files.push(rel);
        }
        if let Ok(meta_bytes) = serde_json::to_vec_pretty(&meta) {
            let _ = std::fs::write(&meta_path, meta_bytes);
        }
        if let Ok(files_bytes) = serde_json::to_vec_pretty(&index) {
            let _ = std::fs::write(&files_path, files_bytes);
        }
        Some(id)
    }

    /// Seals a wave checkpoint at the end of a turn by recording the post-wave FNV-1a hash of each touched file.
    pub fn seal_wave_sync(&self, id: &CheckpointId) {
        let dir = self.root.join(id.to_string());
        let meta_path = dir.join("meta.json");
        let Ok(bytes) = std::fs::read(&meta_path) else { return };
        let Ok(mut meta) = serde_json::from_slice::<CheckpointMeta>(&bytes) else { return };
        let workspace = self.workspace_from_store();
        for rel in &meta.files {
            let hash = std::fs::read_to_string(workspace.join(rel))
                .ok()
                .map(|s| fnv1a_64(s.as_bytes()));
            meta.post_hashes.insert(rel.clone(), hash);
        }
        if let Ok(out) = serde_json::to_vec_pretty(&meta) {
            let _ = std::fs::write(&meta_path, out);
        }
    }

    /// Restore every file recorded in the checkpoint, checking first for manual user edits since the wave unless `force` is true.
    pub async fn restore_checked(&self, id: &CheckpointId, force: bool) -> AgentResult<CheckpointMeta> {
        let dir = self.root.join(id.to_string());
        let meta: CheckpointMeta =
            serde_json::from_slice(&fs::read(dir.join("meta.json")).await?).map_err(|e| AgentError::Other(e.into()))?;
        if !force && !meta.post_hashes.is_empty() {
            let workspace = self.workspace_from_store();
            let mut dirty = Vec::new();
            for (rel, expected) in &meta.post_hashes {
                let actual = fs::read_to_string(workspace.join(rel))
                    .await
                    .ok()
                    .map(|s| fnv1a_64(s.as_bytes()));
                if &actual != expected {
                    dirty.push(rel.clone());
                }
            }
            if !dirty.is_empty() {
                return Err(AgentError::Provider(format!(
                    "Refusing to overwrite {} file(s) modified after checkpoint ({}) — pass force to override",
                    dirty.len(),
                    dirty.join(", ")
                )));
            }
        }
        self.restore(id).await
    }

    /// Restore every file recorded in the checkpoint (deletes paths that were absent).
    pub async fn restore(&self, id: &CheckpointId) -> AgentResult<CheckpointMeta> {
        let dir = self.root.join(id.to_string());
        let meta: CheckpointMeta = serde_json::from_slice(&fs::read(dir.join("meta.json")).await?).map_err(|e| AgentError::Other(e.into()))?;
        let index: BTreeMap<String, Option<String>> =
            serde_json::from_slice(&fs::read(dir.join("files.json")).await?).map_err(|e| AgentError::Other(e.into()))?;
        let workspace = self.workspace_from_store();
        for (rel, contents) in index {
            let path = workspace.join(&rel);
            match contents {
                Some(text) => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent).await?;
                    }
                    fs::write(&path, text).await?;
                }
                None => {
                    let _ = fs::remove_file(&path).await;
                }
            }
        }
        Ok(meta)
    }

    pub async fn list(&self) -> AgentResult<Vec<CheckpointMeta>> {
        let mut metas = Vec::new();
        if !self.root.is_dir() {
            return Ok(metas);
        }
        let mut entries = fs::read_dir(&self.root).await?;
        while let Some(entry) = entries.next_entry().await? {
            let meta_path = entry.path().join("meta.json");
            if !meta_path.is_file() {
                continue;
            }
            if let Ok(bytes) = fs::read(meta_path).await {
                if let Ok(meta) = serde_json::from_slice::<CheckpointMeta>(&bytes) {
                    metas.push(meta);
                }
            }
        }
        metas.sort_by_key(|meta| std::cmp::Reverse(meta.created_unix_ms));
        Ok(metas)
    }

    fn workspace_from_store(&self) -> PathBuf {
        // `.orca/checkpoints` → workspace root
        self.root
            .parent()
            .and_then(|orca| orca.parent())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn git_head_and_branch(workspace: &Path) -> (Option<String>, Option<String>) {
    let run_git = |args: &[&str]| -> Option<String> {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(workspace).args(args);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!s.is_empty()).then_some(s)
    };
    (
        run_git(&["rev-parse", "--short", "HEAD"]),
        run_git(&["rev-parse", "--abbrev-ref", "HEAD"]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn create_and_restore_round_trip() {
        let dir = std::env::temp_dir().join(format!("agent-ckpt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "one").unwrap();

        let store = CheckpointStore::in_workspace(&dir);
        let meta = store.create("before", &["src/a.rs".into()]).await.unwrap();
        std::fs::write(dir.join("src/a.rs"), "two").unwrap();
        store.restore(&meta.id).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("src/a.rs")).unwrap(), "one");
    }
}
