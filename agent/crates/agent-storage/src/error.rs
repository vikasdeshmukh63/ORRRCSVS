//! Typed storage errors for the Agent OS persistence layer.

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("migration v{version} (`{name}`) checksum mismatch: expected {expected}, found {actual}")]
    MigrationChecksumMismatch {
        version: i64,
        name: String,
        expected: String,
        actual: String,
    },

    #[error("invalid state transition for {entity}: `{from}` -> `{to}`")]
    InvalidTransition {
        entity: &'static str,
        from: String,
        to: String,
    },

    #[error("invalid identifier `{value}` for {kind}")]
    InvalidIdentifier {
        kind: &'static str,
        value: String,
    },

    #[error("entity not found: {entity} `{id}`")]
    NotFound {
        entity: &'static str,
        id: String,
    },

    #[error("background storage worker failed: {0}")]
    Join(String),
}

pub type StorageResult<T> = Result<T, StorageError>;
