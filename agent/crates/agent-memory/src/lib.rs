//! ORRRCSVS three-tier agent memory.
//!
//! Each entry is one markdown file with a small front matter block, so a person can read and edit it:
//!
//! - `Project`: `<workspace>/.orca/memory/project/<id>.md`, shared by everyone who opens the workspace.
//! - `Task`: `<workspace>/.orca/memory/tasks/<session>/<id>.md`, kept for one chat session.
//! - `User`: `<user_home>/.orca/User/memory/<id>.md`, shared across workspaces on purpose.
//!
//! Isolation: a store reads only the project directory of its own workspace and the task directory of its own
//! session, so one workspace or session never sees another's entries. Search is lexical (title, tag and body
//! term hits with light stemming), so it needs no index, embedding model or network.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

mod structured;
mod tools;

pub use structured::{
    MemoryLayer, MemoryNamespace, MemoryPrincipal, StructuredMemoryRecord, StructuredMemoryStore,
};
pub use tools::{MemorySaveTool, MemorySearchTool, register_memory_tools};

/// Longest accepted entry id.
pub const MAX_ID_LEN: usize = 80;

const TITLE_CHARS: usize = 120;
const TAG_CHARS: usize = 40;
const SLUG_CHARS: usize = 60;
/// Occurrences of one query term in a body that still add to the score (more do not).
const BODY_TERM_CAP: u32 = 5;

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("invalid memory id `{0}` (use lowercase letters, digits, `-` and `_`)")]
    InvalidId(String),
    #[error("no user home is available for user memory")]
    NoUserHome,
    #[error("task memory needs a chat session")]
    NoSession,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(String),
}

impl From<agent_storage::StorageError> for MemoryError {
    fn from(value: agent_storage::StorageError) -> Self {
        Self::Storage(value.to_string())
    }
}

pub type MemoryResult<T> = Result<T, MemoryError>;

/// Which memory layer an entry belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryScope {
    Project,
    User,
    Task,
}

impl MemoryScope {
    pub const ALL: [MemoryScope; 3] = [MemoryScope::Project, MemoryScope::User, MemoryScope::Task];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
            Self::Task => "task",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "project" => Some(Self::Project),
            "user" => Some(Self::User),
            "task" => Some(Self::Task),
            _ => None,
        }
    }
}

/// One saved note.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: String,
    pub scope: MemoryScope,
    pub title: String,
    pub tags: Vec<String>,
    pub body: String,
    pub updated_ms: u128,
}

/// A search result: the entry and how well it matched (higher is better).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryHit {
    pub entry: MemoryEntry,
    pub score: u32,
}

/// Reads and writes the three memory layers for one workspace and one chat session.
#[derive(Clone, Debug)]
pub struct MemoryStore {
    workspace_root: PathBuf,
    user_home: Option<PathBuf>,
    session_id: Option<String>,
}

impl MemoryStore {
    pub fn new(workspace_root: impl Into<PathBuf>, user_home: Option<PathBuf>, session_id: Option<String>) -> Self {
        Self { workspace_root: workspace_root.into(), user_home, session_id }
    }

    /// The layers this store can reach: project always, user when a home is known, task when a session is.
    pub fn available_scopes(&self) -> Vec<MemoryScope> {
        MemoryScope::ALL
            .into_iter()
            .filter(|scope| match scope {
                MemoryScope::Project => true,
                MemoryScope::User => self.user_home.is_some(),
                MemoryScope::Task => self.session_id.is_some(),
            })
            .collect()
    }

    fn dir(&self, scope: MemoryScope) -> MemoryResult<PathBuf> {
        match scope {
            MemoryScope::Project => Ok(self.workspace_root.join(".orca").join("memory").join("project")),
            MemoryScope::User => self
                .user_home
                .as_ref()
                .map(|home| home.join(".orca").join("User").join("memory"))
                .ok_or(MemoryError::NoUserHome),
            MemoryScope::Task => {
                let session = self.session_id.as_deref().ok_or(MemoryError::NoSession)?;
                validate_id(session)?;
                Ok(self.workspace_root.join(".orca").join("memory").join("tasks").join(session))
            }
        }
    }

    /// Writes an entry. Without `id` the id comes from the title (made unique); with `id` an existing entry is replaced.
    pub fn save(&self, scope: MemoryScope, title: &str, body: &str, tags: &[String], id: Option<&str>) -> MemoryResult<MemoryEntry> {
        let dir = self.dir(scope)?;
        fs::create_dir_all(&dir)?;
        let id = match id {
            Some(id) => {
                validate_id(id)?;
                id.to_owned()
            }
            None => unique_id(&dir, &slugify(title)),
        };
        let entry = MemoryEntry {
            id: id.clone(),
            scope,
            title: clean_title(title),
            tags: clean_tags(tags),
            body: body.trim().to_owned(),
            updated_ms: now_ms(),
        };
        let path = dir.join(format!("{id}.md"));
        let tmp = dir.join(format!(".{id}.tmp"));
        fs::write(&tmp, render(&entry))?;
        fs::rename(&tmp, &path)?;
        Ok(entry)
    }

    pub fn get(&self, scope: MemoryScope, id: &str) -> MemoryResult<Option<MemoryEntry>> {
        validate_id(id)?;
        let path = self.dir(scope)?.join(format!("{id}.md"));
        if !path.is_file() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path)?;
        Ok(Some(parse(scope, id, &text)))
    }

    /// Removes an entry; returns whether one existed.
    pub fn delete(&self, scope: MemoryScope, id: &str) -> MemoryResult<bool> {
        validate_id(id)?;
        let path = self.dir(scope)?.join(format!("{id}.md"));
        if !path.is_file() {
            return Ok(false);
        }
        fs::remove_file(path)?;
        Ok(true)
    }

    /// Every entry in one layer, most recently updated first. A missing folder is an empty layer.
    pub fn list(&self, scope: MemoryScope) -> MemoryResult<Vec<MemoryEntry>> {
        let dir = match self.dir(scope) {
            Ok(dir) => dir,
            Err(MemoryError::NoUserHome | MemoryError::NoSession) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let Ok(read) = fs::read_dir(&dir) else { return Ok(Vec::new()) };
        let mut entries = Vec::new();
        for item in read.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".md") else { continue };
            if name.starts_with('.') || validate_id(id).is_err() {
                continue;
            }
            let text = fs::read_to_string(item.path())?;
            entries.push(parse(scope, id, &text));
        }
        entries.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then_with(|| a.id.cmp(&b.id)));
        Ok(entries)
    }

    /// Entries from `scopes` that match `query`, best first, at most `limit`.
    pub fn search(&self, query: &str, scopes: &[MemoryScope], limit: usize) -> MemoryResult<Vec<MemoryHit>> {
        let terms = unique(tokenize(query));
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let mut hits = Vec::new();
        for &scope in scopes {
            for entry in self.list(scope)? {
                let score = score(&entry, &terms);
                if score > 0 {
                    hits.push(MemoryHit { entry, score });
                }
            }
        }
        hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| b.entry.updated_ms.cmp(&a.entry.updated_ms)));
        hits.truncate(limit);
        Ok(hits)
    }
}

fn score(entry: &MemoryEntry, terms: &[String]) -> u32 {
    let title = tokenize(&entry.title);
    let tags = entry.tags.iter().flat_map(|tag| tokenize(tag)).collect::<Vec<_>>();
    let mut body_counts: HashMap<String, u32> = HashMap::new();
    for word in tokenize(&entry.body) {
        *body_counts.entry(word).or_default() += 1;
    }
    terms
        .iter()
        .map(|term| {
            let in_title = if title.contains(term) { 3 } else { 0 };
            let in_tags = if tags.contains(term) { 2 } else { 0 };
            let in_body = body_counts.get(term).copied().unwrap_or(0).min(BODY_TERM_CAP);
            in_title + in_tags + in_body
        })
        .sum()
}

/// Lowercase alphanumeric words of two or more characters, with a plural `s` removed.
pub fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 2)
        .map(|word| {
            let lower = word.to_lowercase();
            if lower.len() > 3 && lower.ends_with('s') && !lower.ends_with("ss") { lower[..lower.len() - 1].to_owned() } else { lower }
        })
        .collect()
}

fn unique<T: PartialEq>(items: Vec<T>) -> Vec<T> {
    let mut out: Vec<T> = Vec::with_capacity(items.len());
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// Ids are file names: lowercase letters, digits, `-` and `_`, so no path can escape its folder.
pub fn validate_id(id: &str) -> MemoryResult<()> {
    let valid = !id.is_empty() && id.len() <= MAX_ID_LEN && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if valid { Ok(()) } else { Err(MemoryError::InvalidId(id.to_owned())) }
}

fn slugify(title: &str) -> String {
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= SLUG_CHARS {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() { "memory".to_owned() } else { trimmed.to_owned() }
}

fn unique_id(dir: &Path, base: &str) -> String {
    let mut candidate = base.to_owned();
    let mut n = 2;
    while dir.join(format!("{candidate}.md")).exists() {
        candidate = format!("{base}-{n}");
        n += 1;
    }
    candidate
}

fn clean_title(title: &str) -> String {
    let single = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = single.chars().take(TITLE_CHARS).collect();
    if cut.is_empty() { "Untitled memory".to_owned() } else { cut }
}

fn clean_tags(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let cleaned: String = tag.trim().to_lowercase().replace(',', " ").split_whitespace().collect::<Vec<_>>().join("-").chars().take(TAG_CHARS).collect();
        if !cleaned.is_empty() && !out.contains(&cleaned) {
            out.push(cleaned);
        }
    }
    out
}

fn render(entry: &MemoryEntry) -> String {
    let mut out = String::from("---\n");
    out.push_str(&format!("title: {}\n", entry.title));
    if !entry.tags.is_empty() {
        out.push_str(&format!("tags: {}\n", entry.tags.join(", ")));
    }
    out.push_str(&format!("updated: {}\n", entry.updated_ms));
    out.push_str("---\n\n");
    out.push_str(&entry.body);
    out.push('\n');
    out
}

/// Reads an entry file. A file a person wrote by hand without front matter is kept whole as its body.
fn parse(scope: MemoryScope, id: &str, text: &str) -> MemoryEntry {
    let normalized = text.replace("\r\n", "\n");
    let mut title = None;
    let mut tags = Vec::new();
    let mut updated_ms = 0;
    let mut body = normalized.as_str();
    if let Some(rest) = normalized.strip_prefix("---\n") {
        if let Some((header, after)) = rest.split_once("\n---") {
            for line in header.lines() {
                let Some((key, value)) = line.split_once(':') else { continue };
                match key.trim() {
                    "title" => title = Some(clean_title(value)),
                    "tags" => tags = clean_tags(&value.split(',').map(str::to_owned).collect::<Vec<_>>()),
                    "updated" => updated_ms = value.trim().parse().unwrap_or(0),
                    _ => {}
                }
            }
            body = after.trim_start_matches('\n');
        }
    }
    MemoryEntry {
        id: id.to_owned(),
        scope,
        title: title.unwrap_or_else(|| id.replace(['-', '_'], " ")),
        tags,
        body: body.trim().to_owned(),
        updated_ms,
    }
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}
