use thiserror::Error;

/// Persistent-store failure. Messages are safe for logs: they must never embed
/// SMS bodies, phone numbers, raw legacy lines or credentials.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage backend error: {0}")]
    Backend(String),
    #[error("storage I/O error: {0}")]
    Io(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("request id conflicts with an existing outbound job")]
    RequestConflict,
    #[error("public message id already exists")]
    PublicIdConflict,
    #[error("stored record is corrupted: {0}")]
    Corrupted(String),
    #[error("unsupported schema version {found} (supported: {supported})")]
    UnsupportedSchema { found: u32, supported: u32 },
    #[error("legacy source changed while it was being read: {0}")]
    LegacySourceChanged(String),
    #[error("legacy source is invalid: {0}")]
    LegacyInvalid(String),
    #[error("legacy re-import requires an empty database")]
    LegacyNotEmpty,
    #[error("export failed: {0}")]
    Export(String),
}

pub type StorageResult<T> = Result<T, StorageError>;

impl From<redb::DatabaseError> for StorageError {
    fn from(value: redb::DatabaseError) -> Self {
        Self::Backend(value.to_string())
    }
}

impl From<redb::TransactionError> for StorageError {
    fn from(value: redb::TransactionError) -> Self {
        Self::Backend(value.to_string())
    }
}

impl From<redb::TableError> for StorageError {
    fn from(value: redb::TableError) -> Self {
        Self::Backend(value.to_string())
    }
}

impl From<redb::StorageError> for StorageError {
    fn from(value: redb::StorageError) -> Self {
        Self::Backend(value.to_string())
    }
}

impl From<redb::CommitError> for StorageError {
    fn from(value: redb::CommitError) -> Self {
        Self::Backend(value.to_string())
    }
}

impl From<std::io::Error> for StorageError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}
