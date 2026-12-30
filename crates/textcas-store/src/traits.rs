use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use textcas_core::{
    verify_chunk, ChunkHash, ChunkPayload, HashAlg, Manifest, ManifestEntry, VersionSummary,
};

use crate::error::StoreError;

/// Scoped chunk storage key: strictly pairs `scope_id` with `hash` for tenant isolation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChunkKey {
    pub scope_id: String,
    pub hash: ChunkHash,
}

impl ChunkKey {
    pub fn new(scope_id: impl Into<String>, hash: ChunkHash) -> Self {
        Self {
            scope_id: scope_id.into(),
            hash,
        }
    }
}

/// Validate every chunk payload against SHA-256 and UTF-8 integrity rules, then deduplicate
/// by `hash` and sort in ascending lexicographical `hash` order.
///
/// Using a deterministic ascending write order prevents cross-document AB-BA unique-key
/// deadlocks on `(scope_id, hash)` in relational backends while keeping manifest entry order
/// untouched.
pub fn normalize_chunks_for_write(
    chunks: &[ChunkPayload],
) -> Result<Vec<ChunkPayload>, StoreError> {
    let mut unique: BTreeMap<ChunkHash, Vec<u8>> = BTreeMap::new();
    for chunk in chunks {
        let _ = verify_chunk(
            HashAlg::Sha256,
            &chunk.hash,
            chunk.bytes.len() as u64,
            &chunk.bytes,
        )?;
        unique
            .entry(chunk.hash.clone())
            .or_insert_with(|| chunk.bytes.clone());
    }
    Ok(unique
        .into_iter()
        .map(|(hash, bytes)| ChunkPayload { hash, bytes })
        .collect())
}

/// Unversioned manifest draft handed to [`ManifestStore::append_manifest`].
///
/// The store atomically allocates the next monotonic `version` (`latest + 1`) and fills
/// `parent_version = if latest == 0 { None } else { Some(latest) }` unless `skip_if_unchanged`
/// matches the existing latest manifest.
#[derive(Debug, Clone)]
pub struct ManifestDraft {
    pub hash_alg: HashAlg,
    pub scope_id: String,
    pub doc_id: String,
    pub restored_from: Option<u64>,
    pub created_at: String,
    pub author: Option<String>,
    pub message: Option<String>,
    pub total_bytes: u64,
    pub content_hash: ChunkHash,
    pub entries: Vec<ManifestEntry>,
    /// Optional optimistic concurrency precondition (`Some(0)` expects document not to exist yet).
    pub expected_version: Option<u64>,
    /// When `true`, return the existing latest manifest with `unchanged = true` if its content
    /// matches (`hash_alg`, `total_bytes`, `content_hash`) instead of appending a new version.
    pub skip_if_unchanged: bool,
}

/// Outcome of [`ManifestStore::append_manifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendResult {
    pub manifest: Manifest,
    /// `true` when `skip_if_unchanged` matched the latest version and no new version was appended.
    pub unchanged: bool,
}

/// Summary of a document within a scope (latest version metadata + total version count).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentSummary {
    pub scope_id: String,
    pub doc_id: String,
    pub latest_version: u64,
    pub version_count: u64,
    pub total_bytes: u64,
    pub content_hash: ChunkHash,
    pub updated_at: String,
    pub author: Option<String>,
    pub message: Option<String>,
}

/// Aggregated physical chunk storage metrics within a single scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkStoreStats {
    pub unique_chunks: u64,
    pub stored_bytes: u64,
}

/// Storage and deduplication statistics for a single scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeStats {
    pub scope_id: String,
    pub document_count: u64,
    pub version_count: u64,
    pub logical_bytes: u64,
    pub inline_entries: u64,
    pub inline_bytes: u64,
    pub chunk_refs: u64,
    pub chunk_ref_bytes: u64,
    pub unique_chunks: u64,
    pub stored_chunk_bytes: u64,
    pub dedup_saved_bytes: u64,
}

/// Storage abstraction for immutable, tenant-scoped content-addressed chunks.
///
/// Every operation requires `scope_id` so no backend exposes bare-hash global lookups.
#[async_trait]
pub trait ChunkStore: Send + Sync {
    /// Encoding requested by a decorator for a colocated atomic writer.
    fn compress_writes(&self) -> bool {
        false
    }

    /// Backends can opt into encoded storage without changing the plaintext
    /// contract of put_chunks or accepting unverified encoded payloads.
    async fn put_with_encoding(
        &self,
        scope: &str,
        chunks: &[ChunkPayload],
        compress: bool,
    ) -> Result<usize, StoreError> {
        if compress {
            return Err(StoreError::Internal(
                "backend does not support compressed writes".into(),
            ));
        }
        self.put_chunks(scope, chunks).await
    }

    /// Idempotently store chunks under `scope_id`. Implementations MUST deduplicate and write
    /// chunks in ascending `hash` order after verifying every input chunk. Returns the count of
    /// newly inserted chunks.
    async fn put_chunks(
        &self,
        scope_id: &str,
        chunks: &[ChunkPayload],
    ) -> Result<usize, StoreError>;

    /// Batch-fetch chunks strictly within `scope_id`. Missing hashes are omitted from the map.
    async fn get_chunks(
        &self,
        scope_id: &str,
        hashes: &[ChunkHash],
    ) -> Result<HashMap<ChunkHash, Vec<u8>>, StoreError>;

    /// Check whether `(scope_id, hash)` exists in this chunk store.
    async fn has_chunk(&self, scope_id: &str, hash: &ChunkHash) -> Result<bool, StoreError>;

    /// Return physical chunk count and stored bytes strictly within `scope_id`.
    async fn chunk_stats(&self, scope_id: &str) -> Result<ChunkStoreStats, StoreError>;
}

/// Backends that own both tables can commit a whole operation on one connection.
/// The supplied ChunkStore remains the read path and must address the same data.
#[cfg(feature = "postgres")]
#[async_trait]
pub trait AtomicWriter: Send + Sync {
    async fn save_with_encoding(
        &self,
        draft: ManifestDraft,
        chunks: &[ChunkPayload],
        compress: bool,
    ) -> Result<crate::SaveResult, StoreError> {
        if compress {
            return Err(StoreError::Internal(
                "atomic writer does not support compression".into(),
            ));
        }
        self.save(draft, chunks).await
    }

    async fn save(
        &self,
        draft: ManifestDraft,
        chunks: &[ChunkPayload],
    ) -> Result<crate::SaveResult, StoreError>;

    async fn restore(
        &self,
        scope_id: &str,
        doc_id: &str,
        target: u64,
        options: crate::SaveOptions,
    ) -> Result<Manifest, StoreError>;
}

/// Storage abstraction for append-only version manifests.
#[async_trait]
pub trait ManifestStore: Send + Sync {
    #[cfg(feature = "postgres")]
    fn atomic_writer(&self) -> Option<&dyn AtomicWriter> {
        None
    }

    /// Atomically validate `expected_version` (if set), optionally skip unchanged content
    /// (`skip_if_unchanged`), and append a new linear version (`latest + 1`) for
    /// `(scope_id, doc_id)`.
    async fn append_manifest(&self, draft: ManifestDraft) -> Result<AppendResult, StoreError>;

    /// Fetch a specific version manifest.
    async fn get_manifest(
        &self,
        scope_id: &str,
        doc_id: &str,
        version: u64,
    ) -> Result<Option<Manifest>, StoreError>;

    /// Fetch the latest version manifest for `(scope_id, doc_id)`.
    async fn get_latest_manifest(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Option<Manifest>, StoreError>;

    /// List all version summaries for `(scope_id, doc_id)` ordered by `version` ascending.
    async fn list_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Vec<VersionSummary>, StoreError>;

    /// List summaries for all documents stored under `scope_id`, ordered by `doc_id` ascending.
    async fn list_documents(&self, scope_id: &str) -> Result<Vec<DocumentSummary>, StoreError>;
}
