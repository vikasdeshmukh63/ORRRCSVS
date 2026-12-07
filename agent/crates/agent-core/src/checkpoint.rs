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

        let meta = CheckpointMeta {
            id,
            label: label.into(),
            created_unix_ms: now_ms(),
            files: files.clone(),
        };
        fs::write(dir.join("meta.json"), serde_json::to_vec_pretty(&meta).map_err(|e| AgentError::Other(e.into()))?).await?;
        fs::write(dir.join("files.json"), serde_json::to_vec_pretty(&index).map_err(|e| AgentError::Other(e.into()))?).await?;
        Ok(meta)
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
