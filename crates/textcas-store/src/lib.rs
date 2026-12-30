//! Async storage abstractions (`ManifestStore`, `ChunkStore`), pluggable backends
//! (`memory`, `fs`, `sqlite`), and the high-level [`TextCas`] service.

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
    normalize_chunks_for_write, AppendResult, ChunkKey, ChunkStore, ManifestDraft, ManifestStore,
};

#[cfg(feature = "fs")]
pub use fs::FsStore;
#[cfg(feature = "memory")]
pub use memory::InMemoryStore;
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteStore;
