use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use textcas_core::{
    tree::missing_chunks, validate_identifier, validate_rfc3339_timestamp, verify_chunk,
    verify_manifest_integrity, ChunkHash, ChunkPayload, CoreError, HashAlg, Manifest,
    VersionSummary, SCHEMA_VERSION,
};

use crate::error::StoreError;
use crate::service::{SaveOptions, SaveResult};
use crate::time::{sub_duration, utc_now_rfc3339, utc_now_unix_nanos};
use crate::traits::{
    check_combined_version_continuity, collect_reachable_chunks_sync, normalize_chunks_for_write,
    AppendResult, AtomicGc, AtomicWriter, ChunkKey, ChunkMaintenance, ChunkStore, ChunkStoreStats,
    DocumentSummary, GcOptions, GcReport, ImportManifestOutcome, ManifestDraft,
    ManifestMaintenance, ManifestStore, StoredChunkMeta,
};

#[derive(Debug, Clone)]
struct StoredChunk {
    bytes: Vec<u8>,
    created_at_unix: (i64, u32),
}

#[derive(Debug, Default)]
struct Inner {
    chunks: HashMap<ChunkKey, StoredChunk>,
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

    fn identity_string(&self) -> String {
        format!("memory:{:p}", Arc::as_ptr(&self.inner))
    }
}

fn verify_manifest_in_inner(inner: &Inner, manifest: &Manifest) -> Result<(), StoreError> {
    let mut bodies = HashMap::new();
    loop {
        let keys = missing_chunks(manifest, &bodies)?;
        if keys.is_empty() {
            break;
        }
        for hash in keys {
            let key = ChunkKey::new(&manifest.scope_id, hash.clone());
            let stored = inner
                .chunks
                .get(&key)
                .ok_or_else(|| StoreError::from(CoreError::MissingChunk { hash: hash.clone() }))?;
            let decoded = crate::codec::decode(&hash, stored.bytes.clone())?;
            bodies.insert(hash, decoded);
        }
    }
    let _ = verify_manifest_integrity(manifest, &bodies)?;
    Ok(())
}

#[async_trait]
impl ChunkStore for InMemoryStore {
    fn storage_identity(&self) -> Option<String> {
        Some(self.identity_string())
    }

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
                    &crate::codec::decode(&chunk.hash, existing.bytes.clone())?,
                )?;
            }
        }

        let now = utc_now_unix_nanos();
        let mut inserted = 0usize;
        for chunk in &normalized {
            let key = ChunkKey::new(scope_id, chunk.hash.clone());
            match guard.chunks.entry(key) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(StoredChunk {
                        bytes: crate::codec::encode(&chunk.bytes, compress)?,
                        created_at_unix: now,
                    });
                    inserted += 1;
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    // Refresh timestamp on verified reuse so concurrent writers are protected by min_age.
                    e.get_mut().created_at_unix = now;
                }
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
            if let Some(stored) = guard.chunks.get(&key) {
                out.insert(hash.clone(), crate::codec::decode(hash, stored.bytes.clone())?);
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
                stored_bytes += v.bytes.len() as u64;
            }
        }
        Ok(ChunkStoreStats {
            unique_chunks,
            stored_bytes,
        })
    }
}

#[async_trait]
impl AtomicWriter for InMemoryStore {
    async fn save(&self, draft: ManifestDraft, chunks: &[ChunkPayload]) -> Result<SaveResult, StoreError> {
        self.save_with_encoding(draft, chunks, false).await
    }

    async fn save_with_encoding(
        &self,
        draft: ManifestDraft,
        chunks: &[ChunkPayload],
        compress: bool,
    ) -> Result<SaveResult, StoreError> {
        validate_identifier("scope_id", &draft.scope_id)?;
        validate_identifier("doc_id", &draft.doc_id)?;
        let normalized = normalize_chunks_for_write(chunks)?;

        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;

        let key = (draft.scope_id.clone(), draft.doc_id.clone());
        let latest_manifest = guard.manifests.get(&key).and_then(|list| list.last()).cloned();
        let latest = latest_manifest.as_ref().map(|m| m.version).unwrap_or(0);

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
                    verify_manifest_in_inner(&guard, &existing)?;
                    return Ok(SaveResult {
                        manifest: existing,
                        chunks_written: 0,
                        chunks_reused: 0,
                        unchanged: true,
                    });
                }
            }
        }

        // Verify all existing reused chunks before mutating.
        for chunk in &normalized {
            let ck = ChunkKey::new(&draft.scope_id, chunk.hash.clone());
            if let Some(existing) = guard.chunks.get(&ck) {
                let _ = verify_chunk(
                    HashAlg::Sha256,
                    &chunk.hash,
                    chunk.bytes.len() as u64,
                    &crate::codec::decode(&chunk.hash, existing.bytes.clone())?,
                )?;
            }
        }

        let version = latest + 1;
        let parent_version = if latest == 0 { None } else { Some(latest) };
        let manifest = Manifest {
            schema: SCHEMA_VERSION,
            hash_alg: draft.hash_alg,
            scope_id: draft.scope_id.clone(),
            doc_id: draft.doc_id.clone(),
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

        let now = utc_now_unix_nanos();
        let mut chunks_written = 0usize;
        for chunk in &normalized {
            let ck = ChunkKey::new(&draft.scope_id, chunk.hash.clone());
            match guard.chunks.entry(ck) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(StoredChunk {
                        bytes: crate::codec::encode(&chunk.bytes, compress)?,
                        created_at_unix: now,
                    });
                    chunks_written += 1;
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    e.get_mut().created_at_unix = now;
                }
            }
        }
        let chunks_reused = normalized.len().saturating_sub(chunks_written);
        guard.manifests.entry(key).or_default().push(manifest.clone());

        Ok(SaveResult {
            manifest,
            chunks_written,
            chunks_reused,
            unchanged: false,
        })
    }

    async fn restore(
        &self,
        scope_id: &str,
        doc_id: &str,
        target_version: u64,
        opts: SaveOptions,
    ) -> Result<Manifest, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let created_at = opts.created_at.unwrap_or_else(utc_now_rfc3339);
        validate_rfc3339_timestamp(&created_at)?;

        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;

        let key = (scope_id.to_string(), doc_id.to_string());
        let latest = guard
            .manifests
            .get(&key)
            .and_then(|l| l.last())
            .map(|m| m.version)
            .unwrap_or(0);
        if let Some(expected) = opts.expected_version {
            if latest != expected {
                return Err(StoreError::VersionConflict {
                    scope_id: scope_id.to_string(),
                    doc_id: doc_id.to_string(),
                    expected,
                    actual: latest,
                });
            }
        }
        let target = guard
            .manifests
            .get(&key)
            .and_then(|list| list.iter().find(|m| m.version == target_version))
            .cloned()
            .ok_or_else(|| StoreError::VersionNotFound {
                scope_id: scope_id.to_string(),
                doc_id: doc_id.to_string(),
                version: target_version,
            })?;
        target.validate_structure()?;
        target.validate_identity(scope_id, doc_id, Some(target_version))?;
        verify_manifest_in_inner(&guard, &target)?;

        let version = latest + 1;
        let parent_version = if latest == 0 { None } else { Some(latest) };
        let manifest = Manifest {
            schema: SCHEMA_VERSION,
            hash_alg: target.hash_alg,
            scope_id: scope_id.to_string(),
            doc_id: doc_id.to_string(),
            version,
            parent_version,
            restored_from: Some(target_version),
            created_at,
            author: opts.author,
            message: opts
                .message
                .or_else(|| Some(format!("restore version {}", target_version))),
            total_bytes: target.total_bytes,
            content_hash: target.content_hash,
            entries: target.entries,
        };
        manifest.validate_structure()?;
        guard.manifests.entry(key).or_default().push(manifest.clone());
        Ok(manifest)
    }
}

#[async_trait]
impl ManifestStore for InMemoryStore {
    fn storage_identity(&self) -> Option<String> {
        Some(self.identity_string())
    }

    fn colocated_writer(&self) -> Option<&dyn AtomicWriter> {
        Some(self)
    }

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

#[async_trait]
impl AtomicGc for InMemoryStore {
    async fn atomic_gc(&self, scope_id: &str, opts: GcOptions) -> Result<GcReport, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;

        let gc_start = utc_now_unix_nanos();
        let cutoff = if opts.min_age.is_zero() {
            None
        } else {
            Some(sub_duration(gc_start, opts.min_age))
        };

        let mut manifests = Vec::new();
        for ((s, doc_id), list) in &guard.manifests {
            if s != scope_id {
                continue;
            }
            for manifest in list {
                manifest.validate_structure()?;
                manifest.validate_identity(scope_id, doc_id, Some(manifest.version))?;
                manifests.push(manifest.clone());
            }
        }
        let scanned_manifests = manifests.len() as u64;

        let reachable = collect_reachable_chunks_sync(scope_id, &manifests, |hash| {
            let ck = ChunkKey::new(scope_id, hash.clone());
            match guard.chunks.get(&ck) {
                Some(stored) => Ok(Some(crate::codec::decode(hash, stored.bytes.clone())?)),
                None => Ok(None),
            }
        })?;

        let active_pins = crate::pins::active_pinned_hashes(scope_id);
        let mut candidates = Vec::new();
        let mut candidate_bytes = 0u64;
        for (k, stored) in &guard.chunks {
            if k.scope_id != scope_id
                || reachable.contains(&k.hash)
                || active_pins.contains(&k.hash)
            {
                continue;
            }
            if let Some(cut) = cutoff {
                if stored.created_at_unix > cut {
                    continue;
                }
            }
            candidates.push(k.clone());
            candidate_bytes += stored.bytes.len() as u64;
        }

        let reachable_chunks = reachable.len() as u64;
        if opts.dry_run {
            return Ok(GcReport {
                scanned_manifests,
                reachable_chunks,
                reclaimed_chunks: candidates.len() as u64,
                reclaimed_bytes: candidate_bytes,
                dry_run: true,
            });
        }

        let mut reclaimed_chunks = 0u64;
        let mut reclaimed_bytes = 0u64;
        for ck in candidates {
            if let Some(removed) = guard.chunks.remove(&ck) {
                reclaimed_chunks += 1;
                reclaimed_bytes += removed.bytes.len() as u64;
            }
        }

        Ok(GcReport {
            scanned_manifests,
            reachable_chunks,
            reclaimed_chunks,
            reclaimed_bytes,
            dry_run: false,
        })
    }

    async fn atomic_import(
        &self,
        target_scope: &str,
        chunks: &[ChunkPayload],
        manifests: &[Manifest],
        compress: bool,
    ) -> Result<(u64, u64, u64), StoreError> {
        validate_identifier("scope_id", target_scope)?;
        let normalized = normalize_chunks_for_write(chunks)?;
        for m in manifests {
            m.validate_structure()?;
            m.validate_identity(target_scope, &m.doc_id, Some(m.version))?;
        }

        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;

        // Pre-flight version continuity & conflict checks before mutating.
        let mut incoming_by_doc: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
        for m in manifests {
            incoming_by_doc
                .entry(m.doc_id.as_str())
                .or_default()
                .push(m.version);
        }
        for (doc_id, inc) in &incoming_by_doc {
            if let Some(existing) = guard
                .manifests
                .get(&(target_scope.to_string(), (*doc_id).to_string()))
            {
                let existing_vers: Vec<u64> = existing.iter().map(|m| m.version).collect();
                check_combined_version_continuity(target_scope, doc_id, &existing_vers, inc)?;
            }
        }
        for m in manifests {
            if let Some(list) = guard
                .manifests
                .get(&(target_scope.to_string(), m.doc_id.clone()))
            {
                if let Some(existing) = list.iter().find(|e| e.version == m.version) {
                    if existing != m {
                        return Err(StoreError::Integrity(format!(
                            "import conflict: {}/{} v{} already exists with different content or metadata",
                            target_scope, m.doc_id, m.version
                        )));
                    }
                }
            }
        }
        for chunk in &normalized {
            let ck = ChunkKey::new(target_scope, chunk.hash.clone());
            if let Some(existing) = guard.chunks.get(&ck) {
                let _ = verify_chunk(
                    HashAlg::Sha256,
                    &chunk.hash,
                    chunk.bytes.len() as u64,
                    &crate::codec::decode(&chunk.hash, existing.bytes.clone())?,
                )?;
            }
        }

        let now = utc_now_unix_nanos();
        let mut chunks_written = 0u64;
        for chunk in &normalized {
            let ck = ChunkKey::new(target_scope, chunk.hash.clone());
            match guard.chunks.entry(ck) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(StoredChunk {
                        bytes: crate::codec::encode(&chunk.bytes, compress)?,
                        created_at_unix: now,
                    });
                    chunks_written += 1;
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    e.get_mut().created_at_unix = now;
                }
            }
        }

        let mut inserted = 0u64;
        let mut skipped = 0u64;
        for m in manifests {
            let key = (target_scope.to_string(), m.doc_id.clone());
            let list = guard.manifests.entry(key).or_default();
            if list.iter().any(|e| e.version == m.version) {
                skipped += 1;
            } else {
                list.push(m.clone());
                list.sort_by_key(|e| e.version);
                inserted += 1;
            }
        }

        Ok((chunks_written, inserted, skipped))
    }
}

#[async_trait]
impl ManifestMaintenance for InMemoryStore {
    fn atomic_gc(&self) -> Option<&dyn AtomicGc> {
        Some(self)
    }

    async fn delete_document_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<u64, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let removed = guard
            .manifests
            .remove(&(scope_id.to_string(), doc_id.to_string()))
            .map(|v| v.len() as u64)
            .unwrap_or(0);
        Ok(removed)
    }

    async fn delete_scope_manifests(&self, scope_id: &str) -> Result<(u64, u64), StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let mut deleted_docs = 0u64;
        let mut deleted_versions = 0u64;
        guard.manifests.retain(|(s, _), list| {
            if s == scope_id {
                if !list.is_empty() {
                    deleted_docs += 1;
                    deleted_versions += list.len() as u64;
                }
                false
            } else {
                true
            }
        });
        Ok((deleted_docs, deleted_versions))
    }

    async fn delete_manifest_versions(
        &self,
        scope_id: &str,
        doc_id: &str,
        versions: &[u64],
    ) -> Result<u64, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        if versions.is_empty() {
            return Ok(0);
        }
        let target: HashSet<u64> = versions.iter().copied().collect();
        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let key = (scope_id.to_string(), doc_id.to_string());
        let mut deleted = 0u64;
        let remove_key = if let Some(list) = guard.manifests.get_mut(&key) {
            let before = list.len();
            list.retain(|m| !target.contains(&m.version));
            deleted = (before - list.len()) as u64;
            list.is_empty()
        } else {
            false
        };
        if remove_key {
            guard.manifests.remove(&key);
        }
        Ok(deleted)
    }

    async fn list_scope_manifests(&self, scope_id: &str) -> Result<Vec<Manifest>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let guard = self
            .inner
            .read()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let mut out = Vec::new();
        for ((s, doc_id), list) in &guard.manifests {
            if s != scope_id {
                continue;
            }
            for manifest in list {
                manifest.validate_structure()?;
                manifest.validate_identity(scope_id, doc_id, Some(manifest.version))?;
                out.push(manifest.clone());
            }
        }
        out.sort_by(|a, b| a.doc_id.cmp(&b.doc_id).then_with(|| a.version.cmp(&b.version)));
        Ok(out)
    }

    async fn list_doc_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Vec<Manifest>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let guard = self
            .inner
            .read()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let mut out = Vec::new();
        if let Some(list) = guard
            .manifests
            .get(&(scope_id.to_string(), doc_id.to_string()))
        {
            for manifest in list {
                manifest.validate_structure()?;
                manifest.validate_identity(scope_id, doc_id, Some(manifest.version))?;
                out.push(manifest.clone());
            }
        }
        out.sort_by_key(|m| m.version);
        Ok(out)
    }

    async fn put_manifest_exact(
        &self,
        manifest: &Manifest,
    ) -> Result<ImportManifestOutcome, StoreError> {
        manifest.validate_structure()?;
        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let key = (manifest.scope_id.clone(), manifest.doc_id.clone());
        let list = guard.manifests.entry(key).or_default();
        if let Some(existing) = list.iter().find(|m| m.version == manifest.version) {
            if existing == manifest {
                return Ok(ImportManifestOutcome::SkippedIdentical);
            }
            return Err(StoreError::Integrity(format!(
                "import conflict: {}/{} v{} already exists with different content or metadata",
                manifest.scope_id, manifest.doc_id, manifest.version
            )));
        }
        list.push(manifest.clone());
        list.sort_by_key(|m| m.version);
        Ok(ImportManifestOutcome::Inserted)
    }
}

#[async_trait]
impl ChunkMaintenance for InMemoryStore {
    async fn list_scope_chunks(&self, scope_id: &str) -> Result<Vec<StoredChunkMeta>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let guard = self
            .inner
            .read()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let mut out = Vec::new();
        for (k, v) in &guard.chunks {
            if k.scope_id == scope_id {
                out.push(StoredChunkMeta {
                    hash: k.hash.clone(),
                    size: v.bytes.len() as u64,
                    created_at_unix: v.created_at_unix,
                });
            }
        }
        out.sort_by(|a, b| a.hash.cmp(&b.hash));
        Ok(out)
    }

    async fn delete_chunks(
        &self,
        scope_id: &str,
        hashes: &[ChunkHash],
        created_before_unix: Option<(i64, u32)>,
    ) -> Result<(u64, u64), StoreError> {
        validate_identifier("scope_id", scope_id)?;
        if hashes.is_empty() {
            return Ok((0, 0));
        }
        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let mut deleted_chunks = 0u64;
        let mut deleted_bytes = 0u64;
        for hash in hashes {
            if crate::pins::is_protected(scope_id, hash, created_before_unix) {
                continue;
            }
            let key = ChunkKey::new(scope_id, hash.clone());
            let eligible = match guard.chunks.get(&key) {
                Some(stored) => created_before_unix
                    .map_or(true, |cutoff| stored.created_at_unix <= cutoff),
                None => false,
            };
            if eligible {
                if let Some(removed) = guard.chunks.remove(&key) {
                    deleted_chunks += 1;
                    deleted_bytes += removed.bytes.len() as u64;
                }
            }
        }
        Ok((deleted_chunks, deleted_bytes))
    }

    async fn delete_scope_chunks(&self, scope_id: &str) -> Result<(u64, u64), StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let mut guard = self
            .inner
            .write()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        let mut deleted_chunks = 0u64;
        let mut deleted_bytes = 0u64;
        guard.chunks.retain(|k, v| {
            if k.scope_id == scope_id {
                deleted_chunks += 1;
                deleted_bytes += v.bytes.len() as u64;
                false
            } else {
                true
            }
        });
        Ok((deleted_chunks, deleted_bytes))
    }
}
