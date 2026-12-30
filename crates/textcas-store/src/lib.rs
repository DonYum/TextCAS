//! Async storage abstractions (`ManifestStore`, `ChunkStore`), pluggable backends
//! (`memory`, `fs`, `sqlite`), and the high-level [`TextCas`] service.

#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "postgres")]
pub use postgres::PostgresStore;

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

pub use error::StoreError;
pub use service::{GetResult, SaveOptions, SaveResult, TextCas};
pub use traits::{
    normalize_chunks_for_write, AppendResult, ChunkKey, ChunkStore, ChunkStoreStats,
    DocumentSummary, ManifestDraft, ManifestStore, ScopeStats,
};

#[cfg(feature = "fs")]
pub use fs::FsStore;
#[cfg(feature = "memory")]
pub use memory::InMemoryStore;
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteStore;

mod codec;
#[cfg(feature = "zstd")]
pub use codec::CompressedChunkStore;
