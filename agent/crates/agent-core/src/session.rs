use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::error::{AgentError, AgentResult};
use crate::mode::AgentMode;
use crate::types::Message;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(Uuid);

impl SessionId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for SessionId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(Uuid::parse_str(s)?))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub mode: AgentMode,
    pub messages: Vec<Message>,
    pub model: String,
}

impl Session {
    pub fn new(mode: AgentMode, model: impl Into<String>) -> Self {
        Self { id: SessionId::new(), mode, messages: Vec::new(), model: model.into() }
    }

    pub fn push(&mut self, message: Message) {
        self.messages.push(message);
    }
}

/// In-memory thread store with optional JSON persistence under `root` (A9).
#[derive(Clone)]
pub struct ThreadStore {
    inner: Arc<Mutex<HashMap<SessionId, Session>>>,
    root: Option<PathBuf>,
}

impl Default for ThreadStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadStore {
    pub fn new() -> Self {
        Self { inner: Arc::new(Mutex::new(HashMap::new())), root: None }
    }

    /// Persist under `<root>/<session-id>.json`.
    pub fn with_disk(root: impl Into<PathBuf>) -> Self {
        Self { inner: Arc::new(Mutex::new(HashMap::new())), root: Some(root.into()) }
    }

    pub fn disk_root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub async fn insert(&self, session: Session) -> AgentResult<SessionId> {
        let id = session.id;
        if let Some(root) = &self.root {
            Self::write_file(root, &session).await?;
        }
        self.inner.lock().await.insert(id, session);
        Ok(id)
    }

    pub async fn get(&self, id: &SessionId) -> Option<Session> {
        if let Some(session) = self.inner.lock().await.get(id).cloned() {
            return Some(session);
        }
        let Some(root) = &self.root else {
            return None;
        };
        match Self::read_file(root, id).await {
            Ok(session) => {
                self.inner.lock().await.insert(*id, session.clone());
                Some(session)
            }
            Err(_) => None,
        }
    }

    pub async fn update<F>(&self, id: &SessionId, update: F) -> AgentResult<Option<Session>>
    where
        F: FnOnce(&mut Session),
    {
        let mut guard = self.inner.lock().await;
        let Some(session) = guard.get_mut(id) else {
            return Ok(None);
        };
        update(session);
        let cloned = session.clone();
        drop(guard);
        if let Some(root) = &self.root {
            Self::write_file(root, &cloned).await?;
        }
        Ok(Some(cloned))
    }

    pub async fn list_ids(&self) -> AgentResult<Vec<SessionId>> {
        let mut ids: Vec<_> = self.inner.lock().await.keys().copied().collect();
        if let Some(root) = &self.root {
            if root.is_dir() {
                let mut entries = fs::read_dir(root).await?;
                while let Some(entry) = entries.next_entry().await? {
                    let path = entry.path();
                    if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                        continue;
                    }
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        if let Ok(id) = SessionId::from_str(stem) {
                            if !ids.contains(&id) {
                                ids.push(id);
                            }
                        }
                    }
                }
            }
        }
        ids.sort_by_key(|id| id.0);
        Ok(ids)
    }

    async fn write_file(root: &Path, session: &Session) -> AgentResult<()> {
        fs::create_dir_all(root).await?;
        let path = root.join(format!("{}.json", session.id));
        let body = serde_json::to_vec_pretty(session).map_err(|error| AgentError::Other(error.into()))?;
        fs::write(path, body).await?;
        Ok(())
    }

    async fn read_file(root: &Path, id: &SessionId) -> AgentResult<Session> {
        let path = root.join(format!("{id}.json"));
        let bytes = fs::read(path).await?;
        let session = serde_json::from_slice(&bytes).map_err(|error| AgentError::Other(error.into()))?;
        Ok(session)
    }
}
