//! PostgreSQL reference store. Install spec/postgres.sql before connecting.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::SystemTime;

use async_trait::async_trait;
use deadpool_postgres::{Manager, Pool};
use textcas_core::{
    tree::children as tree_children, validate_identifier, verify_chunk, ChunkHash, ChunkPayload,
    CoreError, HashAlg, Manifest, ManifestEntry, VersionSummary, SCHEMA_VERSION,
};
use tokio_postgres::{Config, GenericClient, IsolationLevel, NoTls, Row, Statement, Transaction};

use crate::time::{
    sub_duration, system_time_to_unix_nanos, unix_nanos_to_system_time, utc_now_rfc3339,
};
use crate::traits::{
    check_combined_version_continuity, AtomicGc, AtomicWriter, ChunkMaintenance, GcOptions,
    GcReport, ImportManifestOutcome, ManifestMaintenance, StoredChunkMeta,
};
use crate::{
    ChunkStore, ChunkStoreStats, DocumentSummary, ManifestDraft, ManifestStore, SaveOptions,
    SaveResult, StoreError,
};

/// Dedicated PostgreSQL advisory-lock namespace ("TCGC") for scope-level writer/GC coordination.
/// Writers take a shared lock on `(SCOPE_GC_LOCK_NS, hashtext(scope_id))` before any per-document
/// lock; GC takes an exclusive lock on the same key across mark, strict tree validation, and sweep.
const SCOPE_GC_LOCK_NS: i32 = 0x5443_4743;

const SQL_LOCK_SCOPE_SHARED: &str = "SELECT pg_advisory_xact_lock_shared($1, hashtext($2))";
const SQL_LOCK_SCOPE_EXCLUSIVE: &str = "SELECT pg_advisory_xact_lock($1, hashtext($2))";
const SQL_LOCK_DOCUMENT: &str = "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))";
const SQL_MAX_VERSION: &str =
    "SELECT COALESCE(MAX(version), 0) FROM textcas_manifests WHERE scope_id = $1 AND doc_id = $2";
const SQL_FETCH_MANIFEST: &str =
    "SELECT version, manifest::text FROM textcas_manifests
     WHERE scope_id = $1 AND doc_id = $2 AND ($3::bigint IS NULL OR version = $3)
     ORDER BY version DESC LIMIT 1";
const SQL_FETCH_LATEST_MANIFEST: &str =
    "SELECT version, manifest::text FROM textcas_manifests
     WHERE scope_id = $1 AND doc_id = $2
     ORDER BY version DESC LIMIT 1";
const SQL_READ_CHUNKS: &str =
    "SELECT hash, size, body FROM textcas_chunks
     WHERE scope_id = $1 AND hash = ANY($2)";
const SQL_INSERT_CHUNKS: &str =
    "INSERT INTO textcas_chunks (scope_id, hash, size, body)
     SELECT $1, h, octet_length(b), b FROM unnest($2::text[], $3::bytea[]) AS t(h,b)
     ORDER BY h COLLATE \"C\" ON CONFLICT (scope_id, hash) DO NOTHING";
const SQL_INSERT_MANIFEST: &str =
    "INSERT INTO textcas_manifests
     (scope_id, doc_id, version, parent_version, restored_from, manifest)
     VALUES ($1, $2, $3, $4, $5, $6::text::jsonb)";
const SQL_HAS_CHUNK: &str = "SELECT 1 FROM textcas_chunks WHERE scope_id = $1 AND hash = $2";
const SQL_CHUNK_STATS: &str =
    "SELECT COUNT(*)::bigint, COALESCE(SUM(size), 0)::bigint
     FROM textcas_chunks WHERE scope_id = $1";
const SQL_LIST_MANIFESTS: &str =
    "SELECT version, manifest::text FROM textcas_manifests
     WHERE scope_id = $1 AND doc_id = $2 ORDER BY version";

/// Polls two futures in strict lexical order (`f1` before `f2`) so `tokio-postgres`
/// enqueues their extended-query wire messages in deterministic FIFO order on the connection.
/// Waits for all started futures to complete before returning the first error so the
/// connection never has unconsumed pipeline responses.
struct OrderedPipeline2<F1, F2, T1, T2, E> {
    f1: Option<F1>,
    f2: Option<F2>,
    r1: Option<T1>,
    r2: Option<T2>,
    err: Option<E>,
    _marker: PhantomData<E>,
}

impl<F1, F2, T1, T2, E> OrderedPipeline2<F1, F2, T1, T2, E> {
    fn new(f1: F1, f2: F2) -> Self {
        Self {
            f1: Some(f1),
            f2: Some(f2),
            r1: None,
            r2: None,
            err: None,
            _marker: PhantomData,
        }
    }
}

impl<F1, F2, T1, T2, E> Future for OrderedPipeline2<F1, F2, T1, T2, E>
where
    F1: Future<Output = std::result::Result<T1, E>> + Unpin,
    F2: Future<Output = std::result::Result<T2, E>> + Unpin,
    T1: Unpin,
    T2: Unpin,
    E: Unpin,
{
    type Output = std::result::Result<(T1, T2), E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(f) = this.f1.as_mut() {
            if let Poll::Ready(res) = Pin::new(f).poll(cx) {
                this.f1 = None;
                match res {
                    Ok(v) => this.r1 = Some(v),
                    Err(e) => {
                        if this.err.is_none() {
                            this.err = Some(e);
                        }
                    }
                }
            }
        }
        if let Some(f) = this.f2.as_mut() {
            if let Poll::Ready(res) = Pin::new(f).poll(cx) {
                this.f2 = None;
                match res {
                    Ok(v) => this.r2 = Some(v),
                    Err(e) => {
                        if this.err.is_none() {
                            this.err = Some(e);
                        }
                    }
                }
            }
        }
        if this.f1.is_none() && this.f2.is_none() {
            if let Some(e) = this.err.take() {
                Poll::Ready(Err(e))
            } else {
                Poll::Ready(Ok((this.r1.take().unwrap(), this.r2.take().unwrap())))
            }
        } else {
            Poll::Pending
        }
    }
}

/// Polls three futures in strict lexical order (`f1` -> `f2` -> `f3`) so `tokio-postgres`
/// enqueues their extended-query wire messages in deterministic FIFO order on the connection.
/// PostgreSQL executes each statement strictly sequentially, giving every statement its own
/// fresh `READ COMMITTED` snapshot after preceding statements (and advisory locks) finish.
struct OrderedPipeline3<F1, F2, F3, T1, T2, T3, E> {
    f1: Option<F1>,
    f2: Option<F2>,
    f3: Option<F3>,
    r1: Option<T1>,
    r2: Option<T2>,
    r3: Option<T3>,
    err: Option<E>,
    _marker: PhantomData<E>,
}

impl<F1, F2, F3, T1, T2, T3, E> OrderedPipeline3<F1, F2, F3, T1, T2, T3, E> {
    fn new(f1: F1, f2: F2, f3: F3) -> Self {
        Self {
            f1: Some(f1),
            f2: Some(f2),
            f3: Some(f3),
            r1: None,
            r2: None,
            r3: None,
            err: None,
            _marker: PhantomData,
        }
    }
}

impl<F1, F2, F3, T1, T2, T3, E> Future for OrderedPipeline3<F1, F2, F3, T1, T2, T3, E>
where
    F1: Future<Output = std::result::Result<T1, E>> + Unpin,
    F2: Future<Output = std::result::Result<T2, E>> + Unpin,
    F3: Future<Output = std::result::Result<T3, E>> + Unpin,
    T1: Unpin,
    T2: Unpin,
    T3: Unpin,
    E: Unpin,
{
    type Output = std::result::Result<(T1, T2, T3), E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(f) = this.f1.as_mut() {
            if let Poll::Ready(res) = Pin::new(f).poll(cx) {
                this.f1 = None;
                match res {
                    Ok(v) => this.r1 = Some(v),
                    Err(e) => {
                        if this.err.is_none() {
                            this.err = Some(e);
                        }
                    }
                }
            }
        }
        if let Some(f) = this.f2.as_mut() {
            if let Poll::Ready(res) = Pin::new(f).poll(cx) {
                this.f2 = None;
                match res {
                    Ok(v) => this.r2 = Some(v),
                    Err(e) => {
                        if this.err.is_none() {
                            this.err = Some(e);
                        }
                    }
                }
            }
        }
        if let Some(f) = this.f3.as_mut() {
            if let Poll::Ready(res) = Pin::new(f).poll(cx) {
                this.f3 = None;
                match res {
                    Ok(v) => this.r3 = Some(v),
                    Err(e) => {
                        if this.err.is_none() {
                            this.err = Some(e);
                        }
                    }
                }
            }
        }
        if this.f1.is_none() && this.f2.is_none() && this.f3.is_none() {
            if let Some(e) = this.err.take() {
                Poll::Ready(Err(e))
            } else {
                Poll::Ready(Ok((
                    this.r1.take().unwrap(),
                    this.r2.take().unwrap(),
                    this.r3.take().unwrap(),
                )))
            }
        } else {
            Poll::Pending
        }
    }
}

#[derive(Clone)]
pub struct PostgresStore {
    pool: Pool,
    id: Arc<()>,
}

type Result<T> = std::result::Result<T, StoreError>;

impl PostgresStore {
    /// Plain transport for a local database or trusted tunnel. For TLS use from_pool.
    pub async fn connect(url: &str) -> Result<Self> {
        let config = url.parse::<Config>()?;
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(32)
            .build()
            .map_err(|e| StoreError::Internal(e.to_string()))?;
        Self::from_pool(pool).await
    }

    pub async fn from_pool(pool: Pool) -> Result<Self> {
        let store = Self {
            pool,
            id: Arc::new(()),
        };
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

    fn identity_string(&self) -> String {
        format!("postgres:{:p}", Arc::as_ptr(&self.id))
    }

    async fn client(&self) -> Result<deadpool_postgres::Client> {
        self.pool
            .get()
            .await
            .map_err(|e| StoreError::Internal(e.to_string()))
    }
}

async fn lock_scope_shared(tx: &Transaction<'_>, scope: &str) -> Result<()> {
    validate_identifier("scope_id", scope)?;
    tx.query_one(SQL_LOCK_SCOPE_SHARED, &[&SCOPE_GC_LOCK_NS, &scope])
        .await?;
    Ok(())
}

async fn lock_scope_exclusive(tx: &Transaction<'_>, scope: &str) -> Result<()> {
    validate_identifier("scope_id", scope)?;
    tx.query_one(SQL_LOCK_SCOPE_EXCLUSIVE, &[&SCOPE_GC_LOCK_NS, &scope])
        .await?;
    Ok(())
}

fn identity(scope: &str, doc: &str) -> Result<()> {
    validate_identifier("scope_id", scope)?;
    validate_identifier("doc_id", doc)?;
    Ok(())
}

fn bigint(n: u64) -> Result<i64> {
    i64::try_from(n).map_err(|_| CoreError::InvalidVersion(n).into())
}

fn decode_chunk_rows(rows: Vec<Row>) -> Result<HashMap<ChunkHash, Vec<u8>>> {
    let mut result = HashMap::with_capacity(rows.len());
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

async fn read_chunks_with_stmt(
    db: &(impl GenericClient + Sync),
    stmt: &Statement,
    scope: &str,
    hashes: &[ChunkHash],
) -> Result<HashMap<ChunkHash, Vec<u8>>> {
    validate_identifier("scope_id", scope)?;
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }
    let keys: Vec<_> = hashes.iter().map(ChunkHash::as_str).collect();
    let rows = db.query(stmt, &[&scope, &keys]).await?;
    decode_chunk_rows(rows)
}

async fn read_chunks(
    db: &(impl GenericClient + Sync),
    scope: &str,
    hashes: &[ChunkHash],
) -> Result<HashMap<ChunkHash, Vec<u8>>> {
    validate_identifier("scope_id", scope)?;
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }
    let keys: Vec<_> = hashes.iter().map(ChunkHash::as_str).collect();
    let rows = db.query(SQL_READ_CHUNKS, &[&scope, &keys]).await?;
    decode_chunk_rows(rows)
}

async fn verify_stored_with_bodies(
    db: &(impl GenericClient + Sync),
    stmt_read_chunks: Option<&Statement>,
    m: &Manifest,
    mut bodies: HashMap<ChunkHash, Vec<u8>>,
    candidate: Option<crate::reuse::Candidate<'_>>,
) -> Result<()> {
    loop {
        let keys = crate::reuse::missing(m, &mut bodies, candidate)?;
        if keys.is_empty() {
            break;
        }
        let fetched = match stmt_read_chunks {
            Some(stmt) => read_chunks_with_stmt(db, stmt, &m.scope_id, &keys).await?,
            None => read_chunks(db, &m.scope_id, &keys).await?,
        };
        bodies.extend(fetched);
        if let Some(hash) = keys.into_iter().find(|h| !bodies.contains_key(h)) {
            return Err(CoreError::MissingChunk { hash }.into());
        }
    }
    crate::reuse::verify_stored(m, bodies, candidate)
}

fn compare_readback(chunks: &[ChunkPayload], stored: &HashMap<ChunkHash, Vec<u8>>) -> Result<()> {
    for chunk in chunks {
        let bytes = stored
            .get(&chunk.hash)
            .ok_or_else(|| CoreError::MissingChunk {
                hash: chunk.hash.clone(),
            })?;
        crate::reuse::same_bytes(bytes, &chunk.bytes)?;
    }
    Ok(())
}

async fn verify_stored(db: &(impl GenericClient + Sync), m: &Manifest) -> Result<()> {
    verify_stored_with_bodies(db, None, m, HashMap::new(), None).await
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
        .execute(SQL_INSERT_CHUNKS, &[&scope, &keys, &bodies])
        .await?;
    Ok(inserted as usize)
}

#[async_trait]
impl ChunkStore for PostgresStore {
    fn storage_identity(&self) -> Option<String> {
        Some(self.identity_string())
    }

    async fn put_chunks(&self, scope: &str, chunks: &[ChunkPayload]) -> Result<usize> {
        self.put_with_encoding(scope, chunks, false).await
    }
    async fn put_with_encoding(
        &self,
        scope: &str,
        chunks: &[ChunkPayload],
        compress: bool,
    ) -> Result<usize> {
        validate_identifier("scope_id", scope)?;
        let normalized = crate::normalize_chunks_for_write(chunks)?;
        let mut encoded_bodies = Vec::with_capacity(normalized.len());
        for c in &normalized {
            encoded_bodies.push(crate::codec::encode(&c.bytes, compress)?);
        }

        let mut db = self.client().await?;
        let st_scope = db.prepare_cached(SQL_LOCK_SCOPE_SHARED).await?;
        let st_ins = db.prepare_cached(SQL_INSERT_CHUNKS).await?;
        let st_read = db.prepare_cached(SQL_READ_CHUNKS).await?;

        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;

        let count = if normalized.is_empty() {
            tx.query_one(&st_scope, &[&SCOPE_GC_LOCK_NS, &scope]).await?;
            0
        } else {
            let keys: Vec<&str> = normalized.iter().map(|c| c.hash.as_str()).collect();
            let (_, inserted) = OrderedPipeline2::new(
                Box::pin(tx.query_one(&st_scope, &[&SCOPE_GC_LOCK_NS, &scope])),
                Box::pin(tx.execute(&st_ins, &[&scope, &keys, &encoded_bodies])),
            )
            .await?;
            let count = inserted as usize;
            // A conflicting insert may have committed after the INSERT snapshot. Read in
            // a new statement and verify every reused body before publishing a version.
            if count < normalized.len() {
                let hashes: Vec<_> = normalized.iter().map(|c| c.hash.clone()).collect();
                let stored = read_chunks_with_stmt(&*tx, &st_read, scope, &hashes).await?;
                compare_readback(&normalized, &stored)?;
            }
            count
        };
        tx.commit().await?;
        Ok(count)
    }

    async fn get_chunks(
        &self,
        scope: &str,
        hashes: &[ChunkHash],
    ) -> Result<HashMap<ChunkHash, Vec<u8>>> {
        validate_identifier("scope_id", scope)?;
        if hashes.is_empty() {
            return Ok(HashMap::new());
        }
        let db = self.client().await?;
        let stmt = db.prepare_cached(SQL_READ_CHUNKS).await?;
        read_chunks_with_stmt(&**db, &stmt, scope, hashes).await
    }

    async fn has_chunk(&self, scope: &str, hash: &ChunkHash) -> Result<bool> {
        validate_identifier("scope_id", scope)?;
        let db = self.client().await?;
        let stmt = db.prepare_cached(SQL_HAS_CHUNK).await?;
        Ok(db
            .query_opt(&stmt, &[&scope, &hash.as_str()])
            .await?
            .is_some())
    }

    async fn chunk_stats(&self, scope: &str) -> Result<ChunkStoreStats> {
        validate_identifier("scope_id", scope)?;
        let db = self.client().await?;
        let stmt = db.prepare_cached(SQL_CHUNK_STATS).await?;
        let row = db.query_one(&stmt, &[&scope]).await?;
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
    db.query_opt(SQL_FETCH_MANIFEST, &[&scope, &doc, &version])
        .await?
        .map(|r| decode(r, scope, doc))
        .transpose()
}

fn check_expected_version(
    scope: &str,
    doc: &str,
    latest: i64,
    expected: Option<u64>,
) -> Result<i64> {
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

async fn insert_with_stmts(
    tx: &Transaction<'_>,
    st_read_chunks: &Statement,
    st_ins_manifest: &Statement,
    draft: ManifestDraft,
    next: i64,
) -> Result<Manifest> {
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
    verify_stored_with_bodies(tx, Some(st_read_chunks), &m, HashMap::new(), None).await?;
    let restored = m.restored_from.map(bigint).transpose()?;
    let manifest_json = serde_json::to_string(&m)?;
    tx.execute(
        st_ins_manifest,
        &[
            &m.scope_id,
            &m.doc_id,
            &next,
            &parent,
            &restored,
            &manifest_json,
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
        identity(&draft.scope_id, &draft.doc_id)?;
        // Validate, deduplicate, and sort chunks in ascending hash order BEFORE acquiring DB locks.
        let normalized = crate::normalize_chunks_for_write(chunks)?;

        let mut db = self.client().await?;
        let st_scope = db.prepare_cached(SQL_LOCK_SCOPE_SHARED).await?;
        let st_doc = db.prepare_cached(SQL_LOCK_DOCUMENT).await?;
        let st_max_or_latest = if draft.skip_if_unchanged {
            db.prepare_cached(SQL_FETCH_LATEST_MANIFEST).await?
        } else {
            db.prepare_cached(SQL_MAX_VERSION).await?
        };
        let st_ins_chunks = db.prepare_cached(SQL_INSERT_CHUNKS).await?;
        let st_read_chunks = db.prepare_cached(SQL_READ_CHUNKS).await?;
        let st_ins_manifest = db.prepare_cached(SQL_INSERT_MANIFEST).await?;

        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;

        // Wave 1 (1 RTT): strict FIFO order:
        //   1) shared scope lock (serializes with GC on `scope_id`)
        //   2) exclusive per-document lock
        //   3) fresh READ COMMITTED snapshot version read AFTER acquiring both locks.
        let (next, latest_manifest) = if draft.skip_if_unchanged {
            let (_, _, maybe_row) = OrderedPipeline3::new(
                Box::pin(tx.query_one(&st_scope, &[&SCOPE_GC_LOCK_NS, &draft.scope_id])),
                Box::pin(tx.query_one(&st_doc, &[&draft.scope_id, &draft.doc_id])),
                Box::pin(tx.query_opt(&st_max_or_latest, &[&draft.scope_id, &draft.doc_id])),
            )
            .await?;
            let existing = maybe_row
                .map(|r| decode(r, &draft.scope_id, &draft.doc_id))
                .transpose()?;
            let latest = existing.as_ref().map(|m| m.version as i64).unwrap_or(0);
            let next = check_expected_version(
                &draft.scope_id,
                &draft.doc_id,
                latest,
                draft.expected_version,
            )?;
            (next, existing)
        } else {
            let (_, _, max_row) = OrderedPipeline3::new(
                Box::pin(tx.query_one(&st_scope, &[&SCOPE_GC_LOCK_NS, &draft.scope_id])),
                Box::pin(tx.query_one(&st_doc, &[&draft.scope_id, &draft.doc_id])),
                Box::pin(tx.query_one(&st_max_or_latest, &[&draft.scope_id, &draft.doc_id])),
            )
            .await?;
            let latest: i64 = max_row.try_get(0)?;
            let next = check_expected_version(
                &draft.scope_id,
                &draft.doc_id,
                latest,
                draft.expected_version,
            )?;
            (next, None)
        };

        if draft.skip_if_unchanged && next > 1 {
            if let Some(m) = latest_manifest {
                if m.hash_alg == draft.hash_alg
                    && m.total_bytes == draft.total_bytes
                    && m.content_hash == draft.content_hash
                {
                    verify_stored_with_bodies(
                        &*tx,
                        Some(&st_read_chunks),
                        &m,
                        HashMap::new(),
                        Some((&draft.entries, &normalized)),
                    )
                    .await?;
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
        let restored = m.restored_from.map(bigint).transpose()?;
        let manifest_json = serde_json::to_string(&m)?;

        let mut verify_set: BTreeSet<&str> = BTreeSet::new();
        for c in &normalized {
            verify_set.insert(c.hash.as_str());
        }
        for e in &m.entries {
            if let ManifestEntry::Chunk { hash, .. } | ManifestEntry::Tree { hash, .. } = e {
                verify_set.insert(hash.as_str());
            }
        }
        let verify_keys: Vec<&str> = verify_set.into_iter().collect();

        // Large edits usually reuse most payloads. An extra scoped key query is
        // cheaper than encoding and sending the full batch again. Skip this RTT
        // for new documents and small saves. This is only an insertion filter:
        // still read back and verify *all* keys after ON CONFLICT below.
        let mut existing = HashSet::new();
        if next > 1
            && (!compress || cfg!(feature = "zstd"))
            && normalized.iter().map(|c| c.bytes.len()).sum::<usize>() >= 256 * 1024
        {
            let stmt = tx
                .prepare_cached("SELECT hash FROM textcas_chunks WHERE scope_id = $1 AND hash = ANY($2)")
                .await?;
            for row in tx.query(&stmt, &[&m.scope_id, &verify_keys]).await? {
                existing.insert(row.try_get::<_, String>(0)?);
            }
        }
        let mut keys = Vec::new();
        let mut encoded_bodies = Vec::new();
        for c in &normalized {
            if !existing.contains(c.hash.as_str()) {
                keys.push(c.hash.as_str());
                encoded_bodies.push(crate::codec::encode(&c.bytes, compress)?);
            }
        }

        // FIFO order: ascending inserts, fresh snapshot after any conflicting
        // writer, then uncommitted manifest (rolled back on verification error).
        let (chunks_written, fetched_rows) = if !keys.is_empty() {
            let (inserted, rows, _) = OrderedPipeline3::new(
                Box::pin(tx.execute(&st_ins_chunks, &[&m.scope_id, &keys, &encoded_bodies])),
                Box::pin(tx.query(&st_read_chunks, &[&m.scope_id, &verify_keys])),
                Box::pin(tx.execute(
                    &st_ins_manifest,
                    &[
                        &m.scope_id,
                        &m.doc_id,
                        &next,
                        &parent,
                        &restored,
                        &manifest_json,
                    ],
                )),
            )
            .await?;
            (inserted as usize, rows)
        } else if !verify_keys.is_empty() {
            let (rows, _) = OrderedPipeline2::new(
                Box::pin(tx.query(&st_read_chunks, &[&m.scope_id, &verify_keys])),
                Box::pin(tx.execute(
                    &st_ins_manifest,
                    &[
                        &m.scope_id,
                        &m.doc_id,
                        &next,
                        &parent,
                        &restored,
                        &manifest_json,
                    ],
                )),
            )
            .await?;
            (0, rows)
        } else {
            tx.execute(
                &st_ins_manifest,
                &[
                    &m.scope_id,
                    &m.doc_id,
                    &next,
                    &parent,
                    &restored,
                    &manifest_json,
                ],
            )
            .await?;
            (0, Vec::new())
        };

        // Verify every fetched chunk body and full manifest/tree integrity BEFORE committing.
        // Any missing or tampered chunk rolls back the entire transaction atomically.
        let bodies = decode_chunk_rows(fetched_rows)?;
        compare_readback(&normalized, &bodies)?;
        verify_stored_with_bodies(&*tx, Some(&st_read_chunks), &m, bodies, None).await?;

        tx.commit().await?;
        Ok(SaveResult {
            manifest: m,
            chunks_written,
            chunks_reused: normalized.len().saturating_sub(chunks_written),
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
        identity(scope, doc)?;
        let target_i64 = Some(bigint(target)?);

        let mut db = self.client().await?;
        let st_scope = db.prepare_cached(SQL_LOCK_SCOPE_SHARED).await?;
        let st_doc = db.prepare_cached(SQL_LOCK_DOCUMENT).await?;
        let st_max = db.prepare_cached(SQL_MAX_VERSION).await?;
        let st_fetch = db.prepare_cached(SQL_FETCH_MANIFEST).await?;
        let st_read_chunks = db.prepare_cached(SQL_READ_CHUNKS).await?;
        let st_ins_manifest = db.prepare_cached(SQL_INSERT_MANIFEST).await?;

        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        let (_, _, max_row) = OrderedPipeline3::new(
            Box::pin(tx.query_one(&st_scope, &[&SCOPE_GC_LOCK_NS, &scope])),
            Box::pin(tx.query_one(&st_doc, &[&scope, &doc])),
            Box::pin(tx.query_one(&st_max, &[&scope, &doc])),
        )
        .await?;
        let latest: i64 = max_row.try_get(0)?;
        let next = check_expected_version(scope, doc, latest, opts.expected_version)?;

        let m = tx
            .query_opt(&st_fetch, &[&scope, &doc, &target_i64])
            .await?
            .map(|r| decode(r, scope, doc))
            .transpose()?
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
        let result =
            insert_with_stmts(&tx, &st_read_chunks, &st_ins_manifest, draft, next).await?;
        tx.commit().await?;
        Ok(result)
    }
}

#[async_trait]
impl ManifestStore for PostgresStore {
    fn storage_identity(&self) -> Option<String> {
        Some(self.identity_string())
    }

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
        identity(scope, doc)?;
        let version = Some(bigint(version)?);
        let db = self.client().await?;
        let stmt = db.prepare_cached(SQL_FETCH_MANIFEST).await?;
        db.query_opt(&stmt, &[&scope, &doc, &version])
            .await?
            .map(|r| decode(r, scope, doc))
            .transpose()
    }

    async fn get_latest_manifest(&self, scope: &str, doc: &str) -> Result<Option<Manifest>> {
        identity(scope, doc)?;
        let db = self.client().await?;
        let stmt = db.prepare_cached(SQL_FETCH_LATEST_MANIFEST).await?;
        db.query_opt(&stmt, &[&scope, &doc])
            .await?
            .map(|r| decode(r, scope, doc))
            .transpose()
    }

    async fn list_manifests(&self, scope: &str, doc: &str) -> Result<Vec<VersionSummary>> {
        identity(scope, doc)?;
        let db = self.client().await?;
        let stmt = db.prepare_cached(SQL_LIST_MANIFESTS).await?;
        db.query(&stmt, &[&scope, &doc])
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
impl AtomicGc for PostgresStore {
    async fn atomic_gc(&self, scope: &str, opts: GcOptions) -> Result<GcReport> {
        validate_identifier("scope_id", scope)?;
        let mut db = self.client().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        // Exclusive scope lock serializes GC with all writers in `scope` across connections/processes
        // without blocking writers in other scopes.
        lock_scope_exclusive(&tx, scope).await?;

        // Use PostgreSQL server clock so cutoff comparison against `textcas_chunks.created_at`
        // has zero client-vs-database clock skew.
        let db_now: SystemTime = tx
            .query_one("SELECT clock_timestamp()", &[])
            .await?
            .try_get(0)?;
        let db_now_unix = system_time_to_unix_nanos(db_now);
        let cutoff = if opts.min_age.is_zero() {
            None
        } else {
            Some(sub_duration(db_now_unix, opts.min_age))
        };

        // Mark: read every live manifest in `scope` under the exclusive scope lock.
        let manifest_rows = tx
            .query(
                "SELECT doc_id, version, manifest::text
                 FROM textcas_manifests
                 WHERE scope_id = $1
                 ORDER BY doc_id ASC, version ASC",
                &[&scope],
            )
            .await?;
        let scanned_manifests = manifest_rows.len() as u64;

        let mut reachable: HashSet<ChunkHash> = HashSet::new();
        let mut visited_trees: HashSet<ChunkHash> = HashSet::new();
        let mut tree_queue: VecDeque<(HashAlg, ManifestEntry)> = VecDeque::new();

        for row in manifest_rows {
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
            for entry in &m.entries {
                match entry {
                    ManifestEntry::Inline { .. } => {}
                    ManifestEntry::Chunk { hash, .. } => {
                        reachable.insert(hash.clone());
                    }
                    ManifestEntry::Tree { hash, .. } => {
                        reachable.insert(hash.clone());
                        if visited_trees.insert(hash.clone()) {
                            tree_queue.push_back((m.hash_alg, entry.clone()));
                        }
                    }
                }
            }
        }

        // Strict tree traversal: abort with zero deletions if any tree node is missing or invalid.
        while let Some((alg, tree_entry)) = tree_queue.pop_front() {
            let ManifestEntry::Tree { ref hash, .. } = tree_entry else {
                continue;
            };
            let fetched = read_chunks(&*tx, scope, std::slice::from_ref(hash)).await?;
            let bytes = fetched
                .get(hash)
                .ok_or_else(|| StoreError::from(CoreError::MissingChunk { hash: hash.clone() }))?;
            let children = tree_children(alg, &tree_entry, bytes)?;
            for child in children {
                match child {
                    ManifestEntry::Inline { .. } => {}
                    ManifestEntry::Chunk { hash, .. } => {
                        reachable.insert(hash);
                    }
                    ManifestEntry::Tree { ref hash, .. } => {
                        reachable.insert(hash.clone());
                        if visited_trees.insert(hash.clone()) {
                            tree_queue.push_back((alg, child));
                        }
                    }
                }
            }
        }

        // Inspect chunks in `scope` under the same transaction & lock.
        let chunk_rows = tx
            .query(
                "SELECT hash, size, created_at FROM textcas_chunks
                 WHERE scope_id = $1 ORDER BY hash COLLATE \"C\" ASC",
                &[&scope],
            )
            .await?;

        let active_pins = crate::pins::active_pinned_hashes(scope);
        let mut candidate_hashes: Vec<String> = Vec::new();
        let mut candidate_bytes = 0u64;
        for row in chunk_rows {
            let hash_str: String = row.try_get(0)?;
            let hash = ChunkHash::parse(hash_str.clone())?;
            let size: i64 = row.try_get(1)?;
            let created_at: SystemTime = row.try_get(2)?;
            if reachable.contains(&hash) || active_pins.contains(&hash) {
                continue;
            }
            if let Some(cut) = cutoff {
                if system_time_to_unix_nanos(created_at) > cut {
                    continue;
                }
            }
            candidate_hashes.push(hash_str);
            candidate_bytes += size.max(0) as u64;
        }

        let reachable_chunks = reachable.len() as u64;
        if opts.dry_run || candidate_hashes.is_empty() {
            tx.commit().await?;
            return Ok(GcReport {
                scanned_manifests,
                reachable_chunks,
                reclaimed_chunks: candidate_hashes.len() as u64,
                reclaimed_bytes: candidate_bytes,
                dry_run: opts.dry_run,
            });
        }

        let deleted_rows = match cutoff {
            Some(cut) => {
                let cutoff_time = unix_nanos_to_system_time(cut);
                tx.query(
                    "DELETE FROM textcas_chunks
                     WHERE scope_id = $1 AND hash = ANY($2) AND created_at <= $3
                     RETURNING size",
                    &[&scope, &candidate_hashes, &cutoff_time],
                )
                .await?
            }
            None => {
                tx.query(
                    "DELETE FROM textcas_chunks
                     WHERE scope_id = $1 AND hash = ANY($2)
                     RETURNING size",
                    &[&scope, &candidate_hashes],
                )
                .await?
            }
        };
        let mut reclaimed_chunks = 0u64;
        let mut reclaimed_bytes = 0u64;
        for row in deleted_rows {
            let size: i64 = row.try_get(0)?;
            reclaimed_chunks += 1;
            reclaimed_bytes += size.max(0) as u64;
        }
        tx.commit().await?;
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
    ) -> Result<(u64, u64, u64)> {
        validate_identifier("scope_id", target_scope)?;
        let normalized = crate::normalize_chunks_for_write(chunks)?;
        for m in manifests {
            m.validate_structure()?;
            m.validate_identity(target_scope, &m.doc_id, Some(m.version))?;
        }

        let mut db = self.client().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        // Shared scope lock blocks concurrent GC on `target_scope` until ALL chunks and ALL
        // manifests commit atomically, while allowing concurrent non-GC writers on other docs.
        lock_scope_shared(&tx, target_scope).await?;

        // Lock every target document in ascending `doc_id` order to avoid AB-BA deadlocks.
        let mut incoming_by_doc: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
        for m in manifests {
            incoming_by_doc
                .entry(m.doc_id.as_str())
                .or_default()
                .push(m.version);
        }
        for (doc_id, inc) in &incoming_by_doc {
            tx.query_one(
                "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))",
                &[&target_scope, doc_id],
            )
            .await?;
            let rows = tx
                .query(
                    "SELECT version FROM textcas_manifests
                     WHERE scope_id = $1 AND doc_id = $2 ORDER BY version ASC",
                    &[&target_scope, doc_id],
                )
                .await?;
            let mut existing_vers = Vec::with_capacity(rows.len());
            for row in rows {
                let v: i64 = row.try_get(0)?;
                if v >= 1 {
                    existing_vers.push(v as u64);
                }
            }
            check_combined_version_continuity(target_scope, doc_id, &existing_vers, inc)?;
        }

        // Pre-flight conflict check before writing any chunks or manifests.
        let mut existing_flags = Vec::with_capacity(manifests.len());
        for m in manifests {
            if let Some(existing) =
                fetch(&*tx, &m.scope_id, &m.doc_id, Some(m.version)).await?
            {
                if existing != *m {
                    return Err(StoreError::Integrity(format!(
                        "import conflict: {}/{} v{} already exists with different content or metadata",
                        m.scope_id, m.doc_id, m.version
                    )));
                }
                existing_flags.push(true);
            } else {
                existing_flags.push(false);
            }
        }

        // Write chunks in ascending hash order in bounded batches and verify any reused bodies.
        let mut chunks_written = 0u64;
        for batch in normalized.chunks(500) {
            let inserted = write_chunks(&tx, target_scope, batch, compress).await?;
            if inserted < batch.len() {
                let hashes: Vec<_> = batch.iter().map(|c| c.hash.clone()).collect();
                let stored = read_chunks(&*tx, target_scope, &hashes).await?;
                compare_readback(batch, &stored)?;
            }
            chunks_written += inserted as u64;
        }

        let mut inserted = 0u64;
        let mut skipped = 0u64;
        for (m, already_exists) in manifests.iter().zip(existing_flags) {
            if already_exists {
                skipped += 1;
                continue;
            }
            let ver_i64 = bigint(m.version)?;
            let parent_i64 = m.parent_version.map(bigint).transpose()?;
            let restored_i64 = m.restored_from.map(bigint).transpose()?;
            tx.execute(
                "INSERT INTO textcas_manifests
                 (scope_id, doc_id, version, parent_version, restored_from, manifest)
                 VALUES ($1, $2, $3, $4, $5, $6::text::jsonb)",
                &[
                    &m.scope_id,
                    &m.doc_id,
                    &ver_i64,
                    &parent_i64,
                    &restored_i64,
                    &serde_json::to_string(m)?,
                ],
            )
            .await?;
            inserted += 1;
        }

        tx.commit().await?;
        Ok((chunks_written, inserted, skipped))
    }
}

#[async_trait]
impl ManifestMaintenance for PostgresStore {
    fn atomic_gc(&self) -> Option<&dyn AtomicGc> {
        Some(self)
    }

    async fn delete_document_manifests(&self, scope: &str, doc: &str) -> Result<u64> {
        identity(scope, doc)?;
        let mut db = self.client().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;
        lock_scope_shared(&tx, scope).await?;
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
        lock_scope_exclusive(&tx, scope).await?;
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
        lock_scope_shared(&tx, scope).await?;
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
        lock_scope_shared(&tx, &manifest.scope_id).await?;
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
        let keys: Vec<&str> = hashes
            .iter()
            .filter(|h| !crate::pins::is_protected(scope, h, created_before_unix))
            .map(ChunkHash::as_str)
            .collect();
        if keys.is_empty() {
            return Ok((0, 0));
        }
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
