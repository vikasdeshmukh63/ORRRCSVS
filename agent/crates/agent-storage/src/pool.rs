//! SQLite WAL connection pool (`AgentStorage`), storage layout paths, bootstrap helpers,
//! and transactional outbox SQL operations.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use crate::contracts::{NewOutboxEvent, OutboxRecord, ProjectId, UserId, now_unix_ms};
use crate::error::{StorageError, StorageResult};
use crate::migrations::{AppliedMigration, list_applied_migrations, run_migrations};

/// Disk paths for the per-workspace + user-global SQLite layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoragePaths {
    pub workspace_db: PathBuf,
    pub user_global_db: Option<PathBuf>,
}

impl StoragePaths {
    pub fn resolve(workspace_root: &Path, user_home: Option<&Path>) -> Self {
        let workspace_db = workspace_root.join(".orca").join("agent-os.db");
        let user_global_db = user_home.map(|h| h.join(".orca").join("User").join("agent-os-user.db"));
        Self {
            workspace_db,
            user_global_db,
        }
    }
}

#[derive(Clone, Debug)]
enum StorageTarget {
    File(PathBuf),
    SharedMemory { uri: String },
}

/// Abstract relational backend metadata so higher-level services stay decoupled from SQLite specifics
/// when a server-side PostgreSQL implementation is introduced.
#[async_trait]
pub trait StorageBackend: Send + Sync {
    fn backend_kind(&self) -> &'static str;
    async fn health_check(&self) -> StorageResult<bool>;
    async fn fetch_pending_outbox(&self, limit: usize) -> StorageResult<Vec<OutboxRecord>>;
    async fn mark_outbox_published(&self, seqs: &[i64], published_at_ms: i64) -> StorageResult<usize>;
}

struct InnerPool {
    target: StorageTarget,
    writer: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    next_reader: AtomicUsize,
}

/// Thread-safe, cloneable SQLite WAL storage handle with one serialized writer connection
/// (`BEGIN IMMEDIATE` transactions) and a round-robin pool of concurrent reader connections.
#[derive(Clone)]
pub struct AgentStorage {
    inner: Arc<InnerPool>,
}

impl std::fmt::Debug for AgentStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentStorage")
            .field("target", &self.inner.target)
            .field("reader_count", &self.inner.readers.len())
            .finish()
    }
}

impl AgentStorage {
    pub const DEFAULT_READERS: usize = 4;

    /// Opens (and migrates) `<workspace_root>/.orca/agent-os.db` in WAL mode.
    pub fn open_workspace(workspace_root: impl AsRef<Path>) -> StorageResult<Self> {
        let db_path = workspace_root.as_ref().join(".orca").join("agent-os.db");
        Self::open_file_with_readers(db_path, Self::DEFAULT_READERS)
    }

    /// Opens (and migrates) `<user_home>/.orca/User/agent-os-user.db` in WAL mode.
    pub fn open_user_global(user_home: impl AsRef<Path>) -> StorageResult<Self> {
        let db_path = user_home
            .as_ref()
            .join(".orca")
            .join("User")
            .join("agent-os-user.db");
        Self::open_file_with_readers(db_path, 2)
    }

    /// Opens (and migrates) a SQLite database file at `path`.
    pub fn open_file(path: impl Into<PathBuf>) -> StorageResult<Self> {
        Self::open_file_with_readers(path, Self::DEFAULT_READERS)
    }

    pub fn open_file_with_readers(path: impl Into<PathBuf>, reader_count: usize) -> StorageResult<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let target = StorageTarget::File(path);
        Self::init(target, reader_count.max(1))
    }

    /// Opens an isolated, shared-cache in-memory SQLite database (zero disk I/O, full multi-connection pool).
    pub fn open_in_memory() -> StorageResult<Self> {
        let name = format!("orca_mem_{}", Uuid::new_v4().simple());
        let uri = format!("file:{name}?mode=memory&cache=shared");
        Self::init(StorageTarget::SharedMemory { uri }, 2)
    }

    fn init(target: StorageTarget, reader_count: usize) -> StorageResult<Self> {
        let mut writer = open_connection(&target)?;
        run_migrations(&mut writer)?;

        let mut readers = Vec::with_capacity(reader_count);
        for _ in 0..reader_count {
            readers.push(Mutex::new(open_connection(&target)?));
        }

        Ok(Self {
            inner: Arc::new(InnerPool {
                target,
                writer: Mutex::new(writer),
                readers,
                next_reader: AtomicUsize::new(0),
            }),
        })
    }

    pub fn file_path(&self) -> Option<&Path> {
        match &self.inner.target {
            StorageTarget::File(p) => Some(p.as_path()),
            StorageTarget::SharedMemory { .. } => None,
        }
    }

    /// Runs a synchronous `BEGIN IMMEDIATE` ACID write transaction on the serialized writer connection.
    pub fn with_write_tx<T, F>(&self, f: F) -> StorageResult<T>
    where
        F: FnOnce(&Transaction<'_>) -> StorageResult<T>,
    {
        self.with_write_tx_err(f)
    }

    /// Runs a synchronous `BEGIN IMMEDIATE` ACID write transaction with a caller-defined error type
    /// (`E: From<StorageError>`). Returning `Err(_)` automatically rolls back the SQLite transaction.
    pub fn with_write_tx_err<T, E, F>(&self, f: F) -> Result<T, E>
    where
        E: From<StorageError>,
        F: FnOnce(&Transaction<'_>) -> Result<T, E>,
    {
        let mut guard = self
            .inner
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StorageError::from)?;
        let out = f(&tx)?;
        tx.commit().map_err(StorageError::from)?;
        Ok(out)
    }

    /// Runs a blocking write transaction off the async executor (`tokio::task::spawn_blocking`),
    /// preserving the GPUI / Tokio non-blocking invariant.
    pub async fn write_tx<T, F>(&self, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> StorageResult<T> + Send + 'static,
    {
        self.write_tx_err(f).await
    }

    /// Async counterpart to `with_write_tx_err`.
    pub async fn write_tx_err<T, E, F>(&self, f: F) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<StorageError> + Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
    {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.with_write_tx_err(f))
            .await
            .map_err(|e| E::from(StorageError::Join(e.to_string())))?
    }

    /// Runs a synchronous read query on a round-robin reader connection.
    pub fn with_read<T, F>(&self, f: F) -> StorageResult<T>
    where
        F: FnOnce(&Connection) -> StorageResult<T>,
    {
        let idx = self.inner.next_reader.fetch_add(1, Ordering::Relaxed) % self.inner.readers.len();
        let guard = self.inner.readers[idx]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&guard)
    }

    /// Runs a read query off the async executor via `spawn_blocking`.
    pub async fn read<T, F>(&self, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> StorageResult<T> + Send + 'static,
    {
        self.read_err(f).await
    }

    /// Runs a read query with a caller-defined error type (`E: From<StorageError>`).
    pub async fn read_err<T, E, F>(&self, f: F) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<StorageError> + Send + 'static,
        F: FnOnce(&Connection) -> Result<T, E> + Send + 'static,
    {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let idx = this.inner.next_reader.fetch_add(1, Ordering::Relaxed)
                % this.inner.readers.len();
            let guard = this.inner.readers[idx]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            f(&guard)
        })
        .await
        .map_err(|e| E::from(StorageError::Join(e.to_string())))?
    }

    /// Idempotently ensures the local operator user and workspace `projects` row exist, returning `(UserId, ProjectId)`.
    pub fn ensure_workspace_project(
        &self,
        workspace_root: &Path,
        project_name: Option<&str>,
    ) -> StorageResult<(UserId, ProjectId)> {
        let canonical_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf())
            .display()
            .to_string();
        let inferred_name = project_name
            .map(str::to_owned)
            .or_else(|| {
                workspace_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "workspace".to_owned());

        self.with_write_tx(|tx| {
            let now = now_unix_ms();
            let user_id: String = match tx
                .query_row(
                    "SELECT id FROM users WHERE handle = 'local-operator'",
                    [],
                    |row| row.get(0),
                )
                .optional()?
            {
                Some(id) => id,
                None => {
                    let id = UserId::new().to_string();
                    tx.execute(
                        "INSERT INTO users (id, handle, display_name, role, preferences_json, created_at_ms, updated_at_ms)
                         VALUES (?1, 'local-operator', 'Local Operator', 'operator', '{}', ?2, ?2)",
                        params![id, now],
                    )?;
                    id
                }
            };

            let project_id: String = match tx
                .query_row(
                    "SELECT id FROM projects WHERE root_path = ?1",
                    params![canonical_root],
                    |row| row.get(0),
                )
                .optional()?
            {
                Some(id) => id,
                None => {
                    let id = ProjectId::new().to_string();
                    tx.execute(
                        "INSERT INTO projects (id, owner_user_id, name, root_path, policy_json, quota_json, created_at_ms, updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4, '{}', '{}', ?5, ?5)",
                        params![id, user_id, inferred_name, canonical_root, now],
                    )?;
                    id
                }
            };

            Ok((UserId::from_string(user_id)?, ProjectId::from_string(project_id)?))
        })
    }

    pub fn applied_migrations(&self) -> StorageResult<Vec<AppliedMigration>> {
        self.with_read(list_applied_migrations)
    }

    pub fn list_tables(&self) -> StorageResult<Vec<String>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                 ORDER BY name ASC",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>().map_err(StorageError::from)
        })
    }

    pub fn list_indexes(&self) -> StorageResult<Vec<String>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'index' AND name NOT LIKE 'sqlite_%'
                 ORDER BY name ASC",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>().map_err(StorageError::from)
        })
    }

    pub fn journal_mode(&self) -> StorageResult<String> {
        let guard = self
            .inner
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mode: String = guard.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
        Ok(mode.to_ascii_lowercase())
    }
}

/// Inserts an unpublished event row into `event_logs` inside the caller's active SQLite transaction,
/// returning its monotonic `seq` number.
pub fn insert_outbox_event_tx(tx: &Transaction<'_>, event: &NewOutboxEvent) -> StorageResult<i64> {
    let payload_json = serde_json::to_string(&event.payload)?;
    tx.execute(
        "INSERT INTO event_logs (
            event_id, project_id, event_type, aggregate_kind, aggregate_id,
            correlation_id, causation_id, payload_json, outbox_published, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)",
        params![
            event.event_id,
            event.project_id,
            event.event_type,
            event.aggregate_kind,
            event.aggregate_id,
            event.correlation_id,
            event.causation_id,
            payload_json,
            event.created_at_ms,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

pub fn query_outbox_rows(
    conn: &Connection,
    only_unpublished: bool,
    correlation_id: Option<&str>,
    limit: usize,
) -> StorageResult<Vec<OutboxRecord>> {
    let sql = match (only_unpublished, correlation_id.is_some()) {
        (true, false) => {
            "SELECT seq, event_id, project_id, event_type, aggregate_kind, aggregate_id,
                    correlation_id, causation_id, payload_json, outbox_published, created_at_ms, published_at_ms
             FROM event_logs
             WHERE outbox_published = 0
             ORDER BY seq ASC
             LIMIT ?1"
        }
        (false, true) => {
            "SELECT seq, event_id, project_id, event_type, aggregate_kind, aggregate_id,
                    correlation_id, causation_id, payload_json, outbox_published, created_at_ms, published_at_ms
             FROM event_logs
             WHERE correlation_id = ?2
             ORDER BY seq ASC
             LIMIT ?1"
        }
        (true, true) => {
            "SELECT seq, event_id, project_id, event_type, aggregate_kind, aggregate_id,
                    correlation_id, causation_id, payload_json, outbox_published, created_at_ms, published_at_ms
             FROM event_logs
             WHERE outbox_published = 0 AND correlation_id = ?2
             ORDER BY seq ASC
             LIMIT ?1"
        }
        (false, false) => {
            "SELECT seq, event_id, project_id, event_type, aggregate_kind, aggregate_id,
                    correlation_id, causation_id, payload_json, outbox_published, created_at_ms, published_at_ms
             FROM event_logs
             ORDER BY seq ASC
             LIMIT ?1"
        }
    };

    let mut stmt = conn.prepare(sql)?;
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<OutboxRecord> {
        let raw_payload: String = row.get(8)?;
        let payload = serde_json::from_str(&raw_payload).unwrap_or(serde_json::Value::Null);
        let published_flag: i64 = row.get(9)?;
        Ok(OutboxRecord {
            seq: row.get(0)?,
            event_id: row.get(1)?,
            project_id: row.get(2)?,
            event_type: row.get(3)?,
            aggregate_kind: row.get(4)?,
            aggregate_id: row.get(5)?,
            correlation_id: row.get(6)?,
            causation_id: row.get(7)?,
            payload,
            outbox_published: published_flag != 0,
            created_at_ms: row.get(10)?,
            published_at_ms: row.get(11)?,
        })
    };

    let rows = if let Some(corr) = correlation_id {
        stmt.query_map(params![limit as i64, corr], map_row)?
            .collect::<Result<Vec<_>, _>>()?
    } else {
        stmt.query_map(params![limit as i64], map_row)?
            .collect::<Result<Vec<_>, _>>()?
    };
    Ok(rows)
}

#[async_trait]
impl StorageBackend for AgentStorage {
    fn backend_kind(&self) -> &'static str {
        "sqlite"
    }

    async fn health_check(&self) -> StorageResult<bool> {
        self.read(|conn| {
            let one: i64 = conn.query_row("SELECT 1;", [], |r| r.get(0))?;
            Ok(one == 1)
        })
        .await
    }

    async fn fetch_pending_outbox(&self, limit: usize) -> StorageResult<Vec<OutboxRecord>> {
        self.read(move |conn| query_outbox_rows(conn, true, None, limit))
            .await
    }

    async fn mark_outbox_published(&self, seqs: &[i64], published_at_ms: i64) -> StorageResult<usize> {
        if seqs.is_empty() {
            return Ok(0);
        }
        let ids = seqs.to_vec();
        self.write_tx(move |tx| {
            let mut updated = 0usize;
            let mut stmt = tx.prepare_cached(
                "UPDATE event_logs
                 SET outbox_published = 1, published_at_ms = ?1
                 WHERE seq = ?2 AND outbox_published = 0",
            )?;
            for seq in ids {
                updated += stmt.execute(params![published_at_ms, seq])?;
            }
            Ok(updated)
        })
        .await
    }
}

fn open_connection(target: &StorageTarget) -> StorageResult<Connection> {
    let conn = match target {
        StorageTarget::File(path) => Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?,
        StorageTarget::SharedMemory { uri } => Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?,
    };

    conn.busy_timeout(Duration::from_millis(5_000))?;
    if matches!(target, StorageTarget::File(_)) {
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    }
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA temp_store = MEMORY;")?;
    Ok(conn)
}
