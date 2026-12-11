//! Exclusive write leases on workspace paths. Two subtasks never hold overlapping paths, so parallel members
//! can not corrupt the same file. A lease on a folder covers everything under it.

use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;

/// A workspace-relative path in canonical form (`/`-separated, no `.`, `..` or drive), or `None` when it is not one.
pub fn normalize_path(path: &str) -> Option<String> {
    let unified = path.trim().replace('\\', "/");
    let trimmed = unified.trim_start_matches("./").trim_end_matches('/');
    let invalid = trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains(':')
        || trimmed.split('/').any(|part| part.is_empty() || part == "." || part == "..");
    if invalid { None } else { Some(trimmed.to_owned()) }
}

/// Whether `path` is `lease` or lies under it.
fn covers(lease: &str, path: &str) -> bool {
    path == lease || (path.starts_with(lease) && path.as_bytes().get(lease.len()) == Some(&b'/'))
}

fn overlaps(a: &str, b: &str) -> bool {
    covers(a, b) || covers(b, a)
}

/// Why a lease could not be taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeaseBlocked {
    /// The path is not a workspace-relative path.
    BadPath(String),
    /// Another owner holds an overlapping path.
    Held(LeaseConflict),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseConflict {
    /// The path that was asked for.
    pub path: String,
    /// The owner that holds an overlapping path.
    pub owner: String,
    /// The path that owner holds.
    pub held: String,
}

#[derive(Default)]
struct Table {
    /// (owner, normalized path), one row per path held.
    rows: Vec<(String, String)>,
}

#[derive(Default)]
struct Inner {
    table: Mutex<Table>,
    released: Notify,
}

/// Hands out path leases to subtasks. Cloning shares the same table.
#[derive(Clone, Default)]
pub struct FileLeaseManager {
    inner: Arc<Inner>,
}

impl FileLeaseManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.inner.table.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Takes every path for `owner`, or none. Never waits.
    pub fn try_acquire(&self, owner: &str, paths: &[String]) -> Result<LeaseSet, LeaseBlocked> {
        let mut wanted: Vec<String> = Vec::new();
        for path in paths {
            let normalized = normalize_path(path).ok_or_else(|| LeaseBlocked::BadPath(path.clone()))?;
            if !wanted.contains(&normalized) {
                wanted.push(normalized);
            }
        }
        let mut table = self.table();
        for path in &wanted {
            for (holder, held) in &table.rows {
                if holder != owner && overlaps(held, path) {
                    return Err(LeaseBlocked::Held(LeaseConflict { path: path.clone(), owner: holder.clone(), held: held.clone() }));
                }
            }
        }
        for path in &wanted {
            table.rows.push((owner.to_owned(), path.clone()));
        }
        drop(table);
        Ok(LeaseSet { manager: self.clone(), owner: owner.to_owned(), paths: wanted })
    }

    /// Takes every path for `owner`, waiting while another owner holds an overlapping one.
    pub async fn acquire(&self, owner: &str, paths: &[String]) -> Result<LeaseSet, LeaseBlocked> {
        loop {
            // Register for the wake-up before checking, so a release between the check and the wait is not lost.
            let released = self.inner.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            match self.try_acquire(owner, paths) {
                Ok(set) => return Ok(set),
                Err(LeaseBlocked::BadPath(path)) => return Err(LeaseBlocked::BadPath(path)),
                Err(LeaseBlocked::Held(_)) => released.await,
            }
        }
    }

    /// Every (owner, path) currently held, for a view of who is writing where.
    pub fn active(&self) -> Vec<(String, String)> {
        self.table().rows.clone()
    }

    fn release(&self, owner: &str) {
        self.table().rows.retain(|(holder, _)| holder != owner);
        self.inner.released.notify_waiters();
    }
}

/// The paths one owner holds. Releasing happens when it is dropped.
pub struct LeaseSet {
    manager: FileLeaseManager,
    owner: String,
    paths: Vec<String>,
}

impl LeaseSet {
    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// Whether `path` (any spelling) is inside one of the held paths.
    pub fn covers(&self, path: &str) -> bool {
        normalize_path(path).is_some_and(|normalized| self.paths.iter().any(|lease| covers(lease, &normalized)))
    }
}

impl Drop for LeaseSet {
    fn drop(&mut self) {
        self.manager.release(&self.owner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn paths_are_normalized_and_escapes_refused() {
        assert_eq!(normalize_path("./src\\lib.rs"), Some("src/lib.rs".into()));
        assert_eq!(normalize_path("src/"), Some("src".into()));
        assert_eq!(normalize_path("../secret"), None);
        assert_eq!(normalize_path("/etc/passwd"), None);
        assert_eq!(normalize_path("C:/x"), None);
        assert_eq!(normalize_path("."), None);
    }

    #[test]
    fn a_folder_lease_blocks_files_under_it_but_not_siblings() {
        let manager = FileLeaseManager::new();
        let _folder = manager.try_acquire("a", &paths(&["src"])).expect("first lease");
        assert!(matches!(manager.try_acquire("b", &paths(&["src/api.rs"])), Err(LeaseBlocked::Held(_))));
        assert!(manager.try_acquire("b", &paths(&["srcx/api.rs"])).is_ok(), "a prefix that is not a folder does not overlap");
    }

    #[test]
    fn an_owner_does_not_block_itself_and_all_or_nothing() {
        let manager = FileLeaseManager::new();
        let _mine = manager.try_acquire("a", &paths(&["src/a.rs"])).expect("lease");
        assert!(manager.try_acquire("a", &paths(&["src/a.rs", "docs"])).is_ok());
        let _other = manager.try_acquire("b", &paths(&["tests"])).expect("lease");
        assert!(manager.try_acquire("c", &paths(&["docs", "tests/x.rs"])).is_err());
        assert_eq!(manager.active().iter().filter(|(owner, _)| owner == "c").count(), 0, "a refused request takes nothing");
    }

    #[test]
    fn dropping_a_lease_releases_it() {
        let manager = FileLeaseManager::new();
        let lease = manager.try_acquire("a", &paths(&["src"])).expect("lease");
        assert!(lease.covers("src/deep/file.rs"));
        assert!(!lease.covers("docs/readme.md"));
        drop(lease);
        assert!(manager.try_acquire("b", &paths(&["src"])).is_ok());
    }
}
