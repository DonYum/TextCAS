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
async fn fs_rejects_corrupted_chunk_reuse_and_manifest_tampering() {
    let scope = "tenant-sec";
    let doc = "recover";
    let original = "a".repeat(300);

    // 1. Same-length corruption & truncation prevent save_version from reusing corrupt chunk.
    for (label, replacement) in [
        ("same_len", "b".repeat(300).into_bytes()),
        ("truncated", "a".repeat(100).into_bytes()),
    ] {
        let dir = TempDir::new().unwrap();
        let store = FsStore::open(dir.path()).unwrap();
        let cas = TextCas::new(store.clone(), store);

        let r1 = cas
            .save_version(scope, doc, &original, SaveOptions::default())
            .await
            .unwrap();
        assert_eq!(r1.manifest.version, 1);

        let chunk_hash = match &r1.manifest.entries[0] {
            ManifestEntry::Chunk { hash, .. } => hash.clone(),
            _ => panic!("expected chunk"),
        };
        let scope_hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, scope);
        let chunk_file = dir
            .path()
            .join("scopes")
            .join(scope_hash.as_str())
            .join("chunks")
            .join(&chunk_hash.as_str()[0..2])
            .join(chunk_hash.as_str());
        std::fs::write(&chunk_file, &replacement).unwrap();

        let err = cas
            .save_version(scope, doc, &original, SaveOptions::default())
            .await;
        assert!(err.is_err(), "fs {}: save should reject corrupt chunk", label);
        // History must still have only 1 version; corrupted chunk record preserved.
        assert_eq!(cas.list_versions(scope, doc).await.unwrap().len(), 1);
        assert_eq!(std::fs::read(&chunk_file).unwrap(), replacement);
    }

    // 2. Normal healthy reuse still works and reads back identically.
    {
        let dir = TempDir::new().unwrap();
        let store = FsStore::open(dir.path()).unwrap();
        let cas = TextCas::new(store.clone(), store);
        cas.save_version(scope, doc, &original, SaveOptions::default())
            .await
            .unwrap();
        let r2 = cas
            .save_version(scope, doc, &original, SaveOptions::default())
            .await
            .unwrap();
        assert_eq!(r2.manifest.version, 2);
        assert_eq!(r2.chunks_written, 0);
        assert_eq!(r2.chunks_reused, 1);
        assert_eq!(cas.get_latest(scope, doc).await.unwrap().text, original);
    }

    // 3. Manifest key mismatch & invalid linear metadata rejected on verify/get/list/restore.
    let mutations: [(&str, Box<dyn Fn(&mut serde_json::Value)>); 6] = [
        ("version_mismatch", Box::new(|v| v["version"] = serde_json::json!(3))),
        ("scope_mismatch", Box::new(|v| v["scope_id"] = serde_json::json!("other-scope"))),
        ("doc_mismatch", Box::new(|v| v["doc_id"] = serde_json::json!("other-doc"))),
        ("parent_self_ref", Box::new(|v| v["parent_version"] = serde_json::json!(2))),
        ("restore_future", Box::new(|v| v["restored_from"] = serde_json::json!(3))),
        ("bad_created_at", Box::new(|v| v["created_at"] = serde_json::json!("bad-date"))),
    ];

    for (name, mutate) in mutations {
        let dir = TempDir::new().unwrap();
        let store = FsStore::open(dir.path()).unwrap();
        let cas = TextCas::new(store.clone(), store);
        cas.save_version(scope, "audit", "short v1\n", SaveOptions::default())
            .await
            .unwrap();
        cas.save_version(scope, "audit", "short v2\n", SaveOptions::default())
            .await
            .unwrap();

        let scope_hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, scope);
        let doc_hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, "audit");
        let v2_path = dir
            .path()
            .join("scopes")
            .join(scope_hash.as_str())
            .join("docs")
            .join(doc_hash.as_str())
            .join("v0000000002.json");
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&v2_path).unwrap()).unwrap();
        mutate(&mut json);
        std::fs::write(&v2_path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();

        assert!(cas.verify(scope, "audit", 2).await.is_err(), "fs verify {}", name);
        assert!(cas.get_version(scope, "audit", 2).await.is_err(), "fs get {}", name);
        assert!(cas.get_latest(scope, "audit").await.is_err(), "fs latest {}", name);
        assert!(cas.list_versions(scope, "audit").await.is_err(), "fs list {}", name);
        assert!(
            cas.restore(scope, "audit", 2, SaveOptions::default()).await.is_err(),
            "fs restore {}",
            name
        );
        // Failed restore MUST NOT append v3.
        let v3_path = v2_path.with_file_name("v0000000003.json");
        assert!(!v3_path.exists(), "fs restore {} created v3", name);
    }
}

#[tokio::test]
async fn sqlite_rejects_corrupted_chunk_reuse_and_manifest_tampering() {
    let scope = "tenant-sec";
    let doc = "recover";
    let original = "a".repeat(300);

    // 1. Same-length corruption & truncation prevent save_version from reusing corrupt chunk.
    for (label, replacement) in [
        ("same_len", "b".repeat(300).into_bytes()),
        ("truncated", "a".repeat(100).into_bytes()),
    ] {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("store.db");
        let store = SqliteStore::open(&db_path).unwrap();
        let cas = TextCas::new(store.clone(), store);

        let r1 = cas
            .save_version(scope, doc, &original, SaveOptions::default())
            .await
            .unwrap();
        let chunk_hash = match &r1.manifest.entries[0] {
            ManifestEntry::Chunk { hash, .. } => hash.clone(),
            _ => panic!("expected chunk"),
        };

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE chunks SET data = ?1 WHERE scope_id = ?2 AND hash = ?3",
                rusqlite::params![&replacement, scope, chunk_hash.as_str()],
            )
            .unwrap();
        }

        let err = cas
            .save_version(scope, doc, &original, SaveOptions::default())
            .await;
        assert!(
            err.is_err(),
            "sqlite {}: save should reject corrupt chunk",
            label
        );
        assert_eq!(cas.list_versions(scope, doc).await.unwrap().len(), 1);
    }

    // 2. Normal healthy reuse still works and reads back identically.
    {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("healthy.db");
        let store = SqliteStore::open(&db_path).unwrap();
        let cas = TextCas::new(store.clone(), store);
        cas.save_version(scope, doc, &original, SaveOptions::default())
            .await
            .unwrap();
        let r2 = cas
            .save_version(scope, doc, &original, SaveOptions::default())
            .await
            .unwrap();
        assert_eq!(r2.manifest.version, 2);
        assert_eq!(r2.chunks_written, 0);
        assert_eq!(r2.chunks_reused, 1);
        assert_eq!(cas.get_latest(scope, doc).await.unwrap().text, original);
    }

    // 3. Manifest key mismatch & invalid linear metadata rejected on verify/get/list/restore.
    let mutations: [(&str, Box<dyn Fn(&mut serde_json::Value)>); 6] = [
        ("version_mismatch", Box::new(|v| v["version"] = serde_json::json!(3))),
        ("scope_mismatch", Box::new(|v| v["scope_id"] = serde_json::json!("other-scope"))),
        ("doc_mismatch", Box::new(|v| v["doc_id"] = serde_json::json!("other-doc"))),
        ("parent_self_ref", Box::new(|v| v["parent_version"] = serde_json::json!(2))),
        ("restore_future", Box::new(|v| v["restored_from"] = serde_json::json!(3))),
        ("bad_created_at", Box::new(|v| v["created_at"] = serde_json::json!("bad-date"))),
    ];

    for (name, mutate) in mutations {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("audit.db");
        let store = SqliteStore::open(&db_path).unwrap();
        let cas = TextCas::new(store.clone(), store);
        cas.save_version(scope, "audit", "short v1\n", SaveOptions::default())
            .await
            .unwrap();
        cas.save_version(scope, "audit", "short v2\n", SaveOptions::default())
            .await
            .unwrap();

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let raw: String = conn
                .query_row(
                    "SELECT manifest_json FROM manifests WHERE scope_id = ?1 AND doc_id = ?2 AND version = 2",
                    rusqlite::params![scope, "audit"],
                    |r| r.get(0),
                )
                .unwrap();
            let mut json: serde_json::Value = serde_json::from_str(&raw).unwrap();
            mutate(&mut json);
            conn.execute(
                "UPDATE manifests SET manifest_json = ?1 WHERE scope_id = ?2 AND doc_id = ?3 AND version = 2",
                rusqlite::params![serde_json::to_string(&json).unwrap(), scope, "audit"],
            )
            .unwrap();
        }

        assert!(cas.verify(scope, "audit", 2).await.is_err(), "sqlite verify {}", name);
        assert!(cas.get_version(scope, "audit", 2).await.is_err(), "sqlite get {}", name);
        assert!(cas.get_latest(scope, "audit").await.is_err(), "sqlite latest {}", name);
        assert!(cas.list_versions(scope, "audit").await.is_err(), "sqlite list {}", name);
        assert!(
            cas.restore(scope, "audit", 2, SaveOptions::default()).await.is_err(),
            "sqlite restore {}",
            name
        );

        let count: i64 = {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM manifests WHERE scope_id = ?1 AND doc_id = ?2",
                rusqlite::params![scope, "audit"],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count, 2, "sqlite restore {} should not append v3", name);
    }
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
