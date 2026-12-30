use std::collections::HashMap;

use async_trait::async_trait;
use textcas_core::{
    ChunkHash, ChunkPayload, HashAlg, Manifest, ManifestEntry, VersionSummary,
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

/// Unversioned manifest draft handed to [`ManifestStore::append_manifest`].
///
/// The store atomically allocates the next monotonic `version` (`latest + 1`) and fills
/// `parent_version = if latest == 0 { None } else { Some(latest) }` unless explicitly set.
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
}

/// Storage abstraction for immutable, tenant-scoped content-addressed chunks.
///
/// Every operation requires `scope_id` so no backend exposes bare-hash global lookups.
#[async_trait]
pub trait ChunkStore: Send + Sync {
    /// Idempotently store chunks under `scope_id`. Returns the count of newly inserted chunks.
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
}

/// Storage abstraction for append-only version manifests.
#[async_trait]
pub trait ManifestStore: Send + Sync {
    /// Atomically append a new linear version (`latest + 1`) for `(scope_id, doc_id)`.
    async fn append_manifest(&self, draft: ManifestDraft) -> Result<Manifest, StoreError>;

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
}
