use thiserror::Error;

use textcas_core::CoreError;

/// Errors returned by `textcas-store` backends and the high-level [`crate::TextCas`] service.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("compressed chunk requires the textcas-store zstd feature")]
    CompressionUnavailable,
    #[error("invalid compressed chunk")]
    InvalidCompression,
    #[error(transparent)]
    Core(#[from] CoreError),

    #[error("document not found: scope='{scope_id}', doc='{doc_id}'")]
    DocumentNotFound { scope_id: String, doc_id: String },

    #[error("version not found: scope='{scope_id}', doc='{doc_id}', version={version}")]
    VersionNotFound {
        scope_id: String,
        doc_id: String,
        version: u64,
    },

    #[error(
        "version conflict: scope='{scope_id}', doc='{doc_id}', expected_version={expected}, actual_version={actual}"
    )]
    VersionConflict {
        scope_id: String,
        doc_id: String,
        expected: u64,
        actual: u64,
    },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[cfg(feature = "sqlite")]
    #[error("sqlite error: {0}")]
    Sqlite(String),

    #[cfg(feature = "postgres")]
    #[error("postgres error: {0}")]
    Postgres(#[from] tokio_postgres::Error),

    #[error("integrity error: {0}")]
    Integrity(String),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("internal store error: {0}")]
    Internal(String),
}
