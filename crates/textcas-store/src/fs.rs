use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use textcas_core::{
    hash_str, validate_identifier, verify_chunk, ChunkHash, ChunkPayload, CoreError, HashAlg,
    Manifest, VersionSummary, SCHEMA_VERSION,
};

use crate::error::StoreError;
use crate::time::system_time_to_unix_nanos;
use crate::traits::{
    normalize_chunks_for_write, AppendResult, ChunkMaintenance, ChunkStore, ChunkStoreStats,
    DocumentSummary, ImportManifestOutcome, ManifestDraft, ManifestMaintenance, ManifestStore,
    StoredChunkMeta,
};

static TMP_NONCE: AtomicU64 = AtomicU64::new(1);

/// Local filesystem backend for [`ManifestStore`] and [`ChunkStore`].
///
/// On-disk layout (all identifiers hashed to prevent path traversal and isolate scopes):
/// ```text
/// <root>/scopes/<sha256(scope_id)>/chunks/<hash[0..2]>/<hash>
/// <root>/scopes/<sha256(scope_id)>/docs/<sha256(doc_id)>/v0000000001.json
/// ```
#[derive(Debug, Clone)]
pub struct FsStore {
    root: Arc<PathBuf>,
    write_lock: Arc<Mutex<()>>,
}

impl FsStore {
    /// Open or initialize a filesystem store at `root`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StoreError> {
        let root_path = root.as_ref().to_path_buf();
        fs::create_dir_all(root_path.join("scopes"))?;
        Ok(Self {
            root: Arc::new(root_path),
            write_lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    fn scope_dir(&self, scope_id: &str) -> PathBuf {
        let scope_key = hash_str(HashAlg::Sha256, scope_id);
        self.root.join("scopes").join(scope_key.as_str())
    }

    fn chunk_path(&self, scope_id: &str, hash: &ChunkHash) -> PathBuf {
        let h = hash.as_str();
        self.scope_dir(scope_id)
            .join("chunks")
            .join(&h[0..2])
            .join(h)
    }

    fn doc_dir(&self, scope_id: &str, doc_id: &str) -> PathBuf {
        let doc_key = hash_str(HashAlg::Sha256, doc_id);
        self.scope_dir(scope_id).join("docs").join(doc_key.as_str())
    }

    fn manifest_path(&self, scope_id: &str, doc_id: &str, version: u64) -> PathBuf {
        self.doc_dir(scope_id, doc_id)
            .join(format!("v{:010}.json", version))
    }
}

fn atomic_create_immutable(target: &Path, data: &[u8]) -> Result<bool, StoreError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }

    let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("obj");
    let tmp_path = target.with_file_name(format!(".tmp-{}-{}-{}", file_name, pid, nonce));

    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
    }

    // `hard_link` fails atomically with AlreadyExists without overwriting an existing object.
    let link_res = fs::hard_link(&tmp_path, target);
    let _ = fs::remove_file(&tmp_path);

    match link_res {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(StoreError::Io(e)),
    }
}

fn decode_stored_manifest(bytes: &[u8], path: &Path) -> Result<Manifest, StoreError> {
    serde_json::from_slice(bytes).map_err(|e| {
        StoreError::Integrity(format!(
            "corrupted manifest JSON at '{}': {}",
            path.display(),
            e
        ))
    })
}

fn parse_version_filename(name: &str) -> Option<u64> {
    let stripped = name.strip_prefix('v')?.strip_suffix(".json")?;
    stripped.parse::<u64>().ok().filter(|&v| v >= 1)
}

fn scan_doc_versions(doc_dir: &Path) -> Result<Vec<u64>, StoreError> {
    if !doc_dir.exists() {
        return Ok(Vec::new());
    }
    let mut versions = Vec::new();
    for entry in fs::read_dir(doc_dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            if let Some(v) = parse_version_filename(name) {
                versions.push(v);
            }
        }
    }
    versions.sort_unstable();
    Ok(versions)
}

#[async_trait]
impl ChunkStore for FsStore {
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
        let this = self.clone();
        let scope = scope_id.to_string();
        let payloads = chunks.to_vec();

        tokio::task::spawn_blocking(move || {
            let payloads = normalize_chunks_for_write(&payloads)?;
            if payloads.is_empty() {
                return Ok(0);
            }

            // First pass: verify any pre-existing chunks on disk before writing new ones.
            let mut to_write = Vec::new();
            let mut reused_paths = Vec::new();
            for chunk in &payloads {
                let target = this.chunk_path(&scope, &chunk.hash);
                match fs::read(&target) {
                    Ok(existing) => {
                        let _ = verify_chunk(
                            HashAlg::Sha256,
                            &chunk.hash,
                            chunk.bytes.len() as u64,
                            &crate::codec::decode(&chunk.hash, existing)?,
                        )?;
                        reused_paths.push(target);
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        to_write.push((chunk, target));
                    }
                    Err(e) => return Err(StoreError::Io(e)),
                }
            }

            // Refresh mtime on verified reused chunks so concurrent GC respects min_age.
            let now = SystemTime::now();
            for path in reused_paths {
                if let Ok(file) = OpenOptions::new().write(true).open(&path) {
                    let _ = file.set_modified(now);
                }
            }

            // Second pass: atomically create missing chunks; if a concurrent writer created
            // the file first, verify the surviving file's integrity before treating as reused.
            let mut inserted = 0usize;
            for (chunk, target) in to_write {
                if atomic_create_immutable(&target, &crate::codec::encode(&chunk.bytes, compress)?)?
                {
                    inserted += 1;
                } else {
                    let existing = fs::read(&target)?;
                    let _ = verify_chunk(
                        HashAlg::Sha256,
                        &chunk.hash,
                        chunk.bytes.len() as u64,
                        &crate::codec::decode(&chunk.hash, existing)?,
                    )?;
                    if let Ok(file) = OpenOptions::new().write(true).open(&target) {
                        let _ = file.set_modified(SystemTime::now());
                    }
                }
            }
            Ok(inserted)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn get_chunks(
        &self,
        scope_id: &str,
        hashes: &[ChunkHash],
    ) -> Result<HashMap<ChunkHash, Vec<u8>>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let this = self.clone();
        let scope = scope_id.to_string();
        let hashes = hashes.to_vec();

        tokio::task::spawn_blocking(move || {
            let mut out = HashMap::with_capacity(hashes.len());
            for hash in hashes {
                let path = this.chunk_path(&scope, &hash);
                match fs::read(&path) {
                    Ok(bytes) => {
                        let decoded = crate::codec::decode(&hash, bytes)?;
                        out.insert(hash, decoded);
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(StoreError::Io(e)),
                }
            }
            Ok(out)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn has_chunk(&self, scope_id: &str, hash: &ChunkHash) -> Result<bool, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let path = self.chunk_path(scope_id, hash);
        tokio::task::spawn_blocking(move || Ok(path.exists()))
            .await
            .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn chunk_stats(&self, scope_id: &str) -> Result<ChunkStoreStats, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let chunks_dir = self.scope_dir(scope_id).join("chunks");
        tokio::task::spawn_blocking(move || {
            if !chunks_dir.exists() {
                return Ok(ChunkStoreStats::default());
            }
            let mut unique_chunks = 0u64;
            let mut stored_bytes = 0u64;
            for prefix_entry in fs::read_dir(&chunks_dir)? {
                let prefix_entry = prefix_entry?;
                if !prefix_entry.file_type()?.is_dir() {
                    continue;
                }
                for chunk_entry in fs::read_dir(prefix_entry.path())? {
                    let chunk_entry = chunk_entry?;
                    if !chunk_entry.file_type()?.is_file() {
                        continue;
                    }
                    if chunk_entry
                        .file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with('.'))
                    {
                        continue;
                    }
                    unique_chunks += 1;
                    stored_bytes += chunk_entry.metadata()?.len();
                }
            }
            Ok(ChunkStoreStats {
                unique_chunks,
                stored_bytes,
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}

#[async_trait]
impl ManifestStore for FsStore {
    async fn append_manifest(&self, draft: ManifestDraft) -> Result<AppendResult, StoreError> {
        validate_identifier("scope_id", &draft.scope_id)?;
        validate_identifier("doc_id", &draft.doc_id)?;

        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = this
                .write_lock
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;

            let doc_dir = this.doc_dir(&draft.scope_id, &draft.doc_id);

            let check_unchanged = |latest: u64| -> Result<Option<Manifest>, StoreError> {
                if !draft.skip_if_unchanged || latest == 0 {
                    return Ok(None);
                }
                let latest_path = this.manifest_path(&draft.scope_id, &draft.doc_id, latest);
                let bytes = fs::read(&latest_path)?;
                let existing = decode_stored_manifest(&bytes, &latest_path)?;
                existing.validate_structure()?;
                existing.validate_identity(&draft.scope_id, &draft.doc_id, Some(latest))?;
                if existing.hash_alg == draft.hash_alg
                    && existing.total_bytes == draft.total_bytes
                    && existing.content_hash == draft.content_hash
                {
                    Ok(Some(existing))
                } else {
                    Ok(None)
                }
            };

            if let Some(expected) = draft.expected_version {
                let versions = scan_doc_versions(&doc_dir)?;
                let latest = versions.last().copied().unwrap_or(0);
                if latest != expected {
                    return Err(StoreError::VersionConflict {
                        scope_id: draft.scope_id,
                        doc_id: draft.doc_id,
                        expected,
                        actual: latest,
                    });
                }

                if let Some(existing) = check_unchanged(latest)? {
                    return Ok(AppendResult {
                        manifest: existing,
                        unchanged: true,
                    });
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

                fs::create_dir_all(&doc_dir)?;
                let payload = serde_json::to_vec_pretty(&manifest)?;
                let target = this.manifest_path(&manifest.scope_id, &manifest.doc_id, version);
                if atomic_create_immutable(&target, &payload)? {
                    return Ok(AppendResult {
                        manifest,
                        unchanged: false,
                    });
                }

                // Another OS process concurrently created `version` — surface conflict without retry.
                let refreshed = scan_doc_versions(&doc_dir)?;
                let actual = refreshed.last().copied().unwrap_or(version);
                return Err(StoreError::VersionConflict {
                    scope_id: draft.scope_id,
                    doc_id: draft.doc_id,
                    expected,
                    actual,
                });
            }

            // Unconditional append: retry a few times in case another OS process appended concurrently.
            for _ in 0..16 {
                let versions = scan_doc_versions(&doc_dir)?;
                let latest = versions.last().copied().unwrap_or(0);

                if let Some(existing) = check_unchanged(latest)? {
                    return Ok(AppendResult {
                        manifest: existing,
                        unchanged: true,
                    });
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
                    created_at: draft.created_at.clone(),
                    author: draft.author.clone(),
                    message: draft.message.clone(),
                    total_bytes: draft.total_bytes,
                    content_hash: draft.content_hash.clone(),
                    entries: draft.entries.clone(),
                };
                manifest.validate_structure()?;

                fs::create_dir_all(&doc_dir)?;
                let payload = serde_json::to_vec_pretty(&manifest)?;
                let target = this.manifest_path(&draft.scope_id, &draft.doc_id, version);
                if atomic_create_immutable(&target, &payload)? {
                    return Ok(AppendResult {
                        manifest,
                        unchanged: false,
                    });
                }
            }

            Err(StoreError::Internal(format!(
                "concurrent version append retries exhausted for {}/{}",
                draft.scope_id, draft.doc_id
            )))
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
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
        let path = self.manifest_path(scope_id, doc_id, version);
        let expected_scope = scope_id.to_string();
        let expected_doc = doc_id.to_string();
        tokio::task::spawn_blocking(move || match fs::read(&path) {
            Ok(bytes) => {
                let manifest = decode_stored_manifest(&bytes, &path)?;
                manifest.validate_structure()?;
                manifest.validate_identity(&expected_scope, &expected_doc, Some(version))?;
                Ok(Some(manifest))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(StoreError::Io(e)),
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn get_latest_manifest(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Option<Manifest>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let this = self.clone();
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();
        tokio::task::spawn_blocking(move || {
            let doc_dir = this.doc_dir(&scope, &doc);
            let versions = scan_doc_versions(&doc_dir)?;
            let Some(&latest) = versions.last() else {
                return Ok(None);
            };
            let path = this.manifest_path(&scope, &doc, latest);
            let bytes = fs::read(&path)?;
            let manifest = decode_stored_manifest(&bytes, &path)?;
            manifest.validate_structure()?;
            manifest.validate_identity(&scope, &doc, Some(latest))?;
            Ok(Some(manifest))
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn list_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Vec<VersionSummary>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let this = self.clone();
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();
        tokio::task::spawn_blocking(move || {
            let doc_dir = this.doc_dir(&scope, &doc);
            let versions = scan_doc_versions(&doc_dir)?;
            let mut summaries = Vec::with_capacity(versions.len());
            for v in versions {
                let path = this.manifest_path(&scope, &doc, v);
                let bytes = fs::read(&path)?;
                let manifest = decode_stored_manifest(&bytes, &path)?;
                manifest.validate_structure()?;
                manifest.validate_identity(&scope, &doc, Some(v))?;
                summaries.push(manifest.summary());
            }
            Ok(summaries)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn list_documents(&self, scope_id: &str) -> Result<Vec<DocumentSummary>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let this = self.clone();
        let scope = scope_id.to_string();
        tokio::task::spawn_blocking(move || {
            let docs_dir = this.scope_dir(&scope).join("docs");
            if !docs_dir.exists() {
                return Ok(Vec::new());
            }
            let mut docs = Vec::new();
            for entry in fs::read_dir(&docs_dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let dir_name = entry.file_name().to_string_lossy().into_owned();
                let doc_path = entry.path();
                let versions = scan_doc_versions(&doc_path)?;
                let Some(&latest) = versions.last() else {
                    continue;
                };
                let manifest_file = doc_path.join(format!("v{:010}.json", latest));
                let bytes = fs::read(&manifest_file)?;
                let manifest = decode_stored_manifest(&bytes, &manifest_file)?;
                manifest.validate_structure()?;
                if manifest.scope_id != scope {
                    return Err(StoreError::from(CoreError::ManifestIdentityMismatch {
                        field: "scope_id",
                        expected: scope.clone(),
                        actual: manifest.scope_id,
                    }));
                }
                if manifest.version != latest {
                    return Err(StoreError::from(CoreError::ManifestIdentityMismatch {
                        field: "version",
                        expected: latest.to_string(),
                        actual: manifest.version.to_string(),
                    }));
                }
                let expected_dir = hash_str(HashAlg::Sha256, &manifest.doc_id);
                if expected_dir.as_str() != dir_name {
                    return Err(StoreError::from(CoreError::ManifestIdentityMismatch {
                        field: "doc_id",
                        expected: dir_name,
                        actual: expected_dir.as_str().to_string(),
                    }));
                }
                docs.push(DocumentSummary {
                    scope_id: manifest.scope_id,
                    doc_id: manifest.doc_id,
                    latest_version: manifest.version,
                    version_count: versions.len() as u64,
                    total_bytes: manifest.total_bytes,
                    content_hash: manifest.content_hash,
                    updated_at: manifest.created_at,
                    author: manifest.author,
                    message: manifest.message,
                });
            }
            docs.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
            Ok(docs)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}

#[async_trait]
impl ManifestMaintenance for FsStore {
    async fn delete_document_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<u64, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let this = self.clone();
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();
        tokio::task::spawn_blocking(move || {
            let _guard = this
                .write_lock
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            let doc_dir = this.doc_dir(&scope, &doc);
            let versions = scan_doc_versions(&doc_dir)?;
            if versions.is_empty() {
                return Ok(0);
            }
            let count = versions.len() as u64;
            match fs::remove_dir_all(&doc_dir) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Io(e)),
            }
            Ok(count)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn delete_scope_manifests(&self, scope_id: &str) -> Result<(u64, u64), StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let this = self.clone();
        let scope = scope_id.to_string();
        tokio::task::spawn_blocking(move || {
            let _guard = this
                .write_lock
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            let scope_dir = this.scope_dir(&scope);
            let docs_dir = scope_dir.join("docs");
            if !docs_dir.exists() {
                return Ok((0, 0));
            }
            let mut deleted_docs = 0u64;
            let mut deleted_versions = 0u64;
            for entry in fs::read_dir(&docs_dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let versions = scan_doc_versions(&entry.path())?;
                if !versions.is_empty() {
                    deleted_docs += 1;
                    deleted_versions += versions.len() as u64;
                }
            }
            match fs::remove_dir_all(&docs_dir) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Io(e)),
            }
            let _ = fs::remove_dir(&scope_dir);
            Ok((deleted_docs, deleted_versions))
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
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
        let this = self.clone();
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();
        let versions = versions.to_vec();
        tokio::task::spawn_blocking(move || {
            let _guard = this
                .write_lock
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            let doc_dir = this.doc_dir(&scope, &doc);
            let mut deleted = 0u64;
            for v in versions {
                let path = this.manifest_path(&scope, &doc, v);
                match fs::remove_file(&path) {
                    Ok(()) => deleted += 1,
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(StoreError::Io(e)),
                }
            }
            if doc_dir.exists() && scan_doc_versions(&doc_dir)?.is_empty() {
                let _ = fs::remove_dir_all(&doc_dir);
            }
            Ok(deleted)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn list_scope_manifests(&self, scope_id: &str) -> Result<Vec<Manifest>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let this = self.clone();
        let scope = scope_id.to_string();
        tokio::task::spawn_blocking(move || {
            let docs_dir = this.scope_dir(&scope).join("docs");
            if !docs_dir.exists() {
                return Ok(Vec::new());
            }
            let mut manifests = Vec::new();
            for entry in fs::read_dir(&docs_dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let dir_name = entry.file_name().to_string_lossy().into_owned();
                let doc_path = entry.path();
                let versions = scan_doc_versions(&doc_path)?;
                for v in versions {
                    let manifest_file = doc_path.join(format!("v{:010}.json", v));
                    let bytes = fs::read(&manifest_file)?;
                    let manifest = decode_stored_manifest(&bytes, &manifest_file)?;
                    manifest.validate_structure()?;
                    if manifest.scope_id != scope {
                        return Err(StoreError::from(CoreError::ManifestIdentityMismatch {
                            field: "scope_id",
                            expected: scope.clone(),
                            actual: manifest.scope_id,
                        }));
                    }
                    if manifest.version != v {
                        return Err(StoreError::from(CoreError::ManifestIdentityMismatch {
                            field: "version",
                            expected: v.to_string(),
                            actual: manifest.version.to_string(),
                        }));
                    }
                    let expected_dir = hash_str(HashAlg::Sha256, &manifest.doc_id);
                    if expected_dir.as_str() != dir_name {
                        return Err(StoreError::from(CoreError::ManifestIdentityMismatch {
                            field: "doc_id",
                            expected: dir_name,
                            actual: expected_dir.as_str().to_string(),
                        }));
                    }
                    manifests.push(manifest);
                }
            }
            manifests
                .sort_by(|a, b| a.doc_id.cmp(&b.doc_id).then_with(|| a.version.cmp(&b.version)));
            Ok(manifests)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn list_doc_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Vec<Manifest>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let this = self.clone();
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();
        tokio::task::spawn_blocking(move || {
            let doc_dir = this.doc_dir(&scope, &doc);
            let versions = scan_doc_versions(&doc_dir)?;
            let mut manifests = Vec::with_capacity(versions.len());
            for v in versions {
                let path = this.manifest_path(&scope, &doc, v);
                let bytes = fs::read(&path)?;
                let manifest = decode_stored_manifest(&bytes, &path)?;
                manifest.validate_structure()?;
                manifest.validate_identity(&scope, &doc, Some(v))?;
                manifests.push(manifest);
            }
            Ok(manifests)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn put_manifest_exact(
        &self,
        manifest: &Manifest,
    ) -> Result<ImportManifestOutcome, StoreError> {
        manifest.validate_structure()?;
        let this = self.clone();
        let manifest = manifest.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = this
                .write_lock
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            let target = this.manifest_path(&manifest.scope_id, &manifest.doc_id, manifest.version);
            if target.exists() {
                let bytes = fs::read(&target)?;
                let existing = decode_stored_manifest(&bytes, &target)?;
                existing.validate_structure()?;
                existing.validate_identity(
                    &manifest.scope_id,
                    &manifest.doc_id,
                    Some(manifest.version),
                )?;
                if existing == manifest {
                    return Ok(ImportManifestOutcome::SkippedIdentical);
                }
                return Err(StoreError::Integrity(format!(
                    "import conflict: {}/{} v{} already exists with different content or metadata",
                    manifest.scope_id, manifest.doc_id, manifest.version
                )));
            }

            let doc_dir = this.doc_dir(&manifest.scope_id, &manifest.doc_id);
            fs::create_dir_all(doc_dir)?;
            let payload = serde_json::to_vec_pretty(&manifest)?;
            if atomic_create_immutable(&target, &payload)? {
                return Ok(ImportManifestOutcome::Inserted);
            }

            // Concurrent process created the target file; verify equality.
            let bytes = fs::read(&target)?;
            let existing = decode_stored_manifest(&bytes, &target)?;
            if existing == manifest {
                Ok(ImportManifestOutcome::SkippedIdentical)
            } else {
                Err(StoreError::Integrity(format!(
                    "import conflict: {}/{} v{} already exists with different content or metadata",
                    manifest.scope_id, manifest.doc_id, manifest.version
                )))
            }
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}

#[async_trait]
impl ChunkMaintenance for FsStore {
    async fn list_scope_chunks(&self, scope_id: &str) -> Result<Vec<StoredChunkMeta>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let chunks_dir = self.scope_dir(scope_id).join("chunks");
        tokio::task::spawn_blocking(move || {
            if !chunks_dir.exists() {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
            for prefix_entry in fs::read_dir(&chunks_dir)? {
                let prefix_entry = prefix_entry?;
                if !prefix_entry.file_type()?.is_dir() {
                    continue;
                }
                for chunk_entry in fs::read_dir(prefix_entry.path())? {
                    let chunk_entry = chunk_entry?;
                    if !chunk_entry.file_type()?.is_file() {
                        continue;
                    }
                    let Some(name) = chunk_entry.file_name().to_str().map(str::to_owned) else {
                        continue;
                    };
                    if name.starts_with('.') {
                        continue;
                    }
                    let hash = ChunkHash::parse(name)?;
                    let meta = chunk_entry.metadata()?;
                    let modified = meta.modified()?;
                    out.push(StoredChunkMeta {
                        hash,
                        size: meta.len(),
                        created_at_unix: system_time_to_unix_nanos(modified),
                    });
                }
            }
            out.sort_by(|a, b| a.hash.cmp(&b.hash));
            Ok(out)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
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
        let this = self.clone();
        let scope = scope_id.to_string();
        let hashes = hashes.to_vec();
        tokio::task::spawn_blocking(move || {
            let _guard = this
                .write_lock
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            let mut deleted_chunks = 0u64;
            let mut deleted_bytes = 0u64;
            for hash in hashes {
                let path = this.chunk_path(&scope, &hash);
                let meta = match fs::metadata(&path) {
                    Ok(m) => m,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(StoreError::Io(e)),
                };
                if let Some(cutoff) = created_before_unix {
                    let modified_unix = system_time_to_unix_nanos(meta.modified()?);
                    if modified_unix > cutoff {
                        continue;
                    }
                }
                match fs::remove_file(&path) {
                    Ok(()) => {
                        deleted_chunks += 1;
                        deleted_bytes += meta.len();
                        if let Some(parent) = path.parent() {
                            let _ = fs::remove_dir(parent);
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(StoreError::Io(e)),
                }
            }
            Ok((deleted_chunks, deleted_bytes))
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn delete_scope_chunks(&self, scope_id: &str) -> Result<(u64, u64), StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let this = self.clone();
        let scope = scope_id.to_string();
        tokio::task::spawn_blocking(move || {
            let _guard = this
                .write_lock
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            let scope_dir = this.scope_dir(&scope);
            let chunks_dir = scope_dir.join("chunks");
            if !chunks_dir.exists() {
                let _ = fs::remove_dir(&scope_dir);
                return Ok((0, 0));
            }
            let mut deleted_chunks = 0u64;
            let mut deleted_bytes = 0u64;
            for prefix_entry in fs::read_dir(&chunks_dir)? {
                let prefix_entry = prefix_entry?;
                if !prefix_entry.file_type()?.is_dir() {
                    continue;
                }
                for chunk_entry in fs::read_dir(prefix_entry.path())? {
                    let chunk_entry = chunk_entry?;
                    if !chunk_entry.file_type()?.is_file() {
                        continue;
                    }
                    if chunk_entry
                        .file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with('.'))
                    {
                        continue;
                    }
                    deleted_chunks += 1;
                    deleted_bytes += chunk_entry.metadata()?.len();
                }
            }
            match fs::remove_dir_all(&chunks_dir) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Io(e)),
            }
            let _ = fs::remove_dir(&scope_dir);
            Ok((deleted_chunks, deleted_bytes))
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}
