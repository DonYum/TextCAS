use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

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

/// Metadata for a physically stored chunk within a single scope, used by Mark-and-Sweep GC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredChunkMeta {
    pub hash: ChunkHash,
    pub size: u64,
    /// Creation timestamp as UTC `(unix_secs, subsec_nanos)`.
    pub created_at_unix: (i64, u32),
}

/// Outcome of [`ManifestMaintenance::put_manifest_exact`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportManifestOutcome {
    /// The manifest did not previously exist and was inserted.
    Inserted,
    /// An identical manifest already existed at `(scope_id, doc_id, version)` and was skipped.
    SkippedIdentical,
}

/// Retention policy for pruning old versions of a document or scope.
///
/// Semantics:
/// - Always keeps at least the latest version of every document (use `delete_document` to remove
///   an entire document).
/// - When both `retain_latest_n` and `retain_after` are specified, versions matching EITHER
///   condition are retained (union), keeping a contiguous suffix `[min_retained..=latest]` so
///   the surviving history has no interior gaps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunePolicy {
    /// Keep at least the latest `N` versions (effective floor is 1).
    pub retain_latest_n: Option<usize>,
    /// Keep versions whose `created_at` timestamp is at or after this RFC 3339 timestamp.
    pub retain_after: Option<String>,
    /// When `true`, compute prune counts without deleting any manifests.
    pub dry_run: bool,
}

/// Result of [`crate::TextCas::delete_document`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteDocumentReport {
    pub scope_id: String,
    pub doc_id: String,
    pub deleted_versions: u64,
}

/// Result of [`crate::TextCas::delete_scope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteScopeReport {
    pub scope_id: String,
    pub deleted_documents: u64,
    pub deleted_versions: u64,
    pub deleted_chunks: u64,
    pub deleted_chunk_bytes: u64,
}

/// Result of [`crate::TextCas::prune_document`] or [`crate::TextCas::prune_scope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReport {
    pub scope_id: String,
    pub doc_id: Option<String>,
    pub scanned_documents: u64,
    pub pruned_documents: u64,
    pub pruned_versions: u64,
    pub retained_versions: u64,
    pub dry_run: bool,
}

/// Configuration for scope-isolated Mark-and-Sweep GC.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcOptions {
    /// When `true`, compute reclaimable chunks without deleting any data.
    pub dry_run: bool,
    /// Grace period: unreferenced chunks younger than `min_age` are never deleted, protecting
    /// concurrent writers whose chunks have landed before their manifest commits.
    pub min_age: Duration,
}

/// Report returned by [`crate::TextCas::gc`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub scanned_manifests: u64,
    pub reachable_chunks: u64,
    pub reclaimed_chunks: u64,
    pub reclaimed_bytes: u64,
    pub dry_run: bool,
}

/// Optional lifecycle and migration extensions for [`ManifestStore`] implementations.
///
/// Kept separate from [`ManifestStore`] so append-only / read-only stores remain minimal while
/// supporting full lifecycle operations even when `ManifestStore` and `ChunkStore` are distinct
/// backends.
#[async_trait]
pub trait ManifestMaintenance: Send + Sync {
    /// Delete all version manifests for `(scope_id, doc_id)`. Returns deleted version count.
    async fn delete_document_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<u64, StoreError>;

    /// Delete all manifests across all documents strictly within `scope_id`.
    /// Returns `(deleted_documents, deleted_versions)`.
    async fn delete_scope_manifests(&self, scope_id: &str) -> Result<(u64, u64), StoreError>;

    /// Delete the specified version numbers for `(scope_id, doc_id)`.
    /// Returns the number of deleted versions.
    async fn delete_manifest_versions(
        &self,
        scope_id: &str,
        doc_id: &str,
        versions: &[u64],
    ) -> Result<u64, StoreError>;

    /// List all full manifests in `scope_id` ordered by `(doc_id, version)` ascending.
    async fn list_scope_manifests(&self, scope_id: &str) -> Result<Vec<Manifest>, StoreError>;

    /// List all full manifests for `(scope_id, doc_id)` ordered by `version` ascending.
    async fn list_doc_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Vec<Manifest>, StoreError>;

    /// Insert an exact pre-built manifest preserving its original `version`, `parent_version`,
    /// `restored_from`, `created_at`, and metadata.
    ///
    /// If `(scope_id, doc_id, version)` already exists with identical content and metadata,
    /// returns [`ImportManifestOutcome::SkippedIdentical`]. If it exists with differing content
    /// or metadata, returns [`StoreError::Integrity`].
    async fn put_manifest_exact(
        &self,
        manifest: &Manifest,
    ) -> Result<ImportManifestOutcome, StoreError>;
}

/// Optional lifecycle and GC extensions for [`ChunkStore`] implementations.
#[async_trait]
pub trait ChunkMaintenance: Send + Sync {
    /// List metadata for all chunks stored strictly within `scope_id`.
    async fn list_scope_chunks(&self, scope_id: &str) -> Result<Vec<StoredChunkMeta>, StoreError>;

    /// Delete the specified chunk hashes strictly within `scope_id`.
    ///
    /// When `created_before_unix` is `Some(cutoff)`, implementations MUST enforce inside their
    /// delete critical section that only chunks created at or before `cutoff` are removed,
    /// preventing TOCTOU races with concurrent writes.
    ///
    /// Returns `(deleted_chunks, deleted_bytes)`.
    async fn delete_chunks(
        &self,
        scope_id: &str,
        hashes: &[ChunkHash],
        created_before_unix: Option<(i64, u32)>,
    ) -> Result<(u64, u64), StoreError>;

    /// Delete all chunks strictly within `scope_id`.
    /// Returns `(deleted_chunks, deleted_bytes)`.
    async fn delete_scope_chunks(&self, scope_id: &str) -> Result<(u64, u64), StoreError>;
}

/// Unified maintenance trait automatically implemented for any backend implementing both
/// [`ManifestMaintenance`] and [`ChunkMaintenance`].
pub trait MaintenanceStore: ManifestMaintenance + ChunkMaintenance {}

impl<T: ManifestMaintenance + ChunkMaintenance> MaintenanceStore for T {}
