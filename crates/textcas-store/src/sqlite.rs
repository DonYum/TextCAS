use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use textcas_core::{
    validate_identifier, verify_chunk, ChunkHash, ChunkPayload, CoreError, HashAlg, Manifest,
    VersionSummary, SCHEMA_VERSION,
};

use crate::error::StoreError;
use crate::time::{parse_rfc3339_to_unix_nanos, utc_now_rfc3339_nanos};
use crate::traits::{
    normalize_chunks_for_write, AppendResult, ChunkMaintenance, ChunkStore, ChunkStoreStats,
    DocumentSummary, ImportManifestOutcome, ManifestDraft, ManifestMaintenance, ManifestStore,
    StoredChunkMeta,
};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS chunks (
    scope_id   TEXT NOT NULL,
    hash       TEXT NOT NULL,
    size       INTEGER NOT NULL,
    data       BLOB NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, hash)
);

CREATE TABLE IF NOT EXISTS manifests (
    scope_id       TEXT NOT NULL,
    doc_id         TEXT NOT NULL,
    version        INTEGER NOT NULL,
    parent_version INTEGER,
    restored_from  INTEGER,
    created_at     TEXT NOT NULL,
    author         TEXT,
    message        TEXT,
    total_bytes    INTEGER NOT NULL,
    content_hash   TEXT NOT NULL,
    manifest_json  TEXT NOT NULL,
    PRIMARY KEY (scope_id, doc_id, version)
);
"#;

/// SQLite backend (bundled SQLite via `rusqlite`) implementing both [`ManifestStore`]
/// and [`ChunkStore`] with strict `(scope_id, hash)` primary-key isolation.
#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore").finish_non_exhaustive()
    }
}

const SQLITE_BUSY_MAX_RETRIES: usize = 40;
static SQLITE_JITTER_NONCE: AtomicU64 = AtomicU64::new(1);

fn is_transient_sqlite_lock(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn busy_backoff(attempt: usize) -> Duration {
    let base_ms = 5u64.saturating_mul(1u64 << attempt.min(3));
    let nonce = SQLITE_JITTER_NONCE.fetch_add(1, Ordering::Relaxed);
    let mix = (std::process::id() as u64)
        .wrapping_mul(31)
        .wrapping_add(nonce.wrapping_mul(17))
        .wrapping_add((attempt as u64).wrapping_mul(13));
    Duration::from_millis((base_ms + (mix % 15)).min(60))
}

fn retry_rusqlite<T, F>(mut op: F) -> Result<T, StoreError>
where
    F: FnMut() -> Result<T, rusqlite::Error>,
{
    for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if is_transient_sqlite_lock(&err) && attempt < SQLITE_BUSY_MAX_RETRIES => {
                std::thread::sleep(busy_backoff(attempt));
            }
            Err(err) => return Err(sqlite_err(err)),
        }
    }
    unreachable!()
}

enum TxAttemptError {
    Busy(rusqlite::Error),
    Fatal(StoreError),
}

impl From<StoreError> for TxAttemptError {
    fn from(err: StoreError) -> Self {
        TxAttemptError::Fatal(err)
    }
}

impl From<CoreError> for TxAttemptError {
    fn from(err: CoreError) -> Self {
        TxAttemptError::Fatal(StoreError::from(err))
    }
}

impl From<serde_json::Error> for TxAttemptError {
    fn from(err: serde_json::Error) -> Self {
        TxAttemptError::Fatal(StoreError::from(err))
    }
}

fn map_sqlite_tx_err(err: rusqlite::Error) -> TxAttemptError {
    if is_transient_sqlite_lock(&err) {
        TxAttemptError::Busy(err)
    } else {
        TxAttemptError::Fatal(sqlite_err(err))
    }
}

fn retry_tx<T, F>(mut op: F) -> Result<T, StoreError>
where
    F: FnMut() -> Result<T, TxAttemptError>,
{
    for attempt in 0..=SQLITE_BUSY_MAX_RETRIES {
        match op() {
            Ok(val) => return Ok(val),
            Err(TxAttemptError::Busy(_)) if attempt < SQLITE_BUSY_MAX_RETRIES => {
                std::thread::sleep(busy_backoff(attempt));
            }
            Err(TxAttemptError::Busy(err)) => return Err(sqlite_err(err)),
            Err(TxAttemptError::Fatal(err)) => return Err(err),
        }
    }
    unreachable!()
}

impl SqliteStore {
    /// Open or create a SQLite TextCAS database file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        if let Some(parent) = path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let path_ref = path.as_ref();
        let conn = retry_rusqlite(|| Connection::open(path_ref))?;
        Self::init(conn)
    }

    /// Create an in-memory SQLite database (useful for tests).
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory().map_err(sqlite_err)?;
        Self::init(conn)
    }

    fn init(mut conn: Connection) -> Result<Self, StoreError> {
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(sqlite_err)?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(sqlite_err)?;

        // Switching a fresh DB from rollback journal to WAL can immediately return SQLITE_BUSY
        // (bypassing busy_timeout on SHARED->EXCLUSIVE lock upgrade) when multiple processes open
        // the same brand-new database file concurrently.
        retry_rusqlite(|| {
            let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
            if !mode.eq_ignore_ascii_case("wal") && !mode.eq_ignore_ascii_case("memory") {
                conn.pragma_update(None, "journal_mode", "WAL")?;
            }
            Ok(())
        })?;

        retry_rusqlite(|| conn.pragma_update(None, "synchronous", "NORMAL"))?;

        let schema_ready = retry_rusqlite(|| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name IN ('chunks', 'manifests')",
                [],
                |row| row.get(0),
            )?;
            Ok(count == 2)
        })?;

        if !schema_ready {
            // Run DDL inside BEGIN IMMEDIATE so concurrent cold-start openers serialize cleanly
            // instead of hitting SHARED->RESERVED upgrade deadlocks.
            retry_rusqlite(|| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute_batch(SCHEMA_SQL)?;
                tx.commit()
            })?;
        }

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }
}

fn sqlite_err(err: rusqlite::Error) -> StoreError {
    StoreError::Sqlite(err.to_string())
}

fn decode_stored_manifest(
    raw: &str,
    scope: &str,
    doc: &str,
    version: u64,
) -> Result<Manifest, StoreError> {
    serde_json::from_str(raw).map_err(|e| {
        StoreError::Integrity(format!(
            "corrupted manifest JSON for {}/{} v{}: {}",
            scope, doc, version, e
        ))
    })
}

#[async_trait]
impl ChunkStore for SqliteStore {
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
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        let payloads = chunks.to_vec();

        tokio::task::spawn_blocking(move || {
            let payloads = normalize_chunks_for_write(&payloads)?;
            if payloads.is_empty() {
                return Ok(0);
            }

            let mut guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let tx = guard
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(map_sqlite_tx_err)?;
                let now = utc_now_rfc3339_nanos();
                let mut inserted = 0usize;
                {
                    let mut insert_stmt = tx
                        .prepare_cached(
                            "INSERT OR IGNORE INTO chunks (scope_id, hash, size, data, created_at) \
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                        )
                        .map_err(map_sqlite_tx_err)?;
                    let mut select_stmt = tx
                        .prepare_cached(
                            "SELECT size, data FROM chunks WHERE scope_id = ?1 AND hash = ?2",
                        )
                        .map_err(map_sqlite_tx_err)?;
                    let mut touch_stmt = tx
                        .prepare_cached(
                            "UPDATE chunks SET created_at = ?3 WHERE scope_id = ?1 AND hash = ?2",
                        )
                        .map_err(map_sqlite_tx_err)?;
                    for chunk in &payloads {
                        let expected_size = chunk.bytes.len() as u64;
                        let physical = crate::codec::encode(&chunk.bytes, compress)?;
                        let changed = insert_stmt
                            .execute(params![
                                &scope,
                                chunk.hash.as_str(),
                                physical.len() as i64,
                                &physical,
                                &now,
                            ])
                            .map_err(map_sqlite_tx_err)?;
                        if changed == 0 {
                            // Existing chunk (or concurrent insert): verify stored payload before reuse.
                            let (stored_size, stored_data): (i64, Vec<u8>) = select_stmt
                                .query_row(params![&scope, chunk.hash.as_str()], |row| {
                                    Ok((row.get(0)?, row.get(1)?))
                                })
                                .map_err(map_sqlite_tx_err)?;
                            if stored_size < 0 || stored_size as usize != stored_data.len() {
                                return Err(TxAttemptError::Fatal(StoreError::from(
                                    CoreError::SizeMismatch {
                                        hash: chunk.hash.clone(),
                                        expected: stored_data.len() as u64,
                                        actual: stored_size.max(0) as u64,
                                    },
                                )));
                            }
                            let _ = verify_chunk(
                                HashAlg::Sha256,
                                &chunk.hash,
                                expected_size,
                                &crate::codec::decode(&chunk.hash, stored_data)?,
                            )?;
                            // Refresh timestamp on verified reuse so concurrent GC respects min_age.
                            touch_stmt
                                .execute(params![&scope, chunk.hash.as_str(), &now])
                                .map_err(map_sqlite_tx_err)?;
                        } else {
                            inserted += changed;
                        }
                    }
                }
                tx.commit().map_err(map_sqlite_tx_err)?;
                Ok(inserted)
            })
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
        if hashes.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        let hashes = hashes.to_vec();

        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let mut out = HashMap::with_capacity(hashes.len());

                // Batch in groups of 500 to stay safely below SQLite parameter limits.
                for batch in hashes.chunks(500) {
                    let placeholders: Vec<String> =
                        (0..batch.len()).map(|i| format!("?{}", i + 2)).collect();
                    let sql = format!(
                        "SELECT hash, data FROM chunks WHERE scope_id = ?1 AND hash IN ({})",
                        placeholders.join(", ")
                    );
                    let mut stmt = guard.prepare(&sql).map_err(map_sqlite_tx_err)?;
                    let hash_strs: Vec<&str> = batch.iter().map(ChunkHash::as_str).collect();
                    let mut refs: Vec<&dyn rusqlite::ToSql> =
                        Vec::with_capacity(hash_strs.len() + 1);
                    refs.push(&scope);
                    for s in &hash_strs {
                        refs.push(s);
                    }

                    let rows = stmt
                        .query_map(refs.as_slice(), |row| {
                            let h: String = row.get(0)?;
                            let data: Vec<u8> = row.get(1)?;
                            Ok((h, data))
                        })
                        .map_err(map_sqlite_tx_err)?;

                    for row in rows {
                        let (h, data) = row.map_err(map_sqlite_tx_err)?;
                        let parsed = ChunkHash::parse(h)?;
                        let decoded = crate::codec::decode(&parsed, data)?;
                        out.insert(parsed, decoded);
                    }
                }

                Ok(out)
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn has_chunk(&self, scope_id: &str, hash: &ChunkHash) -> Result<bool, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        let hash_str = hash.as_str().to_string();

        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            let exists: Option<i64> = retry_rusqlite(|| {
                guard
                    .query_row(
                        "SELECT 1 FROM chunks WHERE scope_id = ?1 AND hash = ?2 LIMIT 1",
                        params![&scope, &hash_str],
                        |row| row.get(0),
                    )
                    .optional()
            })?;
            Ok(exists.is_some())
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn chunk_stats(&self, scope_id: &str) -> Result<ChunkStoreStats, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();

        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            let (count, bytes): (i64, i64) = retry_rusqlite(|| {
                guard.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM chunks WHERE scope_id = ?1",
                    params![&scope],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })?;
            Ok(ChunkStoreStats {
                unique_chunks: count.max(0) as u64,
                stored_bytes: bytes.max(0) as u64,
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}

#[async_trait]
impl ManifestStore for SqliteStore {
    async fn append_manifest(&self, draft: ManifestDraft) -> Result<AppendResult, StoreError> {
        validate_identifier("scope_id", &draft.scope_id)?;
        validate_identifier("doc_id", &draft.doc_id)?;

        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let tx = guard
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(map_sqlite_tx_err)?;

                let latest_row: Option<(i64, String)> = tx
                    .query_row(
                        "SELECT version, manifest_json FROM manifests \
                         WHERE scope_id = ?1 AND doc_id = ?2 \
                         ORDER BY version DESC LIMIT 1",
                        params![&draft.scope_id, &draft.doc_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(map_sqlite_tx_err)?;

                let latest_u64 = match &latest_row {
                    Some((row_version, _)) => {
                        if *row_version < 1 {
                            return Err(TxAttemptError::Fatal(StoreError::from(
                                CoreError::InvalidVersion(0),
                            )));
                        }
                        *row_version as u64
                    }
                    None => 0,
                };

                if let Some(expected) = draft.expected_version {
                    if latest_u64 != expected {
                        return Err(TxAttemptError::Fatal(StoreError::VersionConflict {
                            scope_id: draft.scope_id.clone(),
                            doc_id: draft.doc_id.clone(),
                            expected,
                            actual: latest_u64,
                        }));
                    }
                }

                if draft.skip_if_unchanged {
                    if let Some((_, raw)) = latest_row {
                        let existing = decode_stored_manifest(
                            &raw,
                            &draft.scope_id,
                            &draft.doc_id,
                            latest_u64,
                        )?;
                        existing.validate_structure()?;
                        existing.validate_identity(
                            &draft.scope_id,
                            &draft.doc_id,
                            Some(latest_u64),
                        )?;
                        if existing.hash_alg == draft.hash_alg
                            && existing.total_bytes == draft.total_bytes
                            && existing.content_hash == draft.content_hash
                        {
                            return Ok(AppendResult {
                                manifest: existing,
                                unchanged: true,
                            });
                        }
                    }
                }

                let version = latest_u64 + 1;
                let parent_version = if latest_u64 == 0 {
                    None
                } else {
                    Some(latest_u64)
                };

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

                let json = serde_json::to_string(&manifest)?;
                tx.execute(
                    "INSERT INTO manifests \
                     (scope_id, doc_id, version, parent_version, restored_from, created_at, \
                      author, message, total_bytes, content_hash, manifest_json) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        &manifest.scope_id,
                        &manifest.doc_id,
                        manifest.version as i64,
                        manifest.parent_version.map(|v| v as i64),
                        manifest.restored_from.map(|v| v as i64),
                        &manifest.created_at,
                        &manifest.author,
                        &manifest.message,
                        manifest.total_bytes as i64,
                        manifest.content_hash.as_str(),
                        &json,
                    ],
                )
                .map_err(map_sqlite_tx_err)?;

                tx.commit().map_err(map_sqlite_tx_err)?;
                Ok(AppendResult {
                    manifest,
                    unchanged: false,
                })
            })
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
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();

        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            let json: Option<String> = retry_rusqlite(|| {
                guard
                    .query_row(
                        "SELECT manifest_json FROM manifests \
                         WHERE scope_id = ?1 AND doc_id = ?2 AND version = ?3",
                        params![&scope, &doc, version as i64],
                        |row| row.get(0),
                    )
                    .optional()
            })?;
            match json {
                Some(raw) => {
                    let manifest = decode_stored_manifest(&raw, &scope, &doc, version)?;
                    manifest.validate_structure()?;
                    manifest.validate_identity(&scope, &doc, Some(version))?;
                    Ok(Some(manifest))
                }
                None => Ok(None),
            }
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
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();

        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            let row: Option<(i64, String)> = retry_rusqlite(|| {
                guard
                    .query_row(
                        "SELECT version, manifest_json FROM manifests \
                         WHERE scope_id = ?1 AND doc_id = ?2 \
                         ORDER BY version DESC LIMIT 1",
                        params![&scope, &doc],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
            })?;
            match row {
                Some((row_version, raw)) => {
                    if row_version < 1 {
                        return Err(StoreError::from(CoreError::InvalidVersion(0)));
                    }
                    let ver = row_version as u64;
                    let manifest = decode_stored_manifest(&raw, &scope, &doc, ver)?;
                    manifest.validate_structure()?;
                    manifest.validate_identity(&scope, &doc, Some(ver))?;
                    Ok(Some(manifest))
                }
                None => Ok(None),
            }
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
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();

        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let mut stmt = guard
                    .prepare(
                        "SELECT version, manifest_json FROM manifests \
                         WHERE scope_id = ?1 AND doc_id = ?2 \
                         ORDER BY version ASC",
                    )
                    .map_err(map_sqlite_tx_err)?;
                let rows = stmt
                    .query_map(params![&scope, &doc], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(map_sqlite_tx_err)?;

                let mut summaries = Vec::new();
                for row in rows {
                    let (row_version, raw) = row.map_err(map_sqlite_tx_err)?;
                    if row_version < 1 {
                        return Err(TxAttemptError::Fatal(StoreError::from(
                            CoreError::InvalidVersion(0),
                        )));
                    }
                    let ver = row_version as u64;
                    let manifest = decode_stored_manifest(&raw, &scope, &doc, ver)?;
                    manifest.validate_structure()?;
                    manifest.validate_identity(&scope, &doc, Some(ver))?;
                    summaries.push(manifest.summary());
                }
                Ok(summaries)
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn list_documents(&self, scope_id: &str) -> Result<Vec<DocumentSummary>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();

        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let mut stmt = guard
                    .prepare(
                        "SELECT m.doc_id, m.version, m.manifest_json, c.cnt \
                         FROM manifests m \
                         JOIN ( \
                             SELECT doc_id, MAX(version) AS max_ver, COUNT(*) AS cnt \
                             FROM manifests \
                             WHERE scope_id = ?1 \
                             GROUP BY doc_id \
                         ) c ON m.doc_id = c.doc_id AND m.version = c.max_ver \
                         WHERE m.scope_id = ?1 \
                         ORDER BY m.doc_id ASC",
                    )
                    .map_err(map_sqlite_tx_err)?;
                let rows = stmt
                    .query_map(params![&scope], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                        ))
                    })
                    .map_err(map_sqlite_tx_err)?;

                let mut docs = Vec::new();
                for row in rows {
                    let (doc_id, row_version, raw, cnt) = row.map_err(map_sqlite_tx_err)?;
                    if row_version < 1 {
                        return Err(TxAttemptError::Fatal(StoreError::from(
                            CoreError::InvalidVersion(0),
                        )));
                    }
                    let ver = row_version as u64;
                    let manifest = decode_stored_manifest(&raw, &scope, &doc_id, ver)?;
                    manifest.validate_structure()?;
                    manifest.validate_identity(&scope, &doc_id, Some(ver))?;
                    docs.push(DocumentSummary {
                        scope_id: manifest.scope_id,
                        doc_id: manifest.doc_id,
                        latest_version: manifest.version,
                        version_count: cnt.max(0) as u64,
                        total_bytes: manifest.total_bytes,
                        content_hash: manifest.content_hash,
                        updated_at: manifest.created_at,
                        author: manifest.author,
                        message: manifest.message,
                    });
                }
                Ok(docs)
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}

#[async_trait]
impl ManifestMaintenance for SqliteStore {
    async fn delete_document_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<u64, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        validate_identifier("doc_id", doc_id)?;
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let tx = guard
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(map_sqlite_tx_err)?;
                let deleted = tx
                    .execute(
                        "DELETE FROM manifests WHERE scope_id = ?1 AND doc_id = ?2",
                        params![&scope, &doc],
                    )
                    .map_err(map_sqlite_tx_err)?;
                tx.commit().map_err(map_sqlite_tx_err)?;
                Ok(deleted as u64)
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn delete_scope_manifests(&self, scope_id: &str) -> Result<(u64, u64), StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let tx = guard
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(map_sqlite_tx_err)?;
                let (docs, versions): (i64, i64) = tx
                    .query_row(
                        "SELECT COUNT(DISTINCT doc_id), COUNT(*) FROM manifests WHERE scope_id = ?1",
                        params![&scope],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(map_sqlite_tx_err)?;
                tx.execute("DELETE FROM manifests WHERE scope_id = ?1", params![&scope])
                    .map_err(map_sqlite_tx_err)?;
                tx.commit().map_err(map_sqlite_tx_err)?;
                Ok((docs.max(0) as u64, versions.max(0) as u64))
            })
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
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();
        let versions = versions.to_vec();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let tx = guard
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(map_sqlite_tx_err)?;
                let mut total_deleted = 0u64;
                for batch in versions.chunks(500) {
                    let placeholders: Vec<String> =
                        (0..batch.len()).map(|i| format!("?{}", i + 3)).collect();
                    let sql = format!(
                        "DELETE FROM manifests WHERE scope_id = ?1 AND doc_id = ?2 AND version IN ({})",
                        placeholders.join(", ")
                    );
                    let ver_i64: Vec<i64> = batch.iter().map(|&v| v as i64).collect();
                    let mut refs: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(batch.len() + 2);
                    refs.push(&scope);
                    refs.push(&doc);
                    for v in &ver_i64 {
                        refs.push(v);
                    }
                    let deleted = tx.execute(&sql, refs.as_slice()).map_err(map_sqlite_tx_err)?;
                    total_deleted += deleted as u64;
                }
                tx.commit().map_err(map_sqlite_tx_err)?;
                Ok(total_deleted)
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn list_scope_manifests(&self, scope_id: &str) -> Result<Vec<Manifest>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let mut stmt = guard
                    .prepare(
                        "SELECT doc_id, version, manifest_json FROM manifests \
                         WHERE scope_id = ?1 ORDER BY doc_id ASC, version ASC",
                    )
                    .map_err(map_sqlite_tx_err)?;
                let rows = stmt
                    .query_map(params![&scope], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(map_sqlite_tx_err)?;
                let mut out = Vec::new();
                for row in rows {
                    let (doc_id, row_ver, raw) = row.map_err(map_sqlite_tx_err)?;
                    if row_ver < 1 {
                        return Err(TxAttemptError::Fatal(StoreError::from(
                            CoreError::InvalidVersion(0),
                        )));
                    }
                    let ver = row_ver as u64;
                    let manifest = decode_stored_manifest(&raw, &scope, &doc_id, ver)?;
                    manifest.validate_structure()?;
                    manifest.validate_identity(&scope, &doc_id, Some(ver))?;
                    out.push(manifest);
                }
                Ok(out)
            })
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
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        let doc = doc_id.to_string();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let mut stmt = guard
                    .prepare(
                        "SELECT version, manifest_json FROM manifests \
                         WHERE scope_id = ?1 AND doc_id = ?2 ORDER BY version ASC",
                    )
                    .map_err(map_sqlite_tx_err)?;
                let rows = stmt
                    .query_map(params![&scope, &doc], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(map_sqlite_tx_err)?;
                let mut out = Vec::new();
                for row in rows {
                    let (row_ver, raw) = row.map_err(map_sqlite_tx_err)?;
                    if row_ver < 1 {
                        return Err(TxAttemptError::Fatal(StoreError::from(
                            CoreError::InvalidVersion(0),
                        )));
                    }
                    let ver = row_ver as u64;
                    let manifest = decode_stored_manifest(&raw, &scope, &doc, ver)?;
                    manifest.validate_structure()?;
                    manifest.validate_identity(&scope, &doc, Some(ver))?;
                    out.push(manifest);
                }
                Ok(out)
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn put_manifest_exact(
        &self,
        manifest: &Manifest,
    ) -> Result<ImportManifestOutcome, StoreError> {
        manifest.validate_structure()?;
        let conn = Arc::clone(&self.conn);
        let manifest = manifest.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let tx = guard
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(map_sqlite_tx_err)?;
                let existing_raw: Option<String> = tx
                    .query_row(
                        "SELECT manifest_json FROM manifests \
                         WHERE scope_id = ?1 AND doc_id = ?2 AND version = ?3",
                        params![&manifest.scope_id, &manifest.doc_id, manifest.version as i64],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(map_sqlite_tx_err)?;
                if let Some(raw) = existing_raw {
                    let existing = decode_stored_manifest(
                        &raw,
                        &manifest.scope_id,
                        &manifest.doc_id,
                        manifest.version,
                    )?;
                    if existing == manifest {
                        return Ok(ImportManifestOutcome::SkippedIdentical);
                    }
                    return Err(TxAttemptError::Fatal(StoreError::Integrity(format!(
                        "import conflict: {}/{} v{} already exists with different content or metadata",
                        manifest.scope_id, manifest.doc_id, manifest.version
                    ))));
                }
                let json = serde_json::to_string(&manifest)?;
                tx.execute(
                    "INSERT INTO manifests \
                     (scope_id, doc_id, version, parent_version, restored_from, created_at, \
                      author, message, total_bytes, content_hash, manifest_json) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        &manifest.scope_id,
                        &manifest.doc_id,
                        manifest.version as i64,
                        manifest.parent_version.map(|v| v as i64),
                        manifest.restored_from.map(|v| v as i64),
                        &manifest.created_at,
                        &manifest.author,
                        &manifest.message,
                        manifest.total_bytes as i64,
                        manifest.content_hash.as_str(),
                        &json,
                    ],
                )
                .map_err(map_sqlite_tx_err)?;
                tx.commit().map_err(map_sqlite_tx_err)?;
                Ok(ImportManifestOutcome::Inserted)
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}

#[async_trait]
impl ChunkMaintenance for SqliteStore {
    async fn list_scope_chunks(&self, scope_id: &str) -> Result<Vec<StoredChunkMeta>, StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let mut stmt = guard
                    .prepare(
                        "SELECT hash, size, created_at FROM chunks \
                         WHERE scope_id = ?1 ORDER BY hash ASC",
                    )
                    .map_err(map_sqlite_tx_err)?;
                let rows = stmt
                    .query_map(params![&scope], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(map_sqlite_tx_err)?;
                let mut out = Vec::new();
                for row in rows {
                    let (hash_str, size, created_at) = row.map_err(map_sqlite_tx_err)?;
                    let hash = ChunkHash::parse(hash_str)?;
                    let created_at_unix = parse_rfc3339_to_unix_nanos(&created_at)?;
                    out.push(StoredChunkMeta {
                        hash,
                        size: size.max(0) as u64,
                        created_at_unix,
                    });
                }
                Ok(out)
            })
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
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        let hashes = hashes.to_vec();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let tx = guard
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(map_sqlite_tx_err)?;
                let mut deleted_chunks = 0u64;
                let mut deleted_bytes = 0u64;
                {
                    let mut select_stmt = tx
                        .prepare_cached(
                            "SELECT size, created_at FROM chunks WHERE scope_id = ?1 AND hash = ?2",
                        )
                        .map_err(map_sqlite_tx_err)?;
                    let mut delete_stmt = tx
                        .prepare_cached(
                            "DELETE FROM chunks WHERE scope_id = ?1 AND hash = ?2",
                        )
                        .map_err(map_sqlite_tx_err)?;
                    for hash in &hashes {
                        let row: Option<(i64, String)> = select_stmt
                            .query_row(params![&scope, hash.as_str()], |r| {
                                Ok((r.get(0)?, r.get(1)?))
                            })
                            .optional()
                            .map_err(map_sqlite_tx_err)?;
                        if let Some((size, created_at)) = row {
                            if let Some(cutoff) = created_before_unix {
                                let created_unix = parse_rfc3339_to_unix_nanos(&created_at)?;
                                if created_unix > cutoff {
                                    continue;
                                }
                            }
                            let changed = delete_stmt
                                .execute(params![&scope, hash.as_str()])
                                .map_err(map_sqlite_tx_err)?;
                            if changed > 0 {
                                deleted_chunks += changed as u64;
                                deleted_bytes += size.max(0) as u64;
                            }
                        }
                    }
                }
                tx.commit().map_err(map_sqlite_tx_err)?;
                Ok((deleted_chunks, deleted_bytes))
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }

    async fn delete_scope_chunks(&self, scope_id: &str) -> Result<(u64, u64), StoreError> {
        validate_identifier("scope_id", scope_id)?;
        let conn = Arc::clone(&self.conn);
        let scope = scope_id.to_string();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|e| StoreError::Internal(format!("poisoned lock: {}", e)))?;
            retry_tx(|| {
                let tx = guard
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(map_sqlite_tx_err)?;
                let (count, bytes): (i64, i64) = tx
                    .query_row(
                        "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM chunks WHERE scope_id = ?1",
                        params![&scope],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(map_sqlite_tx_err)?;
                tx.execute("DELETE FROM chunks WHERE scope_id = ?1", params![&scope])
                    .map_err(map_sqlite_tx_err)?;
                tx.commit().map_err(map_sqlite_tx_err)?;
                Ok((count.max(0) as u64, bytes.max(0) as u64))
            })
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}
