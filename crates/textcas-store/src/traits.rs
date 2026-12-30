use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use textcas_core::{
    tree::children as tree_children, verify_chunk, ChunkHash, ChunkPayload, CoreError, HashAlg,
    Manifest, ManifestEntry, VersionSummary,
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
        if let Some(previous) = unique.get(&chunk.hash) {
            crate::reuse::same_bytes(previous, &chunk.bytes)?;
        } else {
            unique.insert(chunk.hash.clone(), chunk.bytes.clone());
        }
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
    /// Local sidecar used to coordinate split-store publication with GC.
    /// Decorators around a local backend should forward this method.
    fn publication_lock_path(&self, _scope: &str) -> Option<std::path::PathBuf> {
        None
    }

    /// Optional opaque storage identity paired with [`ManifestStore::storage_identity`] so
    /// [`crate::TextCas`] can verify both traits address the same backing store.
    fn storage_identity(&self) -> Option<String> {
        None
    }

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
    /// chunks in ascending `hash` order after verifying every input chunk. On reuse verify stored plaintext
    /// and compare its exact bytes with the input before reporting success. Returns the count of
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

/// Backends that own both tables can commit a whole operation atomically.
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
    /// Local sidecar used to coordinate split-store publication with GC.
    /// Decorators around a local backend should forward this method.
    fn publication_lock_path(&self, _scope: &str) -> Option<std::path::PathBuf> {
        None
    }

    /// Optional opaque storage identity paired with [`ChunkStore::storage_identity`].
    fn storage_identity(&self) -> Option<String> {
        None
    }

    #[cfg(feature = "postgres")]
    fn atomic_writer(&self) -> Option<&dyn AtomicWriter> {
        None
    }

    /// Optional colocated atomic writer used when `ManifestStore` and `ChunkStore` share the same
    /// [`Self::storage_identity`], making chunk+manifest writes atomic with respect to GC.
    fn colocated_writer(&self) -> Option<&dyn AtomicWriter> {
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

/// Default grace period for [`GcOptions::default`] (5 minutes) to protect concurrent in-flight
/// writers from premature chunk reclamation.
pub const DEFAULT_GC_MIN_AGE: Duration = Duration::from_secs(300);

/// Options for [`crate::TextCas::delete_document_with_options`] and
/// [`crate::TextCas::delete_scope_with_options`].
///
/// Defaults to `dry_run = true` (safe preview with zero side effects).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteOptions {
    /// When `true` (default), compute deletion counts without deleting any data.
    pub dry_run: bool,
}

impl Default for DeleteOptions {
    fn default() -> Self {
        Self { dry_run: true }
    }
}

/// Retention policy for pruning old versions of a document or scope.
///
/// Semantics:
/// - Defaults to `dry_run = true` (safe preview with zero side effects).
/// - Always keeps at least the latest version of every document (use `delete_document` to remove
///   an entire document).
/// - When both `retain_latest_n` and `retain_after` are specified, versions matching EITHER
///   condition are retained (union), keeping a contiguous suffix `[min_retained..=latest]` so
///   the surviving history has no interior gaps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunePolicy {
    /// Keep at least the latest `N` versions (effective floor is 1).
    pub retain_latest_n: Option<usize>,
    /// Keep versions whose `created_at` timestamp is at or after this RFC 3339 timestamp.
    pub retain_after: Option<String>,
    /// When `true` (default), compute prune counts without deleting any manifests.
    pub dry_run: bool,
}

impl Default for PrunePolicy {
    fn default() -> Self {
        Self {
            retain_latest_n: None,
            retain_after: None,
            dry_run: true,
        }
    }
}

/// Result of [`crate::TextCas::delete_document`] / [`crate::TextCas::delete_document_with_options`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteDocumentReport {
    pub scope_id: String,
    pub doc_id: String,
    pub deleted_versions: u64,
    #[serde(default)]
    pub dry_run: bool,
}

/// Result of [`crate::TextCas::delete_scope`] / [`crate::TextCas::delete_scope_with_options`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteScopeReport {
    pub scope_id: String,
    pub deleted_documents: u64,
    pub deleted_versions: u64,
    pub deleted_chunks: u64,
    pub deleted_chunk_bytes: u64,
    #[serde(default)]
    pub dry_run: bool,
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
///
/// Defaults to `dry_run = true` and `min_age = DEFAULT_GC_MIN_AGE` (5 minutes) for safe-by-default
/// maintenance operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcOptions {
    /// When `true` (default), compute reclaimable chunks without deleting any data.
    pub dry_run: bool,
    /// Grace period: unreferenced chunks younger than `min_age` are never deleted, protecting
    /// concurrent writers whose chunks have landed before their manifest commits.
    pub min_age: Duration,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            dry_run: true,
            min_age: DEFAULT_GC_MIN_AGE,
        }
    }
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

/// Implemented by backends that own both manifests and chunks so Mark-and-Sweep GC and archive
/// import can execute atomically against concurrent writers and GC in the same scope.
#[async_trait]
pub trait AtomicGc: Send + Sync {
    async fn atomic_gc(&self, scope_id: &str, opts: GcOptions) -> Result<GcReport, StoreError>;

    /// Atomically validate conflict/chain invariants and commit all chunks and manifests of an
    /// archive import under a single transaction/lock so concurrent GC cannot reclaim in-flight
    /// chunks before manifests are published.
    ///
    /// Returns `(chunks_written, manifests_inserted, manifests_skipped)`.
    async fn atomic_import(
        &self,
        target_scope: &str,
        chunks: &[ChunkPayload],
        manifests: &[Manifest],
        compress: bool,
    ) -> Result<(u64, u64, u64), StoreError>;
}

/// Optional lifecycle and migration extensions for [`ManifestStore`] implementations.
///
/// Kept separate from [`ManifestStore`] so append-only / read-only stores remain minimal while
/// supporting full lifecycle operations even when `ManifestStore` and `ChunkStore` are distinct
/// backends.
#[async_trait]
pub trait ManifestMaintenance: Send + Sync {
    /// Optional atomic GC handle for backends owning both manifests and chunks.
    fn atomic_gc(&self) -> Option<&dyn AtomicGc> {
        None
    }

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

/// Strictly collect all reachable chunk and tree hashes for `manifests` within `scope_id`.
///
/// Fails closed if any referenced `ManifestEntry::Tree` node is missing or fails canonical
/// `textcas_core::tree::children` verification so GC never sweeps chunks when tree reachability
/// is incomplete.
pub(crate) fn collect_reachable_chunks_sync<F>(
    scope_id: &str,
    manifests: &[Manifest],
    mut load_chunk: F,
) -> Result<HashSet<ChunkHash>, StoreError>
where
    F: FnMut(&ChunkHash) -> Result<Option<Vec<u8>>, StoreError>,
{
    let mut reachable: HashSet<ChunkHash> = HashSet::new();
    let mut visited_trees: HashSet<ChunkHash> = HashSet::new();
    let mut tree_queue: VecDeque<(HashAlg, ManifestEntry)> = VecDeque::new();

    for manifest in manifests {
        manifest.validate_structure()?;
        manifest.validate_identity(scope_id, &manifest.doc_id, Some(manifest.version))?;
        for entry in &manifest.entries {
            match entry {
                ManifestEntry::Inline { .. } => {}
                ManifestEntry::Chunk { hash, .. } => {
                    reachable.insert(hash.clone());
                }
                ManifestEntry::Tree { hash, .. } => {
                    reachable.insert(hash.clone());
                    if visited_trees.insert(hash.clone()) {
                        tree_queue.push_back((manifest.hash_alg, entry.clone()));
                    }
                }
            }
        }
    }

    while let Some((alg, tree_entry)) = tree_queue.pop_front() {
        let ManifestEntry::Tree { ref hash, .. } = tree_entry else {
            continue;
        };
        let bytes = load_chunk(hash)?
            .ok_or_else(|| StoreError::from(CoreError::MissingChunk { hash: hash.clone() }))?;
        let children = tree_children(alg, &tree_entry, &bytes)?;
        for child in children {
            match child {
                ManifestEntry::Inline { .. } => {}
                ManifestEntry::Chunk { hash, .. } => {
                    reachable.insert(hash);
                }
                ManifestEntry::Tree { ref hash, .. } => {
                    reachable.insert(hash.clone());
                    if visited_trees.insert(hash.clone()) {
                        tree_queue.push_back((alg, child));
                    }
                }
            }
        }
    }

    Ok(reachable)
}

/// Verify that combining `existing_versions` and `incoming_versions` for `(scope_id, doc_id)`
/// produces a contiguous range `[min_ver..=max_ver]` with zero interior version gaps.
pub(crate) fn check_combined_version_continuity(
    scope_id: &str,
    doc_id: &str,
    existing_versions: &[u64],
    incoming_versions: &[u64],
) -> Result<(), StoreError> {
    if existing_versions.is_empty() || incoming_versions.is_empty() {
        return Ok(());
    }
    let mut combined: BTreeSet<u64> = existing_versions.iter().copied().collect();
    combined.extend(incoming_versions.iter().copied());
    let Some(&min_ver) = combined.iter().next() else {
        return Ok(());
    };
    for (idx, &v) in combined.iter().enumerate() {
        let expected = min_ver + idx as u64;
        if v != expected {
            return Err(StoreError::Integrity(format!(
                "importing {}/{} would create a version gap: missing v{} (found v{})",
                scope_id, doc_id, expected, v
            )));
        }
    }
    Ok(())
}
