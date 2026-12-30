use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use textcas_core::{
    validate_identifier, verify_chunk, ChunkHash, ChunkPayload, CoreError, HashAlg, Manifest,
    VersionSummary, SCHEMA_VERSION,
};

use crate::error::StoreError;
use crate::time::utc_now_rfc3339;
use crate::traits::{
    normalize_chunks_for_write, AppendResult, ChunkStore, ManifestDraft, ManifestStore,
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

impl SqliteStore {
    /// Open or create a SQLite TextCAS database file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        if let Some(parent) = path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(sqlite_err)?;
        Self::init(conn)
    }

    /// Create an in-memory SQLite database (useful for tests).
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory().map_err(sqlite_err)?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(sqlite_err)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(sqlite_err)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(sqlite_err)?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(sqlite_err)?;
        conn.execute_batch(SCHEMA_SQL).map_err(sqlite_err)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }
}

fn sqlite_err(err: rusqlite::Error) -> StoreError {
    StoreError::Sqlite(err.to_string())
}

#[async_trait]
impl ChunkStore for SqliteStore {
    async fn put_chunks(
        &self,
        scope_id: &str,
        chunks: &[ChunkPayload],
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
            let tx = guard
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err)?;
            let now = utc_now_rfc3339();
            let mut inserted = 0usize;
            {
                let mut insert_stmt = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO chunks (scope_id, hash, size, data, created_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .map_err(sqlite_err)?;
                let mut select_stmt = tx
                    .prepare_cached(
                        "SELECT size, data FROM chunks WHERE scope_id = ?1 AND hash = ?2",
                    )
                    .map_err(sqlite_err)?;
                for chunk in &payloads {
                    let expected_size = chunk.bytes.len() as u64;
                    let changed = insert_stmt
                        .execute(params![
                            &scope,
                            chunk.hash.as_str(),
                            expected_size as i64,
                            &chunk.bytes,
                            &now,
                        ])
                        .map_err(sqlite_err)?;
                    if changed == 0 {
                        // Existing chunk (or concurrent insert): verify stored payload before reuse.
                        let (stored_size, stored_data): (i64, Vec<u8>) = select_stmt
                            .query_row(params![&scope, chunk.hash.as_str()], |row| {
                                Ok((row.get(0)?, row.get(1)?))
                            })
                            .map_err(sqlite_err)?;
                        if stored_size < 0 || (stored_size as u64) != expected_size {
                            return Err(StoreError::from(CoreError::SizeMismatch {
                                hash: chunk.hash.clone(),
                                expected: expected_size,
                                actual: stored_size.max(0) as u64,
                            }));
                        }
                        let _ = verify_chunk(
                            HashAlg::Sha256,
                            &chunk.hash,
                            expected_size,
                            &stored_data,
                        )?;
                    } else {
                        inserted += changed;
                    }
                }
            }
            tx.commit().map_err(sqlite_err)?;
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
            let mut out = HashMap::with_capacity(hashes.len());

            // Batch in groups of 500 to stay safely below SQLite parameter limits.
            for batch in hashes.chunks(500) {
                let placeholders: Vec<String> =
                    (0..batch.len()).map(|i| format!("?{}", i + 2)).collect();
                let sql = format!(
                    "SELECT hash, data FROM chunks WHERE scope_id = ?1 AND hash IN ({})",
                    placeholders.join(", ")
                );
                let mut stmt = guard.prepare(&sql).map_err(sqlite_err)?;
                let hash_strs: Vec<&str> = batch.iter().map(ChunkHash::as_str).collect();
                let mut refs: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(hash_strs.len() + 1);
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
                    .map_err(sqlite_err)?;

                for row in rows {
                    let (h, data) = row.map_err(sqlite_err)?;
                    let parsed = ChunkHash::parse(h)?;
                    out.insert(parsed, data);
                }
            }

            Ok(out)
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
            let exists: Option<i64> = guard
                .query_row(
                    "SELECT 1 FROM chunks WHERE scope_id = ?1 AND hash = ?2 LIMIT 1",
                    params![&scope, &hash_str],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sqlite_err)?;
            Ok(exists.is_some())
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
            let tx = guard
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err)?;

            let latest_row: Option<(i64, String)> = tx
                .query_row(
                    "SELECT version, manifest_json FROM manifests \
                     WHERE scope_id = ?1 AND doc_id = ?2 \
                     ORDER BY version DESC LIMIT 1",
                    params![&draft.scope_id, &draft.doc_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(sqlite_err)?;

            let latest_u64 = match &latest_row {
                Some((row_version, _)) => {
                    if *row_version < 1 {
                        return Err(StoreError::from(CoreError::InvalidVersion(0)));
                    }
                    *row_version as u64
                }
                None => 0,
            };

            if let Some(expected) = draft.expected_version {
                if latest_u64 != expected {
                    return Err(StoreError::VersionConflict {
                        scope_id: draft.scope_id,
                        doc_id: draft.doc_id,
                        expected,
                        actual: latest_u64,
                    });
                }
            }

            if draft.skip_if_unchanged {
                if let Some((_, raw)) = latest_row {
                    let existing: Manifest = serde_json::from_str(&raw)?;
                    existing.validate_structure()?;
                    existing.validate_identity(&draft.scope_id, &draft.doc_id, Some(latest_u64))?;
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
            .map_err(sqlite_err)?;

            tx.commit().map_err(sqlite_err)?;
            Ok(AppendResult {
                manifest,
                unchanged: false,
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
            let json: Option<String> = guard
                .query_row(
                    "SELECT manifest_json FROM manifests \
                     WHERE scope_id = ?1 AND doc_id = ?2 AND version = ?3",
                    params![&scope, &doc, version as i64],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sqlite_err)?;
            match json {
                Some(raw) => {
                    let manifest: Manifest = serde_json::from_str(&raw)?;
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
            let row: Option<(i64, String)> = guard
                .query_row(
                    "SELECT version, manifest_json FROM manifests \
                     WHERE scope_id = ?1 AND doc_id = ?2 \
                     ORDER BY version DESC LIMIT 1",
                    params![&scope, &doc],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(sqlite_err)?;
            match row {
                Some((row_version, raw)) => {
                    if row_version < 1 {
                        return Err(StoreError::from(CoreError::InvalidVersion(0)));
                    }
                    let manifest: Manifest = serde_json::from_str(&raw)?;
                    manifest.validate_structure()?;
                    manifest.validate_identity(&scope, &doc, Some(row_version as u64))?;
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
            let mut stmt = guard
                .prepare(
                    "SELECT version, manifest_json FROM manifests \
                     WHERE scope_id = ?1 AND doc_id = ?2 \
                     ORDER BY version ASC",
                )
                .map_err(sqlite_err)?;
            let rows = stmt
                .query_map(params![&scope, &doc], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(sqlite_err)?;

            let mut summaries = Vec::new();
            for row in rows {
                let (row_version, raw) = row.map_err(sqlite_err)?;
                if row_version < 1 {
                    return Err(StoreError::from(CoreError::InvalidVersion(0)));
                }
                let manifest: Manifest = serde_json::from_str(&raw)?;
                manifest.validate_structure()?;
                manifest.validate_identity(&scope, &doc, Some(row_version as u64))?;
                summaries.push(manifest.summary());
            }
            Ok(summaries)
        })
        .await
        .map_err(|e| StoreError::Internal(format!("blocking task failed: {}", e)))?
    }
}
