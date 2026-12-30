use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use textcas_core::{
    validate_identifier, verify_chunk, ChunkHash, ChunkPayload, HashAlg, Manifest, VersionSummary,
    SCHEMA_VERSION,
};

use crate::error::StoreError;
use crate::traits::{
    normalize_chunks_for_write, AppendResult, ChunkKey, ChunkStore, ChunkStoreStats,
    DocumentSummary, ManifestDraft, ManifestStore,
};

#[derive(Debug, Default)]
struct Inner {
    chunks: HashMap<ChunkKey, Vec<u8>>,
    manifests: HashMap<(String, String), Vec<Manifest>>,
}

/// Thread-safe, tenant-scoped in-memory implementation of both [`ManifestStore`] and [`ChunkStore`].
#[derive(Debug, Clone, Default)]
pub struct InMemoryStore {
    inner: Arc<RwLock<Inner>>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ChunkStore for InMemoryStore {
    async fn put_chunks(
        &self,
        scope_id: &str,
        chunks: &[ChunkPayload],
    ) -> Result<usize, StoreError> {
        self.put_with_encoding(scope_id, chunks, false).await
    }
    async fn put_with_encoding(
        &self,
        scope_id: &str,
        chunks: &[ChunkPayload],
        compress: bool,
    ) -> Result<usize, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let normalized = normalize_chunks_for_write(chunks)?;
        if normalized.is_empty() {
            return Ok(0);
        }

        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;

        // Verify all existing chunks before mutating so corrupted records fail atomically.
        for chunk in &normalized {
            let key = ChunkKey::new(scope_id, chunk.hash.clone());
            if let Some(existing) = guard.chunks.get(&key) {
                let _ = verify_chunk(
                    HashAlg::Sha256,
                    &chunk.hash,
                    chunk.bytes.len() as u64,
                    &crate::codec::decode(&chunk.hash, existing.clone())?,
                )?;
            }
        }

        let mut inserted = 0usize;
        for chunk in &normalized {
            let key = ChunkKey::new(scope_id, chunk.hash.clone());
            if let std::collections::hash_map::Entry::Vacant(e) = guard.chunks.entry(key) {
                e.insert(crate::codec::encode(&chunk.bytes, compress)?);
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    async fn get_chunks(
        &self,
        scope_id: &str,
        hashes: &[ChunkHash],
    ) -> Result<HashMap<ChunkHash, Vec<u8>>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let guard = self
            .inner
            .read()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let mut out = HashMap::with_capacity(hashes.len());
        for hash in hashes {
            let key = ChunkKey::new(scope_id, hash.clone());
            if let Some(bytes) = guard.chunks.get(&key) {
                out.insert(hash.clone(), crate::codec::decode(hash, bytes.clone())?);
            }
        }
        Ok(out)
    }

    async fn has_chunk(&self, scope_id: &str, hash: &ChunkHash) -> Result<bool, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let guard = self
            .inner
            .read()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        Ok(guard
            .chunks
            .contains_key(&ChunkKey::new(scope_id, hash.clone())))
    }

    async fn chunk_stats(&self, scope_id: &str) -> Result<ChunkStoreStats, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let guard = self
            .inner
            .read()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let mut unique_chunks = 0u64;
        let mut stored_bytes = 0u64;
        for (k, v) in &guard.chunks {
            if k.scope_id == scope_id {
                unique_chunks += 1;
                stored_bytes += v.len() as u64;
            }
        }
        Ok(ChunkStoreStats {
            unique_chunks,
            stored_bytes,
        })
    }
}

#[async_trait]
impl ManifestStore for InMemoryStore {
    async fn append_manifest(&self, draft: ManifestDraft) -> Result<AppendResult, StoreError> {
        validate_identifier("scope_id", &draft.scope_id)?;
        validate_identifier("doc_id", &draft.doc_id)?;

        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;

        let key = (draft.scope_id.clone(), draft.doc_id.clone());
        let latest_manifest = guard.manifests.get(&key).and_then(|list| list.last());
        let latest = latest_manifest.map(|m| m.version).unwrap_or(0);

        if let Some(expected) = draft.expected_version {
            if latest != expected {
                return Err(StoreError::VersionConflict {
                    scope_id: draft.scope_id,
                    doc_id: draft.doc_id,
                    expected,
                    actual: latest,
                });
            }
        }

        if draft.skip_if_unchanged {
            if let Some(existing) = latest_manifest {
                existing.validate_structure()?;
                existing.validate_identity(&draft.scope_id, &draft.doc_id, Some(latest))?;
                if existing.hash_alg == draft.hash_alg
                    && existing.total_bytes == draft.total_bytes
                    && existing.content_hash == draft.content_hash
                {
                    return Ok(AppendResult {
                        manifest: existing.clone(),
                        unchanged: true,
                    });
                }
            }
        }

        let version = latest + 1;
        let parent_version = if latest == 0 { None } else { Some(latest) };

        let manifest = Manifest {
            schema: SCHEMA_VERSION,
            hash_alg: draft.hash_alg,
            scope_id: draft.scope_id,
            doc_id: draft.doc_id,
            version,
            parent_version,
            restored_from: draft.restored_from,
            created_at: draft.created_at,
            author: draft.author,
            message: draft.message,
            total_bytes: draft.total_bytes,
            content_hash: draft.content_hash,
            entries: draft.entries,
        };
        manifest.validate_structure()?;
        guard
            .manifests
            .entry(key)
            .or_default()
            .push(manifest.clone());
        Ok(AppendResult {
            manifest,
            unchanged: false,
        })
    }

    async fn get_manifest(
        &self,
        scope_id: &str,
        doc_id: &str,
        version: u64,
    ) -> Result<Option<Manifest>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        if version == 0 {
            return Ok(None);
        }
        let guard = self
            .inner
            .read()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let found = guard
            .manifests
            .get(&(scope_id.to_string(), doc_id.to_string()))
            .and_then(|list| list.iter().find(|m| m.version == version))
            .cloned();
        if let Some(ref manifest) = found {
            manifest.validate_structure()?;
            manifest.validate_identity(scope_id, doc_id, Some(version))?;
        }
        Ok(found)
    }

    async fn get_latest_manifest(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Option<Manifest>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let guard = self
            .inner
            .read()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let found = guard
            .manifests
            .get(&(scope_id.to_string(), doc_id.to_string()))
            .and_then(|list| list.last())
            .cloned();
        if let Some(ref manifest) = found {
            manifest.validate_structure()?;
            manifest.validate_identity(scope_id, doc_id, None)?;
        }
        Ok(found)
    }

    async fn list_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Vec<VersionSummary>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let guard = self
            .inner
            .read()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let mut summaries = Vec::new();
        if let Some(list) = guard
            .manifests
            .get(&(scope_id.to_string(), doc_id.to_string()))
        {
            for manifest in list {
                manifest.validate_structure()?;
                manifest.validate_identity(scope_id, doc_id, None)?;
                summaries.push(manifest.summary());
            }
        }
        Ok(summaries)
    }

    async fn list_documents(&self, scope_id: &str) -> Result<Vec<DocumentSummary>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let guard = self
            .inner
            .read()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let mut docs = Vec::new();
        for ((s, doc_id), list) in &guard.manifests {
            if s != scope_id {
                continue;
            }
            if let Some(latest) = list.last() {
                latest.validate_structure()?;
                latest.validate_identity(scope_id, doc_id, None)?;
                docs.push(DocumentSummary {
                    scope_id: latest.scope_id.clone(),
                    doc_id: latest.doc_id.clone(),
                    latest_version: latest.version,
                    version_count: list.len() as u64,
                    total_bytes: latest.total_bytes,
                    content_hash: latest.content_hash.clone(),
                    updated_at: latest.created_at.clone(),
                    author: latest.author.clone(),
                    message: latest.message.clone(),
                });
            }
        }
        docs.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
        Ok(docs)
    }
}
