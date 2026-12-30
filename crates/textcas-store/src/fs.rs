use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use textcas_core::{
    hash_str, tree::missing_chunks, validate_identifier, validate_rfc3339_timestamp, verify_chunk,
    verify_manifest_integrity, ChunkHash, ChunkPayload, CoreError, HashAlg, Manifest,
    VersionSummary, SCHEMA_VERSION,
};

use crate::error::StoreError;
use crate::service::{SaveOptions, SaveResult};
use crate::time::{sub_duration, system_time_to_unix_nanos, utc_now_rfc3339, utc_now_unix_nanos};
use crate::traits::{
    check_combined_version_continuity, collect_reachable_chunks_sync, normalize_chunks_for_write,
    AppendResult, AtomicGc, AtomicWriter, ChunkMaintenance, ChunkStore, ChunkStoreStats,
    DocumentSummary, GcOptions, GcReport, ImportManifestOutcome, ManifestDraft,
    ManifestMaintenance, ManifestStore, StoredChunkMeta,
};

static TMP_NONCE: AtomicU64 = AtomicU64::new(1);
static FS_ROOT_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

fn shared_root_lock(canonical_root: &Path) -> Arc<Mutex<()>> {
    let table = FS_ROOT_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = table.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(canonical_root.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

struct OsFileLock {
    file: fs::File,
}

impl OsFileLock {
    fn lock_exclusive(path: &Path) -> Result<Self, StoreError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            const LOCK_EX: i32 = 2;
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            let fd = file.as_raw_fd();
            loop {
                let rc = unsafe { flock(fd, LOCK_EX) };
                if rc == 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.kind() != ErrorKind::Interrupted {
                    return Err(StoreError::Io(err));
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            const LOCKFILE_EXCLUSIVE_LOCK: u32 = 2;
            #[repr(C)]
            struct Overlapped {
                internal: usize,
                internal_high: usize,
                offset: u32,
                offset_high: u32,
                h_event: *mut std::ffi::c_void,
            }
            extern "system" {
                fn LockFileEx(
                    h_file: *mut std::ffi::c_void,
                    dw_flags: u32,
                    dw_reserved: u32,
                    n_number_of_bytes_to_lock_low: u32,
                    n_number_of_bytes_to_lock_high: u32,
                    lp_overlapped: *mut Overlapped,
                ) -> i32;
            }
            let mut overlapped = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: std::ptr::null_mut(),
            };
            let ok = unsafe {
                LockFileEx(
                    file.as_raw_handle(),
                    LOCKFILE_EXCLUSIVE_LOCK,
                    0,
                    1,
                    0,
                    &mut overlapped,
                )
            };
            if ok == 0 {
                return Err(StoreError::Io(std::io::Error::last_os_error()));
            }
        }
        Ok(Self { file })
    }
}

impl Drop for OsFileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            const LOCK_UN: i32 = 8;
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            let _ = unsafe { flock(self.file.as_raw_fd(), LOCK_UN) };
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            #[repr(C)]
            struct Overlapped {
                internal: usize,
                internal_high: usize,
                offset: u32,
                offset_high: u32,
                h_event: *mut std::ffi::c_void,
            }
            extern "system" {
                fn UnlockFileEx(
                    h_file: *mut std::ffi::c_void,
                    dw_reserved: u32,
                    n_number_of_bytes_to_unlock_low: u32,
                    n_number_of_bytes_to_unlock_high: u32,
                    lp_overlapped: *mut Overlapped,
                ) -> i32;
            }
            let mut overlapped = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: std::ptr::null_mut(),
            };
            let _ = unsafe { UnlockFileEx(self.file.as_raw_handle(), 0, 1, 0, &mut overlapped) };
        }
    }
}

struct FsLockGuard<'a> {
    // Dropped first (releases OS lock before releasing in-process mutex).
    _os_lock: OsFileLock,
    _thread_guard: std::sync::MutexGuard<'a, ()>,
}

fn bump_file_mtime(path: &Path) {
    let now = SystemTime::now();
    let target_time = match fs::metadata(path).and_then(|m| m.modified()) {
        Ok(prev) if prev >= now => prev + Duration::from_millis(1),
        _ => now,
    };
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(target_time);
    }
}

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
    identity: String,
    write_lock: Arc<Mutex<()>>,
}

impl FsStore {
    /// Open or initialize a filesystem store at `root`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StoreError> {
        let root_path = root.as_ref().to_path_buf();
        fs::create_dir_all(root_path.join("scopes"))?;
        let canonical = fs::canonicalize(&root_path).unwrap_or_else(|_| root_path.clone());
        let write_lock = shared_root_lock(&canonical);
        let identity = format!("fs:{}", canonical.display());
        Ok(Self {
            root: Arc::new(root_path),
            identity,
            write_lock,
        })
    }

    /// Acquire both the in-process shared mutex and the OS-level cross-process file lock on
    /// `<root>/.lock`, serializing writes, imports, deletes, and GC across threads AND processes.
    fn lock_exclusive(&self) -> Result<FsLockGuard<'_>, StoreError> {
        let thread_guard = self
            .write_lock
            .lock()
            .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
        fs::create_dir_all(self.root.as_path())?;
        let os_lock = OsFileLock::lock_exclusive(&self.root.join(".lock"))?;
        Ok(FsLockGuard {
            _os_lock: os_lock,
            _thread_guard: thread_guard,
        })
    }

    fn verify_manifest_chunks_sync(&self, scope: &str, manifest: &Manifest) -> Result<(), StoreError> {
        let mut bodies = HashMap::new();
        loop {
            let keys = missing_chunks(manifest, &bodies)?;
            if keys.is_empty() {
                break;
            }
            for hash in keys {
                let path = self.chunk_path(scope, &hash);
                let raw = match fs::read(&path) {
                    Ok(b) => b,
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        return Err(StoreError::from(CoreError::MissingChunk { hash }));
                    }
                    Err(e) => return Err(StoreError::Io(e)),
                };
                let decoded = crate::codec::decode(&hash, raw)?;
                bodies.insert(hash, decoded);
            }
        }
        let _ = verify_manifest_integrity(manifest, &bodies)?;
        Ok(())
    }

    fn write_chunks_locked(
        &self,
        scope: &str,
        payloads: &[ChunkPayload],
        compress: bool,
    ) -> Result<usize, StoreError> {
        if payloads.is_empty() {
            return Ok(0);
        }
        let mut to_write = Vec::new();
        let mut reused_paths = Vec::new();
        for chunk in payloads {
            let target = self.chunk_path(scope, &chunk.hash);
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

        for path in reused_paths {
            bump_file_mtime(&path);
        }

        let mut inserted = 0usize;
        for (chunk, target) in to_write {
            if atomic_create_immutable(&target, &crate::codec::encode(&chunk.bytes, compress)?)? {
                inserted += 1;
            } else {
                let existing = fs::read(&target)?;
                let _ = verify_chunk(
                    HashAlg::Sha256,
                    &chunk.hash,
                    chunk.bytes.len() as u64,
                    &crate::codec::decode(&chunk.hash, existing)?,
                )?;
                bump_file_mtime(&target);
            }
        }
        Ok(inserted)
    }

    fn append_manifest_locked(&self, draft: ManifestDraft) -> Result<AppendResult, StoreError> {
        let doc_dir = self.doc_dir(&draft.scope_id, &draft.doc_id);

        let check_unchanged = |latest: u64| -> Result<Option<Manifest>, StoreError> {
            if !draft.skip_if_unchanged || latest == 0 {
                return Ok(None);
            }
            let latest_path = self.manifest_path(&draft.scope_id, &draft.doc_id, latest);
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
            let target = self.manifest_path(&manifest.scope_id, &manifest.doc_id, version);
            if atomic_create_immutable(&target, &payload)? {
                return Ok(AppendResult {
                    manifest,
                    unchanged: false,
                });
            }

            let refreshed = scan_doc_versions(&doc_dir)?;
            let actual = refreshed.last().copied().unwrap_or(version);
            return Err(StoreError::VersionConflict {
                scope_id: draft.scope_id,
                doc_id: draft.doc_id,
                expected,
                actual,
            });
        }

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
            let target = self.manifest_path(&draft.scope_id, &draft.doc_id, version);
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
    }

    fn list_scope_manifests_locked(&self, scope: &str) -> Result<Vec<Manifest>, StoreError> {
        let docs_dir = self.scope_dir(scope).join("docs");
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
                        expected: scope.to_string(),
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
        manifests.sort_by(|a, b| a.doc_id.cmp(&b.doc_id).then_with(|| a.version.cmp(&b.version)));
        Ok(manifests)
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
    fn storage_identity(&self) -> Option<String> {
        Some(self.identity.clone())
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
        let this = self.clone();
        let scope = scope_id.to_string();
        let payloads = chunks.to_vec();

        tokio::task::spawn_blocking(move || {
            let payloads = normalize_chunks_for_write(&payloads)?;
            if payloads.is_empty() {
                return Ok(0);
            }
            let _guard = this.lock_exclusive()?;
            this.write_chunks_locked(&scope, &payloads, compress)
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
impl AtomicWriter for FsStore {
    async fn save(
        &self,
        draft: ManifestDraft,
        chunks: &[ChunkPayload],
    ) -> Result<SaveResult, StoreError> {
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
        let this = self.clone();
        let payloads = chunks.to_vec();
        tokio::task::spawn_blocking(move || {
            let normalized = normalize_chunks_for_write(&payloads)?;
            let _guard = this.lock_exclusive()?;

            let doc_dir = this.doc_dir(&draft.scope_id, &draft.doc_id);
            let versions = scan_doc_versions(&doc_dir)?;
            let latest = versions.last().copied().unwrap_or(0);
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
            if draft.skip_if_unchanged && latest > 0 {
                let latest_path = this.manifest_path(&draft.scope_id, &draft.doc_id, latest);
                let bytes = fs::read(&latest_path)?;
                let existing = decode_stored_manifest(&bytes, &latest_path)?;
                existing.validate_structure()?;
                existing.validate_identity(&draft.scope_id, &draft.doc_id, Some(latest))?;
                if existing.hash_alg == draft.hash_alg
                    && existing.total_bytes == draft.total_bytes
                    && existing.content_hash == draft.content_hash
                {
                    this.verify_manifest_chunks_sync(&draft.scope_id, &existing)?;
                    return Ok(SaveResult {
                        manifest: existing,
                        chunks_written: 0,
                        chunks_reused: 0,
                        unchanged: true,
                    });
                }
            }

            let chunks_written = this.write_chunks_locked(&draft.scope_id, &normalized, compress)?;
            let chunks_reused = normalized.len().saturating_sub(chunks_written);
            let appended = this.append_manifest_locked(draft)?;
            if appended.unchanged {
                this.verify_manifest_chunks_sync(&appended.manifest.scope_id, &appended.manifest)?;
            }
            Ok(SaveResult {
                manifest: appended.manifest,
                chunks_written,
                chunks_reused,
                unchanged: appended.unchanged,
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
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

        let this = self.clone();
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();
        tokio::task::spawn_blocking(move || {
            let _guard = this.lock_exclusive()?;
            let target_path = this.manifest_path(&scope, &doc, target_version);
            let bytes = match fs::read(&target_path) {
                Ok(b) => b,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Err(StoreError::VersionNotFound {
                        scope_id: scope,
                        doc_id: doc,
                        version: target_version,
                    });
                }
                Err(e) => return Err(StoreError::Io(e)),
            };
            let target = decode_stored_manifest(&bytes, &target_path)?;
            target.validate_structure()?;
            target.validate_identity(&scope, &doc, Some(target_version))?;
            this.verify_manifest_chunks_sync(&scope, &target)?;

            let draft = ManifestDraft {
                hash_alg: target.hash_alg,
                scope_id: scope,
                doc_id: doc,
                restored_from: Some(target_version),
                created_at,
                author: opts.author,
                message: opts
                    .message
                    .or_else(|| Some(format!("restore version {}", target_version))),
                total_bytes: target.total_bytes,
                content_hash: target.content_hash,
                entries: target.entries,
                expected_version: opts.expected_version,
                skip_if_unchanged: false,
            };
            Ok(this.append_manifest_locked(draft)?.manifest)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}

#[async_trait]
impl ManifestStore for FsStore {
    fn storage_identity(&self) -> Option<String> {
        Some(self.identity.clone())
    }

    fn colocated_writer(&self) -> Option<&dyn AtomicWriter> {
        Some(self)
    }

    async fn append_manifest(&self, draft: ManifestDraft) -> Result<AppendResult, StoreError> {
        validate_identifier("scope_id", &draft.scope_id)?;
        validate_identifier("doc_id", &draft.doc_id)?;

        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = this.lock_exclusive()?;
            this.append_manifest_locked(draft)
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
impl AtomicGc for FsStore {
    async fn atomic_gc(&self, scope_id: &str, opts: GcOptions) -> Result<GcReport, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let this = self.clone();
        let scope = scope_id.to_string();
        tokio::task::spawn_blocking(move || {
            let _guard = this.lock_exclusive()?;

            let gc_start = utc_now_unix_nanos();
            let cutoff = if opts.min_age.is_zero() {
                None
            } else {
                Some(sub_duration(gc_start, opts.min_age))
            };

            let manifests = this.list_scope_manifests_locked(&scope)?;
            let scanned_manifests = manifests.len() as u64;
            let reachable = collect_reachable_chunks_sync(&scope, &manifests, |hash| {
                let path = this.chunk_path(&scope, hash);
                match fs::read(path) {
                    Ok(raw) => Ok(Some(crate::codec::decode(hash, raw)?)),
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(StoreError::Io(e)),
                }
            })?;

            let active_pins = crate::pins::active_pinned_hashes(&scope);
            let chunks_dir = this.scope_dir(&scope).join("chunks");
            let mut candidates: Vec<(PathBuf, u64)> = Vec::new();
            let mut candidate_bytes = 0u64;
            if chunks_dir.exists() {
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
                        if reachable.contains(&hash) || active_pins.contains(&hash) {
                            continue;
                        }
                        let meta = chunk_entry.metadata()?;
                        if let Some(cut) = cutoff {
                            let modified_unix = system_time_to_unix_nanos(meta.modified()?);
                            if modified_unix > cut {
                                continue;
                            }
                        }
                        let size = meta.len();
                        candidates.push((chunk_entry.path(), size));
                        candidate_bytes += size;
                    }
                }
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
            for (path, size) in candidates {
                if let Some(cut) = cutoff {
                    match fs::metadata(&path) {
                        Ok(meta) => {
                            let modified_unix = system_time_to_unix_nanos(meta.modified()?);
                            if modified_unix > cut {
                                continue;
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        Err(e) => return Err(StoreError::Io(e)),
                    }
                }
                match fs::remove_file(&path) {
                    Ok(()) => {
                        reclaimed_chunks += 1;
                        reclaimed_bytes += size;
                        if let Some(parent) = path.parent() {
                            let _ = fs::remove_dir(parent);
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(StoreError::Io(e)),
                }
            }

            Ok(GcReport {
                scanned_manifests,
                reachable_chunks,
                reclaimed_chunks,
                reclaimed_bytes,
                dry_run: false,
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn atomic_import(
        &self,
        target_scope: &str,
        chunks: &[ChunkPayload],
        manifests: &[Manifest],
        compress: bool,
    ) -> Result<(u64, u64, u64), StoreError> {
        validate_identifier("scope_id", target_scope)?;
        let this = self.clone();
        let scope = target_scope.to_string();
        let payloads = chunks.to_vec();
        let manifests = manifests.to_vec();
        tokio::task::spawn_blocking(move || {
            let normalized = normalize_chunks_for_write(&payloads)?;
            for m in &manifests {
                m.validate_structure()?;
                m.validate_identity(&scope, &m.doc_id, Some(m.version))?;
            }

            let _guard = this.lock_exclusive()?;

            // Pre-flight version continuity & conflict checks under cross-process lock.
            let mut incoming_by_doc: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
            for m in &manifests {
                incoming_by_doc
                    .entry(m.doc_id.as_str())
                    .or_default()
                    .push(m.version);
            }
            for (doc_id, inc) in &incoming_by_doc {
                let doc_dir = this.doc_dir(&scope, doc_id);
                let existing_vers = scan_doc_versions(&doc_dir)?;
                check_combined_version_continuity(&scope, doc_id, &existing_vers, inc)?;
            }
            for m in &manifests {
                let target = this.manifest_path(&m.scope_id, &m.doc_id, m.version);
                if target.exists() {
                    let bytes = fs::read(&target)?;
                    let existing = decode_stored_manifest(&bytes, &target)?;
                    existing.validate_structure()?;
                    existing.validate_identity(&m.scope_id, &m.doc_id, Some(m.version))?;
                    if existing != *m {
                        return Err(StoreError::Integrity(format!(
                            "import conflict: {}/{} v{} already exists with different content or metadata",
                            m.scope_id, m.doc_id, m.version
                        )));
                    }
                }
            }

            let chunks_written = this.write_chunks_locked(&scope, &normalized, compress)? as u64;

            let mut inserted = 0u64;
            let mut skipped = 0u64;
            for m in &manifests {
                let target = this.manifest_path(&m.scope_id, &m.doc_id, m.version);
                if target.exists() {
                    skipped += 1;
                    continue;
                }
                let doc_dir = this.doc_dir(&m.scope_id, &m.doc_id);
                fs::create_dir_all(doc_dir)?;
                let payload = serde_json::to_vec_pretty(m)?;
                if atomic_create_immutable(&target, &payload)? {
                    inserted += 1;
                } else {
                    skipped += 1;
                }
            }

            Ok((chunks_written, inserted, skipped))
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}

#[async_trait]
impl ManifestMaintenance for FsStore {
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
        let this = self.clone();
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();
        tokio::task::spawn_blocking(move || {
            let _guard = this.lock_exclusive()?;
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
            let _guard = this.lock_exclusive()?;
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
            let _guard = this.lock_exclusive()?;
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
            let _guard = this.lock_exclusive()?;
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
            let _guard = this.lock_exclusive()?;
            let mut deleted_chunks = 0u64;
            let mut deleted_bytes = 0u64;
            for hash in hashes {
                if crate::pins::is_protected(&scope, &hash, created_before_unix) {
                    continue;
                }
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
            let _guard = this.lock_exclusive()?;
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
