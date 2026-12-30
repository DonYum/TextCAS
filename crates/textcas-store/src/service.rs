use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use textcas_core::{
    chunk_text, execute_diff_against_text, execute_diff_with_options, plan_diff,
    plan_diff_against_text, reconstruct_text, tree::missing_chunks, validate_identifier,
    validate_rfc3339_timestamp, verify_manifest_integrity, ChunkConfig, ChunkHash, CoreError,
    DiffOptions, DiffResult, Manifest, ManifestEntry, VerifyReport, VersionSummary,
};

use crate::error::StoreError;
use crate::time::utc_now_rfc3339;
use crate::traits::{
    normalize_chunks_for_write, ChunkStore, DocumentSummary, ManifestDraft, ManifestStore,
    ScopeStats,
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

        let created_at = opts.created_at.unwrap_or_else(utc_now_rfc3339);
        validate_rfc3339_timestamp(&created_at)?;

        let target = self.get_manifest(scope_id, doc_id, target_version).await?;
        // Verify all referenced chunks are intact before recording the restored version.
        let chunks = self
            .resolve_chunks(scope_id, |map| missing_chunks(&target, map))
            .await?;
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

    /// Verify full structural, referential (`parent_version` / `restored_from`), and
    /// cryptographic integrity of a stored version.
    pub async fn verify(
        &self,
        scope_id: &str,
        doc_id: &str,
        version: u64,
    ) -> Result<VerifyReport, StoreError> {
        let manifest = self.get_manifest(scope_id, doc_id, version).await?;
        self.verify_manifest_references(scope_id, doc_id, &manifest)
            .await?;
        let chunks = self
            .resolve_chunks(scope_id, |map| missing_chunks(&manifest, map))
            .await?;
        Ok(verify_manifest_integrity(&manifest, &chunks)?)
    }

    /// Verify version chain continuity (`1..=latest`), manifest references, and cryptographic
    /// integrity for every version of `(scope_id, doc_id)`.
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
        for (idx, summary) in versions.iter().enumerate() {
            let expected = (idx as u64) + 1;
            if summary.version != expected {
                return Err(StoreError::Integrity(format!(
                    "missing version v{} in history of {}/{} (found v{})",
                    expected, scope_id, doc_id, summary.version
                )));
            }
        }
        let mut reports = Vec::with_capacity(versions.len());
        for summary in versions {
            reports.push(self.verify(scope_id, doc_id, summary.version).await?);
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
    ) -> Result<(), StoreError> {
        if let Some(pv) = manifest.parent_version {
            if self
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
            if self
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
