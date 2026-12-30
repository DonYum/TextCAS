use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Write};

use serde::{Deserialize, Serialize};
use textcas_core::{
    chunk_text, execute_diff_against_text, execute_diff_with_options, plan_diff,
    plan_diff_against_text, reconstruct_text,
    tree::{children as tree_children, missing_chunks},
    validate_identifier, validate_rfc3339_timestamp, verify_manifest_integrity, ChunkConfig,
    ChunkHash, CoreError, DiffOptions, DiffResult, Manifest, ManifestEntry, VerifyReport,
    VersionSummary,
};

use crate::archive::{
    export_ndjson as archive_export_ndjson, import_ndjson as archive_import_ndjson, ExportOptions,
    ExportReport, ImportOptions, ImportReport,
};
use crate::error::StoreError;
use crate::time::{
    parse_rfc3339_to_unix_nanos, sub_duration, utc_now_rfc3339, utc_now_unix_nanos,
};
use crate::traits::{
    normalize_chunks_for_write, ChunkMaintenance, ChunkStore, DeleteDocumentReport, DeleteOptions,
    DeleteScopeReport, DocumentSummary, GcOptions, GcReport, ManifestDraft, ManifestMaintenance,
    ManifestStore, PrunePolicy, PruneReport, ScopeStats,
};

/// Optional audit metadata and concurrency controls supplied when saving or restoring a version.
#[derive(Debug, Clone, Default)]
pub struct SaveOptions {
    pub author: Option<String>,
    pub message: Option<String>,
    /// Override creation timestamp (RFC 3339 UTC). Defaults to current UTC wall clock.
    pub created_at: Option<String>,
    /// Optimistic concurrency control: require the document's current latest version to equal
    /// this value (`Some(0)` expects the document not to exist yet). `None` disables the check.
    pub expected_version: Option<u64>,
    /// When `true`, skip appending a new version if the latest version already has identical
    /// content (`hash_alg`, `total_bytes`, `content_hash`), returning the existing latest
    /// manifest with `unchanged = true`. Defaults to `false`.
    pub skip_if_unchanged: bool,
}

/// Result of [`TextCas::save_version`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveResult {
    pub manifest: Manifest,
    pub chunks_written: usize,
    pub chunks_reused: usize,
    pub unchanged: bool,
}

/// Result of [`TextCas::get_version`] / [`TextCas::get_latest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetResult {
    pub manifest: Manifest,
    pub text: String,
}

/// High-level storage-agnostic TextCAS service combining `textcas-core` with pluggable
/// [`ManifestStore`] and [`ChunkStore`] backends.
#[derive(Debug, Clone)]
pub struct TextCas<M, C> {
    manifests: M,
    chunks: C,
    chunk_config: ChunkConfig,
}

impl<M, C> TextCas<M, C>
where
    M: ManifestStore,
    C: ChunkStore,
{
    pub fn new(manifests: M, chunks: C) -> Self {
        Self {
            manifests,
            chunks,
            chunk_config: ChunkConfig::default(),
        }
    }

    pub fn with_chunk_config(mut self, chunk_config: ChunkConfig) -> Self {
        self.chunk_config = chunk_config;
        self
    }

    fn publication_paths(&self, scope: &str) -> Vec<std::path::PathBuf> {
        [
            self.manifests.publication_lock_path(scope),
            self.chunks.publication_lock_path(scope),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    pub(crate) async fn guard_publication(
        &self,
        scope: &str,
    ) -> Result<Vec<crate::file_lock::OsFileLock>, StoreError> {
        crate::file_lock::publication_locks(self.publication_paths(scope), false)
            .await?
            .ok_or_else(|| StoreError::Internal("publication lock unavailable".into()))
    }

    pub fn manifest_store(&self) -> &M {
        &self.manifests
    }

    pub fn chunk_store(&self) -> &C {
        &self.chunks
    }

    /// Chunk `text`, persist new chunks scoped to `scope_id`, and append a new immutable version.
    pub async fn save_version(
        &self,
        scope_id: &str,
        doc_id: &str,
        text: &str,
        opts: SaveOptions,
    ) -> Result<SaveResult, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let created_at = opts.created_at.unwrap_or_else(utc_now_rfc3339);
        validate_rfc3339_timestamp(&created_at)?;

        let chunked = chunk_text(text, &self.chunk_config);

        let draft = ManifestDraft {
            hash_alg: self.chunk_config.hash_alg,
            scope_id: scope_id.to_string(),
            doc_id: doc_id.to_string(),
            restored_from: None,
            created_at,
            author: opts.author,
            message: opts.message,
            total_bytes: chunked.total_bytes,
            content_hash: chunked.content_hash,
            entries: chunked.entries,
            expected_version: opts.expected_version,
            skip_if_unchanged: opts.skip_if_unchanged,
        };

        #[cfg(feature = "postgres")]
        if let Some(writer) = self.manifests.atomic_writer() {
            return writer
                .save_with_encoding(draft, &chunked.chunks, self.chunks.compress_writes())
                .await;
        }
        if self.manifests.storage_identity().is_some()
            && self.manifests.storage_identity() == self.chunks.storage_identity()
        {
            if let Some(writer) = self.manifests.colocated_writer() {
                return writer
                    .save_with_encoding(draft, &chunked.chunks, self.chunks.compress_writes())
                    .await;
            }
        }

        // Pre-check `expected_version` / `skip_if_unchanged` before writing chunks so obvious
        // conflicts do not leave orphan chunks and unchanged saves avoid unnecessary chunk I/O.
        // Both invariants are still enforced atomically inside `ManifestStore::append_manifest`.
        if opts.expected_version.is_some() || opts.skip_if_unchanged {
            let latest = self.manifests.get_latest_manifest(scope_id, doc_id).await?;
            let actual = latest.as_ref().map(|m| m.version).unwrap_or(0);
            if let Some(expected) = opts.expected_version {
                if actual != expected {
                    return Err(StoreError::VersionConflict {
                        scope_id: scope_id.to_string(),
                        doc_id: doc_id.to_string(),
                        expected,
                        actual,
                    });
                }
            }
            if opts.skip_if_unchanged {
                if let Some(existing) = latest {
                    existing.validate_structure()?;
                    existing.validate_identity(scope_id, doc_id, None)?;
                    if existing.hash_alg == self.chunk_config.hash_alg
                        && existing.total_bytes == draft.total_bytes
                        && existing.content_hash == draft.content_hash
                    {
                        // Verify the returned manifest and all referenced chunks before
                        // reporting `unchanged = true`, performing zero writes.
                        self.verify_manifest_chunks(scope_id, &existing).await?;
                        return Ok(SaveResult {
                            manifest: existing,
                            chunks_written: 0,
                            chunks_reused: 0,
                            unchanged: true,
                        });
                    }
                }
            }
        }

        let normalized_chunks = normalize_chunks_for_write(&chunked.chunks)?;
        let unique_chunk_count = normalized_chunks.len();
        // Pin all chunk/tree hashes from before writing chunks through manifest publication so
        // split-backend GC (even at `min_age == 0`) cannot reclaim newly written or reused chunks
        // while `append_manifest` is still in flight.
        let _publication = self.guard_publication(scope_id).await?;
        let _write_pin = crate::pins::WritePinGuard::acquire(
            scope_id,
            normalized_chunks.iter().map(|c| c.hash.clone()),
        );
        let chunks_written = if normalized_chunks.is_empty() {
            0
        } else {
            self.chunks.put_chunks(scope_id, &normalized_chunks).await?
        };
        let chunks_reused = unique_chunk_count.saturating_sub(chunks_written);

        let appended = self.manifests.append_manifest(draft).await?;
        if appended.unchanged {
            appended.manifest.validate_structure()?;
            appended
                .manifest
                .validate_identity(scope_id, doc_id, None)?;
            self.verify_manifest_chunks(scope_id, &appended.manifest)
                .await?;
        }

        Ok(SaveResult {
            manifest: appended.manifest,
            chunks_written,
            chunks_reused,
            unchanged: appended.unchanged,
        })
    }

    /// Fetch a specific version manifest without loading its chunk bodies.
    pub async fn get_manifest(
        &self,
        scope_id: &str,
        doc_id: &str,
        version: u64,
    ) -> Result<Manifest, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let manifest = self
            .manifests
            .get_manifest(scope_id, doc_id, version)
            .await?
            .ok_or_else(|| StoreError::VersionNotFound {
                scope_id: scope_id.to_string(),
                doc_id: doc_id.to_string(),
                version,
            })?;
        manifest.validate_structure()?;
        manifest.validate_identity(scope_id, doc_id, Some(version))?;
        Ok(manifest)
    }

    /// Fetch and reconstruct a specific version, verifying chunk integrity and `content_hash`.
    pub async fn get_version(
        &self,
        scope_id: &str,
        doc_id: &str,
        version: u64,
    ) -> Result<GetResult, StoreError> {
        let manifest = self.get_manifest(scope_id, doc_id, version).await?;
        let text = self.reconstruct_for_manifest(scope_id, &manifest).await?;
        Ok(GetResult { manifest, text })
    }

    /// Fetch the latest version manifest without loading its chunk bodies.
    pub async fn get_latest_manifest(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Manifest, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let manifest = self
            .manifests
            .get_latest_manifest(scope_id, doc_id)
            .await?
            .ok_or_else(|| StoreError::DocumentNotFound {
                scope_id: scope_id.to_string(),
                doc_id: doc_id.to_string(),
            })?;
        manifest.validate_structure()?;
        manifest.validate_identity(scope_id, doc_id, None)?;
        Ok(manifest)
    }

    /// Fetch and reconstruct the latest version of `(scope_id, doc_id)`.
    pub async fn get_latest(&self, scope_id: &str, doc_id: &str) -> Result<GetResult, StoreError> {
        let manifest = self.get_latest_manifest(scope_id, doc_id).await?;
        let text = self.reconstruct_for_manifest(scope_id, &manifest).await?;
        Ok(GetResult { manifest, text })
    }

    /// List all version summaries for `(scope_id, doc_id)` ordered by `version` ascending.
    pub async fn list_versions(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Vec<VersionSummary>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let summaries = self.manifests.list_manifests(scope_id, doc_id).await?;
        for s in &summaries {
            if s.scope_id != scope_id {
                return Err(StoreError::from(CoreError::ManifestIdentityMismatch {
                    field: "scope_id",
                    expected: scope_id.to_string(),
                    actual: s.scope_id.clone(),
                }));
            }
            if s.doc_id != doc_id {
                return Err(StoreError::from(CoreError::ManifestIdentityMismatch {
                    field: "doc_id",
                    expected: doc_id.to_string(),
                    actual: s.doc_id.clone(),
                }));
            }
        }
        Ok(summaries)
    }

    /// List all documents within `scope_id`, ordered by `doc_id` ascending.
    pub async fn list_documents(&self, scope_id: &str) -> Result<Vec<DocumentSummary>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let docs = self.manifests.list_documents(scope_id).await?;
        for doc in &docs {
            if doc.scope_id != scope_id {
                return Err(StoreError::from(CoreError::ManifestIdentityMismatch {
                    field: "scope_id",
                    expected: scope_id.to_string(),
                    actual: doc.scope_id.clone(),
                }));
            }
        }
        Ok(docs)
    }

    /// Compute storage and deduplication statistics for `scope_id`.
    pub async fn stats(&self, scope_id: &str) -> Result<ScopeStats, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let docs = self.list_documents(scope_id).await?;
        let chunk_stats = self.chunks.chunk_stats(scope_id).await?;

        let mut version_count = 0u64;
        let mut logical_bytes = 0u64;
        let mut inline_entries = 0u64;
        let mut inline_bytes = 0u64;
        let mut chunk_refs = 0u64;
        let mut chunk_ref_bytes = 0u64;

        for doc in &docs {
            let versions = self.list_versions(scope_id, &doc.doc_id).await?;
            for summary in versions {
                let manifest = self
                    .get_manifest(scope_id, &doc.doc_id, summary.version)
                    .await?;
                version_count += 1;
                logical_bytes += manifest.total_bytes;
                for entry in &manifest.entries {
                    match entry {
                        ManifestEntry::Inline { text } => {
                            inline_entries += 1;
                            inline_bytes += text.len() as u64;
                        }
                        ManifestEntry::Chunk { size, .. } | ManifestEntry::Tree { size, .. } => {
                            chunk_refs += 1;
                            chunk_ref_bytes += *size;
                        }
                    }
                }
            }
        }

        let dedup_saved_bytes = chunk_ref_bytes.saturating_sub(chunk_stats.stored_bytes);
        Ok(ScopeStats {
            scope_id: scope_id.to_string(),
            document_count: docs.len() as u64,
            version_count,
            logical_bytes,
            inline_entries,
            inline_bytes,
            chunk_refs,
            chunk_ref_bytes,
            unique_chunks: chunk_stats.unique_chunks,
            stored_chunk_bytes: chunk_stats.stored_bytes,
            dedup_saved_bytes,
        })
    }

    /// Compute a two-stage diff between `old_version` and `new_version` using default
    /// [`DiffOptions`].
    ///
    /// Unchanged chunks are skipped in Stage 1 and never fetched from [`ChunkStore`].
    pub async fn diff(
        &self,
        scope_id: &str,
        doc_id: &str,
        old_version: u64,
        new_version: u64,
    ) -> Result<DiffResult, StoreError> {
        self.diff_with_options(
            scope_id,
            doc_id,
            old_version,
            new_version,
            &DiffOptions::default(),
        )
        .await
    }

    /// Compute a two-stage diff between `old_version` and `new_version` with configurable
    /// [`DiffOptions`] (context line folding and inline word/CJK diff spans).
    ///
    /// Unchanged chunks are skipped in Stage 1 and never fetched from [`ChunkStore`].
    pub async fn diff_with_options(
        &self,
        scope_id: &str,
        doc_id: &str,
        old_version: u64,
        new_version: u64,
        options: &DiffOptions,
    ) -> Result<DiffResult, StoreError> {
        let old_manifest = self.get_manifest(scope_id, doc_id, old_version).await?;
        let new_manifest = self.get_manifest(scope_id, doc_id, new_version).await?;

        let plan = plan_diff(&old_manifest, &new_manifest)?;
        let chunks = self
            .resolve_chunks(scope_id, |map| {
                plan.missing_hashes(old_manifest.hash_alg, map)
            })
            .await?;

        Ok(execute_diff_with_options(
            &old_manifest,
            &new_manifest,
            &plan,
            &chunks,
            options,
        )?)
    }

    /// Compute a two-stage diff between a stored version (or latest when `base_version` is
    /// `None`) and an unpersisted `draft_text`, without persisting any chunks or versions.
    ///
    /// Unchanged chunks are skipped in Stage 1 and never fetched from [`ChunkStore`].
    pub async fn diff_against_text(
        &self,
        scope_id: &str,
        doc_id: &str,
        base_version: Option<u64>,
        draft_text: &str,
        options: &DiffOptions,
    ) -> Result<DiffResult, StoreError> {
        let base_manifest = match base_version {
            Some(v) => self.get_manifest(scope_id, doc_id, v).await?,
            None => self.get_latest_manifest(scope_id, doc_id).await?,
        };

        let mut chunk_cfg = self.chunk_config;
        chunk_cfg.hash_alg = base_manifest.hash_alg;

        let plan = plan_diff_against_text(&base_manifest, draft_text, &chunk_cfg)?;
        let chunks = self
            .resolve_chunks(scope_id, |map| {
                plan.missing_hashes(base_manifest.hash_alg, map)
            })
            .await?;

        Ok(execute_diff_against_text(
            &base_manifest,
            draft_text,
            &plan,
            &chunks,
            options,
        )?)
    }

    /// Restore any historical `target_version` by verifying its chunks and appending a NEW
    /// immutable version reusing the target's entries (`restored_from = Some(target_version)`).
    pub async fn restore(
        &self,
        scope_id: &str,
        doc_id: &str,
        target_version: u64,
        opts: SaveOptions,
    ) -> Result<Manifest, StoreError> {
        #[cfg(feature = "postgres")]
        if let Some(writer) = self.manifests.atomic_writer() {
            return writer.restore(scope_id, doc_id, target_version, opts).await;
        }
        if self.manifests.storage_identity().is_some()
            && self.manifests.storage_identity() == self.chunks.storage_identity()
        {
            if let Some(writer) = self.manifests.colocated_writer() {
                return writer.restore(scope_id, doc_id, target_version, opts).await;
            }
        }

        let created_at = opts.created_at.unwrap_or_else(utc_now_rfc3339);
        validate_rfc3339_timestamp(&created_at)?;

        let target = self.get_manifest(scope_id, doc_id, target_version).await?;
        let _publication = self.guard_publication(scope_id).await?;
        let direct_hashes: Vec<ChunkHash> = target
            .entries
            .iter()
            .filter_map(|e| match e {
                ManifestEntry::Inline { .. } => None,
                ManifestEntry::Chunk { hash, .. } | ManifestEntry::Tree { hash, .. } => {
                    Some(hash.clone())
                }
            })
            .collect();
        let _direct_pin = crate::pins::WritePinGuard::acquire(scope_id, direct_hashes);
        // Verify all referenced chunks are intact before recording the restored version.
        let chunks = self
            .resolve_chunks(scope_id, |map| missing_chunks(&target, map))
            .await?;
        let _all_pin = crate::pins::WritePinGuard::acquire(scope_id, chunks.keys().cloned());
        let _ = verify_manifest_integrity(&target, &chunks)?;

        let message = opts
            .message
            .or_else(|| Some(format!("restore version {}", target_version)));

        let draft = ManifestDraft {
            hash_alg: target.hash_alg,
            scope_id: scope_id.to_string(),
            doc_id: doc_id.to_string(),
            restored_from: Some(target_version),
            created_at,
            author: opts.author,
            message,
            total_bytes: target.total_bytes,
            content_hash: target.content_hash,
            entries: target.entries,
            expected_version: opts.expected_version,
            skip_if_unchanged: false,
        };

        let appended = self.manifests.append_manifest(draft).await?;
        Ok(appended.manifest)
    }

    /// Verify full structural, referential (`parent_version` / `restored_from` within the
    /// retained suffix), and cryptographic integrity of a stored version.
    pub async fn verify(
        &self,
        scope_id: &str,
        doc_id: &str,
        version: u64,
    ) -> Result<VerifyReport, StoreError> {
        let manifest = self.get_manifest(scope_id, doc_id, version).await?;
        let versions = self.list_versions(scope_id, doc_id).await?;
        let min_retained = versions
            .first()
            .map(|s| s.version)
            .unwrap_or(manifest.version);
        self.verify_manifest_references(scope_id, doc_id, &manifest, min_retained)
            .await?;
        let chunks = self
            .resolve_chunks(scope_id, |map| missing_chunks(&manifest, map))
            .await?;
        Ok(verify_manifest_integrity(&manifest, &chunks)?)
    }

    /// Verify version chain continuity (`min_retained..=latest`, zero interior gaps),
    /// retained manifest references, and cryptographic integrity for every version of
    /// `(scope_id, doc_id)`.
    pub async fn verify_document(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Vec<VerifyReport>, StoreError> {
        let versions = self.list_versions(scope_id, doc_id).await?;
        if versions.is_empty() {
            return Err(StoreError::DocumentNotFound {
                scope_id: scope_id.to_string(),
                doc_id: doc_id.to_string(),
            });
        }
        let min_retained = versions[0].version;
        for (idx, summary) in versions.iter().enumerate() {
            let expected = min_retained + (idx as u64);
            if summary.version != expected {
                return Err(StoreError::Integrity(format!(
                    "missing version v{} in history of {}/{} (found v{})",
                    expected, scope_id, doc_id, summary.version
                )));
            }
        }
        let mut reports = Vec::with_capacity(versions.len());
        for summary in versions {
            let manifest = self.get_manifest(scope_id, doc_id, summary.version).await?;
            self.verify_manifest_references(scope_id, doc_id, &manifest, min_retained)
                .await?;
            let chunks = self
                .resolve_chunks(scope_id, |map| missing_chunks(&manifest, map))
                .await?;
            reports.push(verify_manifest_integrity(&manifest, &chunks)?);
        }
        Ok(reports)
    }

    /// Verify every version of every document stored under `scope_id`.
    pub async fn verify_scope(&self, scope_id: &str) -> Result<Vec<VerifyReport>, StoreError> {
        let docs = self.list_documents(scope_id).await?;
        let mut reports = Vec::new();
        for doc in docs {
            reports.extend(self.verify_document(scope_id, &doc.doc_id).await?);
        }
        Ok(reports)
    }

    async fn verify_manifest_references(
        &self,
        scope_id: &str,
        doc_id: &str,
        manifest: &Manifest,
        min_retained: u64,
    ) -> Result<(), StoreError> {
        if let Some(pv) = manifest.parent_version {
            if pv >= min_retained
                && self
                    .manifests
                    .get_manifest(scope_id, doc_id, pv)
                    .await?
                    .is_none()
            {
                return Err(StoreError::Integrity(format!(
                    "dangling parent_version v{} referenced by {}/{} v{}",
                    pv, scope_id, doc_id, manifest.version
                )));
            }
        }
        if let Some(rf) = manifest.restored_from {
            if rf >= min_retained
                && self
                    .manifests
                    .get_manifest(scope_id, doc_id, rf)
                    .await?
                    .is_none()
            {
                return Err(StoreError::Integrity(format!(
                    "dangling restored_from v{} referenced by {}/{} v{}",
                    rf, scope_id, doc_id, manifest.version
                )));
            }
        }
        Ok(())
    }

    async fn verify_manifest_chunks(
        &self,
        scope_id: &str,
        manifest: &Manifest,
    ) -> Result<(), StoreError> {
        let chunks = self
            .resolve_chunks(scope_id, |map| missing_chunks(manifest, map))
            .await?;
        let _ = verify_manifest_integrity(manifest, &chunks)?;
        Ok(())
    }

    async fn reconstruct_for_manifest(
        &self,
        scope_id: &str,
        manifest: &Manifest,
    ) -> Result<String, StoreError> {
        let chunks = self
            .resolve_chunks(scope_id, |map| missing_chunks(manifest, map))
            .await?;
        Ok(reconstruct_text(manifest, &chunks)?)
    }

    async fn resolve_chunks(
        &self,
        scope: &str,
        next: impl Fn(&HashMap<ChunkHash, Vec<u8>>) -> Result<Vec<ChunkHash>, CoreError>,
    ) -> Result<HashMap<ChunkHash, Vec<u8>>, StoreError> {
        let mut bodies = HashMap::new();
        loop {
            let keys = next(&bodies)?;
            if keys.is_empty() {
                return Ok(bodies);
            }
            let fetched = self.chunks.get_chunks(scope, &keys).await?;
            if let Some(hash) = keys.into_iter().find(|key| !fetched.contains_key(key)) {
                return Err(CoreError::MissingChunk { hash }.into());
            }
            bodies.extend(fetched);
        }
    }
}

struct ParsedPrunePolicy {
    retain_latest_n: Option<usize>,
    retain_after_unix: Option<(i64, u32)>,
}

fn validate_and_parse_prune_policy(policy: &PrunePolicy) -> Result<ParsedPrunePolicy, StoreError> {
    if policy.retain_latest_n.is_none() && policy.retain_after.is_none() {
        return Err(StoreError::InvalidArgument(
            "prune policy requires at least one of retain_latest_n or retain_after".to_string(),
        ));
    }
    let retain_after_unix = match policy.retain_after.as_deref() {
        Some(ts) => Some(parse_rfc3339_to_unix_nanos(ts)?),
        None => None,
    };
    Ok(ParsedPrunePolicy {
        retain_latest_n: policy.retain_latest_n,
        retain_after_unix,
    })
}

fn select_versions_to_prune(
    versions: &[VersionSummary],
    retain_latest_n: Option<usize>,
    retain_after_unix: Option<(i64, u32)>,
) -> Result<Vec<u64>, StoreError> {
    if versions.len() <= 1 {
        return Ok(Vec::new());
    }

    // Always retain at least the latest version (keep-latest floor).
    let mut keep_from_idx = versions.len() - 1;

    if let Some(n) = retain_latest_n {
        let effective_n = n.max(1);
        let n_idx = versions.len().saturating_sub(effective_n);
        keep_from_idx = keep_from_idx.min(n_idx);
    }

    if let Some(cutoff) = retain_after_unix {
        for (idx, summary) in versions.iter().enumerate() {
            let created_unix = parse_rfc3339_to_unix_nanos(&summary.created_at)?;
            if created_unix >= cutoff {
                keep_from_idx = keep_from_idx.min(idx);
                break;
            }
        }
    }

    Ok(versions[..keep_from_idx].iter().map(|v| v.version).collect())
}

impl<M, C> TextCas<M, C>
where
    M: ManifestStore + ManifestMaintenance,
    C: ChunkStore + ChunkMaintenance,
{
    /// Delete all version manifests for `(scope_id, doc_id)`.
    ///
    /// Referenced chunks are NOT deleted immediately because other documents in the same scope
    /// may share them; run [`Self::gc`] to safely reclaim unreferenced chunks.
    pub async fn delete_document(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<DeleteDocumentReport, StoreError> {
        self.delete_document_with_options(scope_id, doc_id, DeleteOptions { dry_run: false })
            .await
    }

    /// Delete (or preview deletion of) all version manifests for `(scope_id, doc_id)`.
    pub async fn delete_document_with_options(
        &self,
        scope_id: &str,
        doc_id: &str,
        opts: DeleteOptions,
    ) -> Result<DeleteDocumentReport, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        if opts.dry_run {
            let versions = self.list_versions(scope_id, doc_id).await?;
            if versions.is_empty() {
                return Err(StoreError::DocumentNotFound {
                    scope_id: scope_id.to_string(),
                    doc_id: doc_id.to_string(),
                });
            }
            return Ok(DeleteDocumentReport {
                scope_id: scope_id.to_string(),
                doc_id: doc_id.to_string(),
                deleted_versions: versions.len() as u64,
                dry_run: true,
            });
        }
        let deleted_versions = self
            .manifests
            .delete_document_manifests(scope_id, doc_id)
            .await?;
        if deleted_versions == 0 {
            return Err(StoreError::DocumentNotFound {
                scope_id: scope_id.to_string(),
                doc_id: doc_id.to_string(),
            });
        }
        Ok(DeleteDocumentReport {
            scope_id: scope_id.to_string(),
            doc_id: doc_id.to_string(),
            deleted_versions,
            dry_run: false,
        })
    }

    /// Delete every document manifest and every chunk strictly within `scope_id`.
    ///
    /// Manifests are removed before chunks so an interrupted deletion never leaves a live
    /// manifest pointing to missing chunks. Other scopes are never read or modified.
    pub async fn delete_scope(&self, scope_id: &str) -> Result<DeleteScopeReport, StoreError> {
        self.delete_scope_with_options(scope_id, DeleteOptions { dry_run: false })
            .await
    }

    /// Delete (or preview deletion of) every document manifest and every chunk strictly within
    /// `scope_id`.
    pub async fn delete_scope_with_options(
        &self,
        scope_id: &str,
        opts: DeleteOptions,
    ) -> Result<DeleteScopeReport, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        if opts.dry_run {
            let docs = self.list_documents(scope_id).await?;
            let deleted_documents = docs.len() as u64;
            let deleted_versions: u64 = docs.iter().map(|d| d.version_count).sum();
            let chunk_stats = self.chunks.chunk_stats(scope_id).await?;
            return Ok(DeleteScopeReport {
                scope_id: scope_id.to_string(),
                deleted_documents,
                deleted_versions,
                deleted_chunks: chunk_stats.unique_chunks,
                deleted_chunk_bytes: chunk_stats.stored_bytes,
                dry_run: true,
            });
        }
        let (deleted_documents, deleted_versions) =
            self.manifests.delete_scope_manifests(scope_id).await?;
        let (deleted_chunks, deleted_chunk_bytes) =
            self.chunks.delete_scope_chunks(scope_id).await?;
        Ok(DeleteScopeReport {
            scope_id: scope_id.to_string(),
            deleted_documents,
            deleted_versions,
            deleted_chunks,
            deleted_chunk_bytes,
            dry_run: false,
        })
    }

    /// Prune old versions of a single document `(scope_id, doc_id)` according to `policy`.
    ///
    /// Always keeps at least the latest version and uses union semantics when both
    /// `retain_latest_n` and `retain_after` are specified.
    pub async fn prune_document(
        &self,
        scope_id: &str,
        doc_id: &str,
        policy: &PrunePolicy,
    ) -> Result<PruneReport, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let parsed = validate_and_parse_prune_policy(policy)?;

        let versions = self.list_versions(scope_id, doc_id).await?;
        if versions.is_empty() {
            return Err(StoreError::DocumentNotFound {
                scope_id: scope_id.to_string(),
                doc_id: doc_id.to_string(),
            });
        }

        let to_delete = select_versions_to_prune(
            &versions,
            parsed.retain_latest_n,
            parsed.retain_after_unix,
        )?;
        let pruned_versions = if policy.dry_run || to_delete.is_empty() {
            to_delete.len() as u64
        } else {
            self.manifests
                .delete_manifest_versions(scope_id, doc_id, &to_delete)
                .await?
        };
        let retained_versions = (versions.len() as u64).saturating_sub(pruned_versions);

        Ok(PruneReport {
            scope_id: scope_id.to_string(),
            doc_id: Some(doc_id.to_string()),
            scanned_documents: 1,
            pruned_documents: u64::from(pruned_versions > 0),
            pruned_versions,
            retained_versions,
            dry_run: policy.dry_run,
        })
    }

    /// Prune old versions across every document strictly within `scope_id` according to `policy`.
    pub async fn prune_scope(
        &self,
        scope_id: &str,
        policy: &PrunePolicy,
    ) -> Result<PruneReport, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let parsed = validate_and_parse_prune_policy(policy)?;

        let docs = self.list_documents(scope_id).await?;
        let mut pruned_documents = 0u64;
        let mut pruned_versions = 0u64;
        let mut retained_versions = 0u64;

        for doc in &docs {
            let versions = self.list_versions(scope_id, &doc.doc_id).await?;
            let to_delete = select_versions_to_prune(
                &versions,
                parsed.retain_latest_n,
                parsed.retain_after_unix,
            )?;
            let deleted = if policy.dry_run || to_delete.is_empty() {
                to_delete.len() as u64
            } else {
                self.manifests
                    .delete_manifest_versions(scope_id, &doc.doc_id, &to_delete)
                    .await?
            };
            if deleted > 0 {
                pruned_documents += 1;
            }
            pruned_versions += deleted;
            retained_versions += (versions.len() as u64).saturating_sub(deleted);
        }

        Ok(PruneReport {
            scope_id: scope_id.to_string(),
            doc_id: None,
            scanned_documents: docs.len() as u64,
            pruned_documents,
            pruned_versions,
            retained_versions,
            dry_run: policy.dry_run,
        })
    }

    /// Scope-isolated **Mark-and-Sweep GC**.
    ///
    /// Safety invariants:
    /// 1. Only inspects chunks and manifests strictly inside `scope_id`.
    /// 2. For unified backends (`InMemoryStore`, `FsStore`, `SqliteStore`, `PostgresStore`), runs
    ///    mark, strict tree verification, and sweep atomically under a scope-level write barrier
    ///    so concurrent writers reusing old orphan chunks cannot race with sweep even at
    ///    `min_age == 0`.
    /// 3. Strictly verifies every `ManifestEntry::Tree` node via `textcas_core::tree::children`;
    ///    any missing or corrupted tree node aborts GC with zero deletions.
    /// 4. Respects `opts.min_age`: unreferenced chunks newer than `gc_start - opts.min_age` are
    ///    never reclaimed, protecting concurrent in-flight writes whose manifests have not yet
    ///    committed.
    /// 5. When `opts.dry_run == true`, performs zero writes/deletes.
    pub async fn gc(&self, scope_id: &str, opts: GcOptions) -> Result<GcReport, StoreError> {
        validate_identifier("scope_id", scope_id)?;

        // Fast & strictly atomic path when manifests and chunks live in the same backend.
        if let (Some(m_id), Some(c_id), Some(atomic)) = (
            self.manifests.storage_identity(),
            self.chunks.storage_identity(),
            self.manifests.atomic_gc(),
        ) {
            if m_id == c_id {
                return atomic.atomic_gc(scope_id, opts).await;
            }
        }

        // Take the publication locks before marking and keep them until
        // delete_chunks returns. A busy scope is deferred, never waited on:
        // a writer may itself be awaiting this GC in a callback. Opaque
        // chunk adapters must forward publication_lock_path to participate.
        let _publication = if opts.dry_run || self.chunks.publication_lock_path(scope_id).is_none() {
            Vec::new()
        } else {
            match crate::file_lock::publication_locks(self.publication_paths(scope_id), true).await? {
                Some(locks) => locks,
                None => {
                    let live = self.manifests.list_scope_manifests(scope_id).await?;
                    let reachable = self.collect_reachable_chunks_async(scope_id, &live).await?;
                    return Ok(GcReport {
                        scanned_manifests: live.len() as u64,
                        reachable_chunks: reachable.len() as u64,
                        reclaimed_chunks: 0,
                        reclaimed_bytes: 0,
                        dry_run: false,
                    });
                }
            }
        };

        // Split-backend fallback (`M != C`):
        // 1. Snapshot candidate chunks first.
        // 2. Anchor `sweep_cutoff` strictly BEFORE mark phase (always `Some(...)`, never `None`
        //    even when `min_age == 0`) so any concurrent writer that calls `put_chunks` (which
        //    refreshes chunk mtime / created_at) AFTER chunk snapshot and BEFORE `delete_chunks`
        //    is protected atomically by the chunk store's timestamp check.
        // 3. Mark manifests with strict tree verification, re-check manifests right before sweep,
        //    and delete only chunks still older than `sweep_cutoff`.
        let stored_chunks = self.chunks.list_scope_chunks(scope_id).await?;
        let gc_mark_start = utc_now_unix_nanos();
        let sweep_cutoff = if opts.min_age.is_zero() {
            let max_seen = stored_chunks
                .iter()
                .map(|c| c.created_at_unix)
                .max()
                .unwrap_or((i64::MIN, 0));
            gc_mark_start.max(max_seen)
        } else {
            sub_duration(gc_mark_start, opts.min_age)
        };
        // Register active GC BEFORE scanning manifests so any in-flight split-backend writer
        // (paused between chunk write and manifest commit, or starting concurrently) is tracked
        // and protected through the end of sweep.
        let gc_guard = crate::pins::GcGuard::enter(scope_id, sweep_cutoff);

        let manifests = self.manifests.list_scope_manifests(scope_id).await?;
        let scanned_manifests = manifests.len() as u64;
        let reachable = self
            .collect_reachable_chunks_async(scope_id, &manifests)
            .await?;
        let pinned = crate::pins::protected_hashes(scope_id, gc_guard.cutoff());

        let mut candidates = Vec::new();
        let mut candidate_bytes = 0u64;
        for chunk in &stored_chunks {
            if reachable.contains(&chunk.hash) || pinned.contains(&chunk.hash) {
                continue;
            }
            if chunk.created_at_unix > sweep_cutoff {
                continue;
            }
            candidates.push(chunk.hash.clone());
            candidate_bytes += chunk.size;
        }

        let reachable_chunks = reachable.len() as u64;
        if opts.dry_run || candidates.is_empty() {
            return Ok(GcReport {
                scanned_manifests,
                reachable_chunks,
                reclaimed_chunks: candidates.len() as u64,
                reclaimed_bytes: candidate_bytes,
                dry_run: opts.dry_run,
            });
        }

        // Double-check live manifests and active write pins immediately before sweep in
        // split-backend mode so any concurrent writer preserves its referenced chunks.
        let refreshed_manifests = self.manifests.list_scope_manifests(scope_id).await?;
        let refreshed_reachable = self
            .collect_reachable_chunks_async(scope_id, &refreshed_manifests)
            .await?;
        let refreshed_pinned = crate::pins::protected_hashes(scope_id, gc_guard.cutoff());
        candidates.retain(|h| !refreshed_reachable.contains(h) && !refreshed_pinned.contains(h));
        if candidates.is_empty() {
            return Ok(GcReport {
                scanned_manifests,
                reachable_chunks: refreshed_reachable.len() as u64,
                reclaimed_chunks: 0,
                reclaimed_bytes: 0,
                dry_run: false,
            });
        }

        let (reclaimed_chunks, reclaimed_bytes) = self
            .chunks
            .delete_chunks(scope_id, &candidates, Some(gc_guard.cutoff()))
            .await?;
        drop(gc_guard);

        Ok(GcReport {
            scanned_manifests,
            reachable_chunks,
            reclaimed_chunks,
            reclaimed_bytes,
            dry_run: false,
        })
    }

    async fn collect_reachable_chunks_async(
        &self,
        scope_id: &str,
        manifests: &[Manifest],
    ) -> Result<HashSet<ChunkHash>, StoreError> {
        let mut reachable: HashSet<ChunkHash> = HashSet::new();
        let mut visited_trees: HashSet<ChunkHash> = HashSet::new();
        let mut tree_queue: VecDeque<(textcas_core::HashAlg, ManifestEntry)> = VecDeque::new();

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
            let fetched = self
                .chunks
                .get_chunks(scope_id, std::slice::from_ref(hash))
                .await?;
            let bytes = fetched
                .get(hash)
                .ok_or_else(|| StoreError::from(CoreError::MissingChunk { hash: hash.clone() }))?;
            let children = tree_children(alg, &tree_entry, bytes)?;
            for entry in children {
                match entry {
                    ManifestEntry::Inline { .. } => {}
                    ManifestEntry::Chunk { hash, .. } => {
                        reachable.insert(hash);
                    }
                    ManifestEntry::Tree { ref hash, .. } => {
                        reachable.insert(hash.clone());
                        if visited_trees.insert(hash.clone()) {
                            tree_queue.push_back((alg, entry));
                        }
                    }
                }
            }
        }

        Ok(reachable)
    }

    /// Export a scope (or a single document within `scope_id`) as a verified NDJSON archive.
    pub async fn export_ndjson<W: Write>(
        &self,
        scope_id: &str,
        opts: ExportOptions,
        writer: &mut W,
    ) -> Result<ExportReport, StoreError> {
        archive_export_ndjson(self, scope_id, opts, writer).await
    }

    /// Import a verified NDJSON archive into this store, preserving exact version numbers and
    /// skipping identical pre-existing manifests idempotently.
    pub async fn import_ndjson<R: BufRead>(
        &self,
        opts: ImportOptions,
        reader: R,
    ) -> Result<ImportReport, StoreError> {
        archive_import_ndjson(self, opts, reader).await
    }
}
