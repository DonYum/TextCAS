//! Async storage abstractions (`ManifestStore`, `ChunkStore`), pluggable backends
//! (`memory`, `fs`, `sqlite`), and the high-level [`TextCas`] service.

#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "postgres")]
pub use postgres::PostgresStore;

pub mod archive;
pub mod error;
pub mod service;
pub mod time;
pub mod traits;

#[cfg(feature = "fs")]
pub mod fs;
#[cfg(feature = "memory")]
pub mod memory;
#[cfg(feature = "sqlite")]
pub mod sqlite;

pub use archive::{
    ExportOptions, ExportReport, ImportOptions, ImportReport, ARCHIVE_FORMAT,
    ARCHIVE_SCHEMA_VERSION,
};
pub use error::StoreError;
pub use service::{GetResult, SaveOptions, SaveResult, TextCas};
pub use traits::{
    normalize_chunks_for_write, AppendResult, AtomicGc, ChunkKey, ChunkMaintenance, ChunkStore,
    ChunkStoreStats, DeleteDocumentReport, DeleteOptions, DeleteScopeReport, DocumentSummary,
    GcOptions, GcReport, ImportManifestOutcome, MaintenanceStore, ManifestDraft,
    ManifestMaintenance, ManifestStore, PrunePolicy, PruneReport, ScopeStats, StoredChunkMeta,
    DEFAULT_GC_MIN_AGE,
};

#[cfg(feature = "fs")]
pub use fs::FsStore;
#[cfg(feature = "memory")]
pub use memory::InMemoryStore;
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteStore;

mod codec;
mod reuse;
mod pins;
mod file_lock;
#[cfg(feature = "zstd")]
pub use codec::CompressedChunkStore;
