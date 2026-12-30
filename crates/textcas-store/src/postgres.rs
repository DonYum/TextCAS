//! PostgreSQL reference store. Install spec/postgres.sql before connecting.
use std::collections::HashMap;
use std::time::SystemTime;

use async_trait::async_trait;
use deadpool_postgres::{Manager, Pool};
use textcas_core::{
    tree::missing_chunks, validate_identifier, verify_chunk, verify_manifest_integrity, ChunkHash,
    ChunkPayload, CoreError, HashAlg, Manifest, VersionSummary, SCHEMA_VERSION,
};
use tokio_postgres::{Config, GenericClient, IsolationLevel, NoTls, Row, Transaction};

use crate::time::{system_time_to_unix_nanos, unix_nanos_to_system_time, utc_now_rfc3339};
use crate::traits::{
    AtomicWriter, ChunkMaintenance, ImportManifestOutcome, ManifestMaintenance, StoredChunkMeta,
};
use crate::{
    ChunkStore, ChunkStoreStats, DocumentSummary, ManifestDraft, ManifestStore, SaveOptions,
    SaveResult, StoreError,
};

#[derive(Clone)]
pub struct PostgresStore {
    pool: Pool,
}

type Result<T> = std::result::Result<T, StoreError>;

impl PostgresStore {
    /// Plain transport for a local database or trusted tunnel. For TLS use from_pool.
    pub async fn connect(url: &str) -> Result<Self> {
        let config = url.parse::<Config>()?;
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(16)
            .build()
            .map_err(|e| StoreError::Internal(e.to_string()))?;
        Self::from_pool(pool).await
    }

    pub async fn from_pool(pool: Pool) -> Result<Self> {
        let store = Self { pool };
        let db = store.client().await?;
        let installed: bool = db
            .query_one(
                "SELECT to_regclass('textcas_chunks') IS NOT NULL
                AND to_regclass('textcas_manifests') IS NOT NULL",
                &[],
            )
            .await?
            .try_get(0)?;
        if !installed {
            return Err(StoreError::Internal(
                "missing PostgreSQL tables, ask the administrator to apply spec/postgres.sql"
                    .into(),
            ));
        }
        Ok(store)
    }

    async fn client(&self) -> Result<deadpool_postgres::Client> {
        self.pool
            .get()
            .await
            .map_err(|e| StoreError::Internal(e.to_string()))
    }
}

fn identity(scope: &str, doc: &str) -> Result<()> {
    validate_identifier("scope_id", scope)?;
    validate_identifier("doc_id", doc)?;
    Ok(())
}

fn bigint(n: u64) -> Result<i64> {
    i64::try_from(n).map_err(|_| CoreError::InvalidVersion(n).into())
}

async fn lock_document(
    tx: &Transaction<'_>,
    scope: &str,
    doc: &str,
    expected: Option<u64>,
) -> Result<i64> {
    identity(scope, doc)?;
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))",
        &[&scope, &doc],
    )
    .await?;
    // Take a fresh READ COMMITTED snapshot after any wait for the previous writer.
    let latest: i64 = tx
        .query_one(
            "SELECT COALESCE(MAX(version), 0) FROM textcas_manifests
         WHERE scope_id = $1 AND doc_id = $2",
            &[&scope, &doc],
        )
        .await?
        .try_get(0)?;
    if let Some(expected) = expected {
        if expected != latest as u64 {
            return Err(StoreError::VersionConflict {
                scope_id: scope.into(),
                doc_id: doc.into(),
                expected,
                actual: latest as u64,
            });
        }
    }
    latest
        .checked_add(1)
        .ok_or_else(|| StoreError::Internal("version overflow".into()))
}

async fn read_chunks(
    db: &(impl GenericClient + Sync),
    scope: &str,
    hashes: &[ChunkHash],
) -> Result<HashMap<ChunkHash, Vec<u8>>> {
    validate_identifier("scope_id", scope)?;
    let mut result = HashMap::new();
    if hashes.is_empty() {
        return Ok(result);
    }
    let keys: Vec<_> = hashes.iter().map(ChunkHash::as_str).collect();
    let rows = db
        .query(
            "SELECT hash, size, body FROM textcas_chunks
                         WHERE scope_id = $1 AND hash = ANY($2)",
            &[&scope, &keys],
        )
        .await?;
    for row in rows {
        let hash = ChunkHash::parse(row.try_get::<_, String>(0)?)?;
        let size: i64 = row.try_get(1)?;
        let bytes: Vec<u8> = row.try_get(2)?;
        if size < 0 || size as usize != bytes.len() {
            return Err(CoreError::SizeMismatch {
                hash,
                expected: size as u64,
                actual: bytes.len() as u64,
            }
            .into());
        }
        let bytes = crate::codec::decode(&hash, bytes)?;
        verify_chunk(HashAlg::Sha256, &hash, bytes.len() as u64, &bytes)?;
        result.insert(hash, bytes);
    }
    Ok(result)
}

async fn verify_stored(db: &(impl GenericClient + Sync), m: &Manifest) -> Result<()> {
    let mut bodies = HashMap::new();
    loop {
        let keys = missing_chunks(m, &bodies)?;
        if keys.is_empty() {
            break;
        }
        bodies.extend(read_chunks(db, &m.scope_id, &keys).await?);
        if let Some(hash) = keys.into_iter().find(|h| !bodies.contains_key(h)) {
            return Err(CoreError::MissingChunk { hash }.into());
        }
    }
    verify_manifest_integrity(m, &bodies)?;
    Ok(())
}

async fn write_chunks(
    tx: &Transaction<'_>,
    scope: &str,
    chunks: &[ChunkPayload],
    compress: bool,
) -> Result<usize> {
    validate_identifier("scope_id", scope)?;
    if chunks.is_empty() {
        return Ok(0);
    }
    let chunks = crate::normalize_chunks_for_write(chunks)?;
    let mut keys = Vec::with_capacity(chunks.len());
    let mut bodies = Vec::with_capacity(chunks.len());
    for c in &chunks {
        keys.push(c.hash.as_str());
        bodies.push(crate::codec::encode(&c.bytes, compress)?);
    }
    let inserted = tx
        .execute(
            "INSERT INTO textcas_chunks (scope_id, hash, size, body)
         SELECT $1, h, octet_length(b), b FROM unnest($2::text[], $3::bytea[]) AS t(h,b)
         ORDER BY h COLLATE \"C\" ON CONFLICT (scope_id, hash) DO NOTHING",
            &[&scope, &keys, &bodies],
        )
        .await?;
    Ok(inserted as usize)
}

#[async_trait]
impl ChunkStore for PostgresStore {
    async fn put_chunks(&self, scope: &str, chunks: &[ChunkPayload]) -> Result<usize> {
        self.put_with_encoding(scope, chunks, false).await
    }
    async fn put_with_encoding(
        &self,
        scope: &str,
        chunks: &[ChunkPayload],
        compress: bool,
    ) -> Result<usize> {
        let mut db = self.client().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        let count = write_chunks(&tx, scope, chunks, compress).await?;
        // A conflicting insert may have committed after the INSERT snapshot. Read in
        // a new statement and verify every reused body before publishing a version.
        if count < chunks.len() {
            let hashes: Vec<_> = chunks.iter().map(|c| c.hash.clone()).collect();
            let stored = read_chunks(&*tx, scope, &hashes).await?;
            for c in chunks {
                if !stored.contains_key(&c.hash) {
                    return Err(CoreError::MissingChunk {
                        hash: c.hash.clone(),
                    }
                    .into());
                }
            }
        }
        tx.commit().await?;
        Ok(count)
    }

    async fn get_chunks(
        &self,
        scope: &str,
        hashes: &[ChunkHash],
    ) -> Result<HashMap<ChunkHash, Vec<u8>>> {
        let db = self.client().await?;
        read_chunks(&**db, scope, hashes).await
    }

    async fn has_chunk(&self, scope: &str, hash: &ChunkHash) -> Result<bool> {
        validate_identifier("scope_id", scope)?;
        let db = self.client().await?;
        Ok(db
            .query_opt(
                "SELECT 1 FROM textcas_chunks WHERE scope_id = $1 AND hash = $2",
                &[&scope, &hash.as_str()],
            )
            .await?
            .is_some())
    }

    async fn chunk_stats(&self, scope: &str) -> Result<ChunkStoreStats> {
        validate_identifier("scope_id", scope)?;
        let db = self.client().await?;
        let row = db
            .query_one(
                "SELECT COUNT(*)::bigint, COALESCE(SUM(size), 0)::bigint
                 FROM textcas_chunks WHERE scope_id = $1",
                &[&scope],
            )
            .await?;
        let count: i64 = row.try_get(0)?;
        let bytes: i64 = row.try_get(1)?;
        Ok(ChunkStoreStats {
            unique_chunks: count.max(0) as u64,
            stored_bytes: bytes.max(0) as u64,
        })
    }
}

fn decode(row: Row, scope: &str, doc: &str) -> Result<Manifest> {
    let version: i64 = row.try_get(0)?;
    if version < 1 {
        return Err(CoreError::InvalidVersion(0).into());
    }
    let raw: String = row.try_get(1)?;
    let m: Manifest = serde_json::from_str(&raw).map_err(|e| {
        StoreError::Integrity(format!(
            "corrupted manifest JSON for {}/{} v{}: {}",
            scope, doc, version, e
        ))
    })?;
    m.validate_structure()?;
    m.validate_identity(scope, doc, Some(version as u64))?;
    Ok(m)
}

async fn fetch(
    db: &(impl GenericClient + Sync),
    scope: &str,
    doc: &str,
    version: Option<u64>,
) -> Result<Option<Manifest>> {
    identity(scope, doc)?;
    let version = version.map(bigint).transpose()?;
    db.query_opt(
        "SELECT version, manifest::text FROM textcas_manifests
         WHERE scope_id = $1 AND doc_id = $2 AND ($3::bigint IS NULL OR version = $3)
         ORDER BY version DESC LIMIT 1",
        &[&scope, &doc, &version],
    )
    .await?
    .map(|r| decode(r, scope, doc))
    .transpose()
}

async fn insert(tx: &Transaction<'_>, draft: ManifestDraft, next: i64) -> Result<Manifest> {
    let parent = (next > 1).then_some(next - 1);
    let m = Manifest {
        schema: SCHEMA_VERSION,
        scope_id: draft.scope_id,
        doc_id: draft.doc_id,
        version: next as u64,
        parent_version: parent.map(|p| p as u64),
        restored_from: draft.restored_from,
        hash_alg: draft.hash_alg,
        created_at: draft.created_at,
        author: draft.author,
        message: draft.message,
        total_bytes: draft.total_bytes,
        content_hash: draft.content_hash,
        entries: draft.entries,
    };
    m.validate_structure()?;
    // The fresh snapshot includes any insert we waited for on conflict.
    // Verify reused bodies together with all other references before publication.
    verify_stored(tx, &m).await?;
    let restored = m.restored_from.map(bigint).transpose()?;
    tx.execute(
        "INSERT INTO textcas_manifests
         (scope_id, doc_id, version, parent_version, restored_from, manifest)
         VALUES ($1, $2, $3, $4, $5, $6::text::jsonb)",
        &[
            &m.scope_id,
            &m.doc_id,
            &next,
            &parent,
            &restored,
            &serde_json::to_string(&m)?,
        ],
    )
    .await?;
    Ok(m)
}

#[async_trait]
impl AtomicWriter for PostgresStore {
    async fn save(&self, draft: ManifestDraft, chunks: &[ChunkPayload]) -> Result<SaveResult> {
        self.save_with_encoding(draft, chunks, false).await
    }
    async fn save_with_encoding(
        &self,
        draft: ManifestDraft,
        chunks: &[ChunkPayload],
        compress: bool,
    ) -> Result<SaveResult> {
        let mut db = self.client().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        let next =
            lock_document(&tx, &draft.scope_id, &draft.doc_id, draft.expected_version).await?;
        if draft.skip_if_unchanged && next > 1 {
            if let Some(m) = fetch(&*tx, &draft.scope_id, &draft.doc_id, None).await? {
                if m.hash_alg == draft.hash_alg
                    && m.total_bytes == draft.total_bytes
                    && m.content_hash == draft.content_hash
                {
                    verify_stored(&*tx, &m).await?;
                    tx.commit().await?;
                    return Ok(SaveResult {
                        manifest: m,
                        chunks_written: 0,
                        chunks_reused: 0,
                        unchanged: true,
                    });
                }
            }
        }
        let chunks_written = write_chunks(&tx, &draft.scope_id, chunks, compress).await?;
        let manifest = insert(&tx, draft, next).await?;
        tx.commit().await?;
        Ok(SaveResult {
            manifest,
            chunks_written,
            chunks_reused: chunks.len() - chunks_written,
            unchanged: false,
        })
    }

    async fn restore(
        &self,
        scope: &str,
        doc: &str,
        target: u64,
        opts: SaveOptions,
    ) -> Result<Manifest> {
        let mut db = self.client().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        let next = lock_document(&tx, scope, doc, opts.expected_version).await?;
        let m = fetch(&*tx, scope, doc, Some(target))
            .await?
            .ok_or_else(|| StoreError::VersionNotFound {
                scope_id: scope.into(),
                doc_id: doc.into(),
                version: target,
            })?;
        let draft = ManifestDraft {
            scope_id: m.scope_id,
            doc_id: m.doc_id,
            restored_from: Some(target),
            expected_version: opts.expected_version,
            skip_if_unchanged: false,
            created_at: opts.created_at.unwrap_or_else(utc_now_rfc3339),
            author: opts.author,
            message: opts
                .message
                .or_else(|| Some(format!("restore version {}", target))),
            hash_alg: m.hash_alg,
            total_bytes: m.total_bytes,
            content_hash: m.content_hash,
            entries: m.entries,
        };
        let result = insert(&tx, draft, next).await?;
        tx.commit().await?;
        Ok(result)
    }
}

#[async_trait]
impl ManifestStore for PostgresStore {
    fn atomic_writer(&self) -> Option<&dyn AtomicWriter> {
        Some(self)
    }

    async fn append_manifest(&self, draft: ManifestDraft) -> Result<crate::AppendResult> {
        let r = self.save(draft, &[]).await?;
        Ok(crate::AppendResult {
            manifest: r.manifest,
            unchanged: r.unchanged,
        })
    }

    async fn get_manifest(&self, scope: &str, doc: &str, version: u64) -> Result<Option<Manifest>> {
        let db = self.client().await?;
        fetch(&**db, scope, doc, Some(version)).await
    }

    async fn get_latest_manifest(&self, scope: &str, doc: &str) -> Result<Option<Manifest>> {
        let db = self.client().await?;
        fetch(&**db, scope, doc, None).await
    }

    async fn list_manifests(&self, scope: &str, doc: &str) -> Result<Vec<VersionSummary>> {
        identity(scope, doc)?;
        let db = self.client().await?;
        db.query(
            "SELECT version, manifest::text FROM textcas_manifests
                  WHERE scope_id = $1 AND doc_id = $2 ORDER BY version",
            &[&scope, &doc],
        )
        .await?
        .into_iter()
        .map(|r| Ok(decode(r, scope, doc)?.summary()))
        .collect()
    }

    async fn list_documents(&self, scope: &str) -> Result<Vec<DocumentSummary>> {
        validate_identifier("scope_id", scope)?;
        let db = self.client().await?;
        let rows = db
            .query(
                "SELECT m.doc_id, m.version, m.manifest::text, c.cnt::bigint
                 FROM textcas_manifests m
                 JOIN (
                     SELECT doc_id, MAX(version) AS max_ver, COUNT(*) AS cnt
                     FROM textcas_manifests
                     WHERE scope_id = $1
                     GROUP BY doc_id
                 ) c ON m.doc_id = c.doc_id AND m.version = c.max_ver
                 WHERE m.scope_id = $1
                 ORDER BY m.doc_id ASC",
                &[&scope],
            )
            .await?;
        let mut docs = Vec::with_capacity(rows.len());
        for row in rows {
            let doc_id: String = row.try_get(0)?;
            let version: i64 = row.try_get(1)?;
            if version < 1 {
                return Err(CoreError::InvalidVersion(0).into());
            }
            let raw: String = row.try_get(2)?;
            let cnt: i64 = row.try_get(3)?;
            let m: Manifest = serde_json::from_str(&raw).map_err(|e| {
                StoreError::Integrity(format!(
                    "corrupted manifest JSON for {}/{} v{}: {}",
                    scope, doc_id, version, e
                ))
            })?;
            m.validate_structure()?;
            m.validate_identity(scope, &doc_id, Some(version as u64))?;
            docs.push(DocumentSummary {
                scope_id: m.scope_id,
                doc_id: m.doc_id,
                latest_version: m.version,
                version_count: cnt.max(0) as u64,
                total_bytes: m.total_bytes,
                content_hash: m.content_hash,
                updated_at: m.created_at,
                author: m.author,
                message: m.message,
            });
        }
        Ok(docs)
    }
}

#[async_trait]
impl ManifestMaintenance for PostgresStore {
    async fn delete_document_manifests(&self, scope: &str, doc: &str) -> Result<u64> {
        identity(scope, doc)?;
        let mut db = self.client().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))",
            &[&scope, &doc],
        )
        .await?;
        let deleted = tx
            .execute(
                "DELETE FROM textcas_manifests WHERE scope_id = $1 AND doc_id = $2",
                &[&scope, &doc],
            )
            .await?;
        tx.commit().await?;
        Ok(deleted)
    }

    async fn delete_scope_manifests(&self, scope: &str) -> Result<(u64, u64)> {
        validate_identifier("scope_id", scope)?;
        let mut db = self.client().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        let row = tx
            .query_one(
                "SELECT COUNT(DISTINCT doc_id)::bigint, COUNT(*)::bigint
                 FROM textcas_manifests WHERE scope_id = $1",
                &[&scope],
            )
            .await?;
        let docs: i64 = row.try_get(0)?;
        let versions: i64 = row.try_get(1)?;
        tx.execute(
            "DELETE FROM textcas_manifests WHERE scope_id = $1",
            &[&scope],
        )
        .await?;
        tx.commit().await?;
        Ok((docs.max(0) as u64, versions.max(0) as u64))
    }

    async fn delete_manifest_versions(
        &self,
        scope: &str,
        doc: &str,
        versions: &[u64],
    ) -> Result<u64> {
        identity(scope, doc)?;
        if versions.is_empty() {
            return Ok(0);
        }
        let ver_i64: Vec<i64> = versions.iter().map(|&v| bigint(v)).collect::<Result<_>>()?;
        let mut db = self.client().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))",
            &[&scope, &doc],
        )
        .await?;
        let deleted = tx
            .execute(
                "DELETE FROM textcas_manifests
                 WHERE scope_id = $1 AND doc_id = $2 AND version = ANY($3)",
                &[&scope, &doc, &ver_i64],
            )
            .await?;
        tx.commit().await?;
        Ok(deleted)
    }

    async fn list_scope_manifests(&self, scope: &str) -> Result<Vec<Manifest>> {
        validate_identifier("scope_id", scope)?;
        let db = self.client().await?;
        let rows = db
            .query(
                "SELECT doc_id, version, manifest::text
                 FROM textcas_manifests
                 WHERE scope_id = $1
                 ORDER BY doc_id ASC, version ASC",
                &[&scope],
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let doc_id: String = row.try_get(0)?;
            let version: i64 = row.try_get(1)?;
            if version < 1 {
                return Err(CoreError::InvalidVersion(0).into());
            }
            let raw: String = row.try_get(2)?;
            let m: Manifest = serde_json::from_str(&raw).map_err(|e| {
                StoreError::Integrity(format!(
                    "corrupted manifest JSON for {}/{} v{}: {}",
                    scope, doc_id, version, e
                ))
            })?;
            m.validate_structure()?;
            m.validate_identity(scope, &doc_id, Some(version as u64))?;
            out.push(m);
        }
        Ok(out)
    }

    async fn list_doc_manifests(&self, scope: &str, doc: &str) -> Result<Vec<Manifest>> {
        identity(scope, doc)?;
        let db = self.client().await?;
        db.query(
            "SELECT version, manifest::text FROM textcas_manifests
             WHERE scope_id = $1 AND doc_id = $2 ORDER BY version ASC",
            &[&scope, &doc],
        )
        .await?
        .into_iter()
        .map(|r| decode(r, scope, doc))
        .collect()
    }

    async fn put_manifest_exact(&self, manifest: &Manifest) -> Result<ImportManifestOutcome> {
        manifest.validate_structure()?;
        let ver_i64 = bigint(manifest.version)?;
        let parent_i64 = manifest.parent_version.map(bigint).transpose()?;
        let restored_i64 = manifest.restored_from.map(bigint).transpose()?;

        let mut db = self.client().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))",
            &[&manifest.scope_id, &manifest.doc_id],
        )
        .await?;

        if let Some(existing) = fetch(
            &*tx,
            &manifest.scope_id,
            &manifest.doc_id,
            Some(manifest.version),
        )
        .await?
        {
            if existing == *manifest {
                tx.commit().await?;
                return Ok(ImportManifestOutcome::SkippedIdentical);
            }
            return Err(StoreError::Integrity(format!(
                "import conflict: {}/{} v{} already exists with different content or metadata",
                manifest.scope_id, manifest.doc_id, manifest.version
            )));
        }

        // Verify all referenced chunks (including recursive tree nodes) exist and pass integrity
        // before inserting manifest.
        verify_stored(&*tx, manifest).await?;

        tx.execute(
            "INSERT INTO textcas_manifests
             (scope_id, doc_id, version, parent_version, restored_from, manifest)
             VALUES ($1, $2, $3, $4, $5, $6::text::jsonb)",
            &[
                &manifest.scope_id,
                &manifest.doc_id,
                &ver_i64,
                &parent_i64,
                &restored_i64,
                &serde_json::to_string(manifest)?,
            ],
        )
        .await?;
        tx.commit().await?;
        Ok(ImportManifestOutcome::Inserted)
    }
}

#[async_trait]
impl ChunkMaintenance for PostgresStore {
    async fn list_scope_chunks(&self, scope: &str) -> Result<Vec<StoredChunkMeta>> {
        validate_identifier("scope_id", scope)?;
        let db = self.client().await?;
        let rows = db
            .query(
                "SELECT hash, size, created_at FROM textcas_chunks
                 WHERE scope_id = $1 ORDER BY hash COLLATE \"C\" ASC",
                &[&scope],
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let hash = ChunkHash::parse(row.try_get::<_, String>(0)?)?;
            let size: i64 = row.try_get(1)?;
            let created_at: SystemTime = row.try_get(2)?;
            out.push(StoredChunkMeta {
                hash,
                size: size.max(0) as u64,
                created_at_unix: system_time_to_unix_nanos(created_at),
            });
        }
        Ok(out)
    }

    async fn delete_chunks(
        &self,
        scope: &str,
        hashes: &[ChunkHash],
        created_before_unix: Option<(i64, u32)>,
    ) -> Result<(u64, u64)> {
        validate_identifier("scope_id", scope)?;
        if hashes.is_empty() {
            return Ok((0, 0));
        }
        let keys: Vec<&str> = hashes.iter().map(ChunkHash::as_str).collect();
        let db = self.client().await?;
        let rows = match created_before_unix {
            Some(cutoff) => {
                let cutoff_time = unix_nanos_to_system_time(cutoff);
                db.query(
                    "DELETE FROM textcas_chunks
                     WHERE scope_id = $1 AND hash = ANY($2) AND created_at <= $3
                     RETURNING size",
                    &[&scope, &keys, &cutoff_time],
                )
                .await?
            }
            None => {
                db.query(
                    "DELETE FROM textcas_chunks
                     WHERE scope_id = $1 AND hash = ANY($2)
                     RETURNING size",
                    &[&scope, &keys],
                )
                .await?
            }
        };
        let mut deleted_chunks = 0u64;
        let mut deleted_bytes = 0u64;
        for row in rows {
            let size: i64 = row.try_get(0)?;
            deleted_chunks += 1;
            deleted_bytes += size.max(0) as u64;
        }
        Ok((deleted_chunks, deleted_bytes))
    }

    async fn delete_scope_chunks(&self, scope: &str) -> Result<(u64, u64)> {
        validate_identifier("scope_id", scope)?;
        let db = self.client().await?;
        let rows = db
            .query(
                "DELETE FROM textcas_chunks WHERE scope_id = $1 RETURNING size",
                &[&scope],
            )
            .await?;
        let mut deleted_chunks = 0u64;
        let mut deleted_bytes = 0u64;
        for row in rows {
            let size: i64 = row.try_get(0)?;
            deleted_chunks += 1;
            deleted_bytes += size.max(0) as u64;
        }
        Ok((deleted_chunks, deleted_bytes))
    }
}
