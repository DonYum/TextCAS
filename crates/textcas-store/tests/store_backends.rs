use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tempfile::TempDir;
use textcas_core::{ChunkHash, ChunkPayload, ManifestEntry};
use textcas_store::{
    ChunkStore, FsStore, InMemoryStore, ManifestStore, SaveOptions, SqliteStore, StoreError,
    TextCas,
};

fn sample_v1() -> String {
    let p1 = "第一段长文本用于验证内容寻址分块、跨版本块复用与两阶段跳过机制。".repeat(12);
    let p2 = "第二段长文本将在第二个版本中被局部修改，从而验证只加载变动块。".repeat(12);
    let p3 = "第三段长文本在两个版本之间保持完全不变，阶段一应直接跳过不加载。".repeat(12);
    format!("# 标题一\n\n{}\n\n## 标题二\n\n{}\n\n## 标题三\n\n{}\n", p1, p2, p3)
}

fn sample_v2() -> String {
    let p1 = "第一段长文本用于验证内容寻址分块、跨版本块复用与两阶段跳过机制。".repeat(12);
    let p2 = "第二段长文本已在 v2 中更新：补充了多租户 scope_id 隔离与审计说明。".repeat(12);
    let p3 = "第三段长文本在两个版本之间保持完全不变，阶段一应直接跳过不加载。".repeat(12);
    format!("# 标题一\n\n{}\n\n## 标题二\n\n{}\n\n## 标题三\n\n{}\n", p1, p2, p3)
}

#[derive(Clone)]
struct CountingChunkStore<C> {
    inner: C,
    get_calls: Arc<AtomicUsize>,
    requested_hashes: Arc<Mutex<Vec<ChunkHash>>>,
}

impl<C> CountingChunkStore<C> {
    fn new(inner: C) -> Self {
        Self {
            inner,
            get_calls: Arc::new(AtomicUsize::new(0)),
            requested_hashes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn reset(&self) {
        self.get_calls.store(0, Ordering::SeqCst);
        self.requested_hashes.lock().unwrap().clear();
    }

    fn calls(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
    }

    fn fetched_hashes(&self) -> Vec<ChunkHash> {
        self.requested_hashes.lock().unwrap().clone()
    }
}

#[async_trait]
impl<C: ChunkStore> ChunkStore for CountingChunkStore<C> {
    async fn put_chunks(
        &self,
        scope_id: &str,
        chunks: &[ChunkPayload],
    ) -> Result<usize, StoreError> {
        self.inner.put_chunks(scope_id, chunks).await
    }

    async fn get_chunks(
        &self,
        scope_id: &str,
        hashes: &[ChunkHash],
    ) -> Result<HashMap<ChunkHash, Vec<u8>>, StoreError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.requested_hashes
            .lock()
            .unwrap()
            .extend(hashes.iter().cloned());
        self.inner.get_chunks(scope_id, hashes).await
    }

    async fn has_chunk(&self, scope_id: &str, hash: &ChunkHash) -> Result<bool, StoreError> {
        self.inner.has_chunk(scope_id, hash).await
    }
}

async fn run_backend_contract<S>(store: S)
where
    S: ManifestStore + ChunkStore + Clone + 'static,
{
    let counter = CountingChunkStore::new(store.clone());
    let cas = TextCas::new(store.clone(), counter.clone());

    let scope_a = "org/acme:prod";
    let scope_b = "org/beta:prod";
    let doc_id = "docs/架构宪章.md";

    let v1_text = sample_v1();
    let v2_text = sample_v2();

    // 1. Save v1
    let r1 = cas
        .save_version(
            scope_a,
            doc_id,
            &v1_text,
            SaveOptions {
                author: Some("alice".to_string()),
                message: Some("initial".to_string()),
                created_at: None,
            },
        )
        .await
        .expect("save v1");
    assert_eq!(r1.manifest.version, 1);
    assert_eq!(r1.manifest.parent_version, None);
    assert_eq!(r1.manifest.restored_from, None);
    assert_eq!(r1.chunks_written, 3);
    assert_eq!(r1.chunks_reused, 0);

    // 2. Save v2 (2 unchanged chunks reused, 1 new chunk written)
    let r2 = cas
        .save_version(
            scope_a,
            doc_id,
            &v2_text,
            SaveOptions {
                author: Some("bob".to_string()),
                message: Some("update section 2".to_string()),
                created_at: None,
            },
        )
        .await
        .expect("save v2");
    assert_eq!(r2.manifest.version, 2);
    assert_eq!(r2.manifest.parent_version, Some(1));
    assert_eq!(r2.manifest.restored_from, None);
    assert_eq!(r2.chunks_written, 1);
    assert_eq!(r2.chunks_reused, 2);

    // 3. Reconstruct v1, v2, and latest
    assert_eq!(cas.get_version(scope_a, doc_id, 1).await.unwrap().text, v1_text);
    assert_eq!(cas.get_version(scope_a, doc_id, 2).await.unwrap().text, v2_text);
    assert_eq!(cas.get_latest(scope_a, doc_id).await.unwrap().text, v2_text);

    // 4. Two-stage diff proves unchanged chunks are NEVER fetched from ChunkStore
    counter.reset();
    let diff_1_2 = cas.diff(scope_a, doc_id, 1, 2).await.expect("diff v1..v2");
    assert!(!diff_1_2.stats.is_identical);
    assert_eq!(diff_1_2.stats.skipped_chunks, 2);
    assert_eq!(diff_1_2.stats.loaded_chunks, 2);
    assert_eq!(counter.calls(), 1);
    assert_eq!(counter.fetched_hashes().len(), 2);

    // 5. Restore v1 -> creates v3 reusing entries with parent_version=2 and restored_from=1
    let m3 = cas
        .restore(
            scope_a,
            doc_id,
            1,
            SaveOptions {
                author: Some("alice".to_string()),
                message: None,
                created_at: None,
            },
        )
        .await
        .expect("restore v1");
    assert_eq!(m3.version, 3);
    assert_eq!(m3.parent_version, Some(2));
    assert_eq!(m3.restored_from, Some(1));
    assert_eq!(cas.get_version(scope_a, doc_id, 3).await.unwrap().text, v1_text);
    // Append-only: v2 is still intact.
    assert_eq!(cas.get_version(scope_a, doc_id, 2).await.unwrap().text, v2_text);

    // 6. Diff identical versions (v1 vs restored v3) makes ZERO chunk store calls!
    counter.reset();
    let diff_1_3 = cas.diff(scope_a, doc_id, 1, 3).await.expect("diff v1..v3");
    assert!(diff_1_3.stats.is_identical);
    assert_eq!(diff_1_3.stats.skipped_chunks, 3);
    assert_eq!(diff_1_3.stats.loaded_chunks, 0);
    assert_eq!(counter.calls(), 0);

    // 7. List versions & verify
    let versions = cas.list_versions(scope_a, doc_id).await.unwrap();
    assert_eq!(versions.len(), 3);
    assert_eq!(versions[0].version, 1);
    assert_eq!(versions[1].version, 2);
    assert_eq!(versions[2].version, 3);
    assert_eq!(versions[2].restored_from, Some(1));

    let verify = cas.verify(scope_a, doc_id, 3).await.unwrap();
    assert_eq!(verify.unique_chunks_verified, 3);
    assert_eq!(verify.total_bytes, v1_text.len() as u64);

    // 8. Strict scope_id isolation: scope_b MUST NOT see scope_a's chunks or versions!
    let first_chunk_hash = r1
        .manifest
        .entries
        .iter()
        .find_map(|e| match e {
            ManifestEntry::Chunk { hash, .. } => Some(hash.clone()),
            _ => None,
        })
        .expect("at least one chunk");

    assert!(store.has_chunk(scope_a, &first_chunk_hash).await.unwrap());
    assert!(!store.has_chunk(scope_b, &first_chunk_hash).await.unwrap());
    assert!(store
        .get_chunks(scope_b, std::slice::from_ref(&first_chunk_hash))
        .await
        .unwrap()
        .is_empty());
    assert!(cas.list_versions(scope_b, doc_id).await.unwrap().is_empty());

    // Saving the exact same content into scope_b writes its own scoped chunks and starts at v1.
    let rb = cas
        .save_version(scope_b, doc_id, &v1_text, SaveOptions::default())
        .await
        .unwrap();
    assert_eq!(rb.manifest.version, 1);
    assert_eq!(rb.chunks_written, 3);
    assert_eq!(rb.chunks_reused, 0);

    // 9. Concurrent appends allocate unique monotonic versions 1..=8 with zero conflicts.
    let mut handles = Vec::new();
    for i in 0..8 {
        let c = cas.clone();
        handles.push(tokio::spawn(async move {
            c.save_version(
                scope_a,
                "concurrent-doc",
                &format!("# Concurrent {}\n\n{}\n", i, "x".repeat(300)),
                SaveOptions::default(),
            )
            .await
            .unwrap()
            .manifest
            .version
        }));
    }
    let mut assigned = Vec::new();
    for h in handles {
        assigned.push(h.await.unwrap());
    }
    assigned.sort_unstable();
    assert_eq!(assigned, vec![1, 2, 3, 4, 5, 6, 7, 8]);
}

#[tokio::test]
async fn memory_store_passes_full_contract() {
    run_backend_contract(InMemoryStore::new()).await;
}

#[tokio::test]
async fn fs_store_passes_full_contract_and_reopen() {
    let dir = TempDir::new().unwrap();
    let store = FsStore::open(dir.path()).unwrap();
    run_backend_contract(store).await;

    // Reopen from disk and verify data survived.
    let reopened = FsStore::open(dir.path()).unwrap();
    let cas = TextCas::new(reopened.clone(), reopened);
    let latest = cas
        .get_latest("org/acme:prod", "docs/架构宪章.md")
        .await
        .unwrap();
    assert_eq!(latest.manifest.version, 3);
    assert_eq!(latest.text, sample_v1());

    // Tamper with a chunk file on disk and verify get/verify/restore all detect corruption.
    let scope_hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, "org/acme:prod");
    let first_chunk = latest
        .manifest
        .entries
        .iter()
        .find_map(|e| match e {
            ManifestEntry::Chunk { hash, .. } => Some(hash.clone()),
            _ => None,
        })
        .unwrap();
    let chunk_file = dir
        .path()
        .join("scopes")
        .join(scope_hash.as_str())
        .join("chunks")
        .join(&first_chunk.as_str()[0..2])
        .join(first_chunk.as_str());
    let mut bytes = std::fs::read(&chunk_file).unwrap();
    bytes[0] ^= 0x01;
    std::fs::write(&chunk_file, &bytes).unwrap();

    assert!(cas.verify("org/acme:prod", "docs/架构宪章.md", 3).await.is_err());
    assert!(cas.get_version("org/acme:prod", "docs/架构宪章.md", 3).await.is_err());
    assert!(cas
        .restore("org/acme:prod", "docs/架构宪章.md", 3, SaveOptions::default())
        .await
        .is_err());
}

#[tokio::test]
async fn sqlite_store_passes_full_contract_and_reopen() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("textcas.db");
    let store = SqliteStore::open(&db_path).unwrap();
    run_backend_contract(store).await;

    // Reopen SQLite file and verify persistence.
    let reopened = SqliteStore::open(&db_path).unwrap();
    let cas = TextCas::new(reopened.clone(), reopened);
    let latest = cas
        .get_latest("org/acme:prod", "docs/架构宪章.md")
        .await
        .unwrap();
    assert_eq!(latest.manifest.version, 3);
    assert_eq!(latest.text, sample_v1());
}
