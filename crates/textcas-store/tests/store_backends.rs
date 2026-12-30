use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tempfile::TempDir;
use textcas_core::{
    hash_bytes, ChunkHash, ChunkPayload, CoreError, DiffOptions, HashAlg, InlineSpanKind, Manifest,
    ManifestEntry, VersionSummary,
};
use textcas_store::{
    AppendResult, ChunkStore, ChunkStoreStats, DocumentSummary, FsStore, InMemoryStore,
    ManifestDraft, ManifestStore, SaveOptions, SqliteStore, StoreError, TextCas,
};
use tokio::sync::Barrier;

type ManifestMutation = (&'static str, Box<dyn Fn(&mut serde_json::Value)>);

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
    put_calls: Arc<AtomicUsize>,
    requested_hashes: Arc<Mutex<Vec<ChunkHash>>>,
    written_batches: Arc<Mutex<Vec<Vec<ChunkHash>>>>,
}

impl<C> CountingChunkStore<C> {
    fn new(inner: C) -> Self {
        Self {
            inner,
            get_calls: Arc::new(AtomicUsize::new(0)),
            put_calls: Arc::new(AtomicUsize::new(0)),
            requested_hashes: Arc::new(Mutex::new(Vec::new())),
            written_batches: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn reset(&self) {
        self.get_calls.store(0, Ordering::SeqCst);
        self.put_calls.store(0, Ordering::SeqCst);
        self.requested_hashes.lock().unwrap().clear();
        self.written_batches.lock().unwrap().clear();
    }

    fn calls(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
    }

    fn put_calls(&self) -> usize {
        self.put_calls.load(Ordering::SeqCst)
    }

    fn fetched_hashes(&self) -> Vec<ChunkHash> {
        self.requested_hashes.lock().unwrap().clone()
    }

    fn written_batches(&self) -> Vec<Vec<ChunkHash>> {
        self.written_batches.lock().unwrap().clone()
    }
}

#[async_trait]
impl<C: ChunkStore> ChunkStore for CountingChunkStore<C> {
    async fn put_chunks(
        &self,
        scope_id: &str,
        chunks: &[ChunkPayload],
    ) -> Result<usize, StoreError> {
        self.put_calls.fetch_add(1, Ordering::SeqCst);
        self.written_batches
            .lock()
            .unwrap()
            .push(chunks.iter().map(|c| c.hash.clone()).collect());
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

    async fn chunk_stats(&self, scope_id: &str) -> Result<ChunkStoreStats, StoreError> {
        self.inner.chunk_stats(scope_id).await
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
                ..SaveOptions::default()
            },
        )
        .await
        .expect("save v1");
    assert_eq!(r1.manifest.version, 1);
    assert_eq!(r1.manifest.parent_version, None);
    assert_eq!(r1.manifest.restored_from, None);
    assert_eq!(r1.chunks_written, 3);
    assert_eq!(r1.chunks_reused, 0);
    assert!(!r1.unchanged);

    // 2. Save v2 (2 unchanged chunks reused, 1 new chunk written)
    let r2 = cas
        .save_version(
            scope_a,
            doc_id,
            &v2_text,
            SaveOptions {
                author: Some("bob".to_string()),
                message: Some("update section 2".to_string()),
                ..SaveOptions::default()
            },
        )
        .await
        .expect("save v2");
    assert_eq!(r2.manifest.version, 2);
    assert_eq!(r2.manifest.parent_version, Some(1));
    assert_eq!(r2.manifest.restored_from, None);
    assert_eq!(r2.chunks_written, 1);
    assert_eq!(r2.chunks_reused, 2);
    assert!(!r2.unchanged);

    // 3. Reconstruct v1, v2, and latest
    assert_eq!(cas.get_version(scope_a, doc_id, 1).await.unwrap().text, v1_text);
    assert_eq!(cas.get_version(scope_a, doc_id, 2).await.unwrap().text, v2_text);
    assert_eq!(cas.get_latest(scope_a, doc_id).await.unwrap().text, v2_text);

    // 4. Two-stage diff proves unchanged chunks are NEVER fetched from ChunkStore
    counter.reset();
    let diff_1_2 = cas.diff(scope_a, doc_id, 1, 2).await.expect("diff v1..v2");
    assert!(!diff_1_2.stats.is_identical);
    assert_eq!(diff_1_2.new_version, Some(2));
    assert_eq!(diff_1_2.stats.skipped_chunks, 2);
    assert_eq!(diff_1_2.stats.loaded_chunks, 2);
    assert_eq!(counter.calls(), 1);
    assert_eq!(counter.fetched_hashes().len(), 2);

    // 4b. Draft diff against v1 with context + inline options:
    // Skips 2 unchanged chunks, loads ONLY 1 changed old chunk, writes ZERO versions/chunks,
    // and reports exact document line numbers!
    counter.reset();
    let draft_opts = DiffOptions {
        context_lines: Some(0),
        inline_diff: true,
    };
    let diff_draft = cas
        .diff_against_text(scope_a, doc_id, Some(1), &v2_text, &draft_opts)
        .await
        .expect("diff_against_text v1 vs draft");
    assert!(!diff_draft.stats.is_identical);
    assert_eq!(diff_draft.old_version, 1);
    assert_eq!(diff_draft.new_version, None);
    assert_eq!(diff_draft.new_label.as_deref(), Some("draft"));
    assert_eq!(diff_draft.stats.skipped_chunks, 2);
    assert_eq!(diff_draft.stats.loaded_chunks, 1);
    assert_eq!(counter.calls(), 1);
    assert_eq!(counter.fetched_hashes().len(), 1);
    assert_eq!(diff_draft.hunks.len(), 1);
    assert_eq!(diff_draft.hunks[0].old_start_line, Some(7));
    assert_eq!(diff_draft.hunks[0].new_start_line, Some(7));
    assert!(diff_draft.hunks[0]
        .lines
        .iter()
        .any(|l| l.inline_spans.iter().any(|s| s.kind == InlineSpanKind::Insert)));
    // Must not persist a new version!
    assert_eq!(cas.list_versions(scope_a, doc_id).await.unwrap().len(), 2);

    // 4c. Draft diff against latest (None) with identical text makes ZERO chunk reads!
    counter.reset();
    let diff_draft_same = cas
        .diff_against_text(scope_a, doc_id, None, &v2_text, &draft_opts)
        .await
        .expect("diff_against_text latest identical");
    assert!(diff_draft_same.stats.is_identical);
    assert_eq!(diff_draft_same.old_version, 2);
    assert_eq!(diff_draft_same.stats.skipped_chunks, 3);
    assert_eq!(diff_draft_same.stats.loaded_chunks, 0);
    assert_eq!(counter.calls(), 0);

    // 5. Restore v1 -> creates v3 reusing entries with parent_version=2 and restored_from=1
    let m3 = cas
        .restore(
            scope_a,
            doc_id,
            1,
            SaveOptions {
                author: Some("alice".to_string()),
                ..SaveOptions::default()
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
    let append_barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let c = cas.clone();
        let b = Arc::clone(&append_barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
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

    // 10. Optimistic concurrency control (`expected_version`) hit & conflict rollback
    let occ_doc = "occ-doc.md";
    let occ_v1_text = format!("# OCC v1\n\n{}\n", "alpha-".repeat(60));
    let occ_v2_text = format!("# OCC v2\n\n{}\n", "beta-".repeat(60));

    // Expecting v1 on non-existent doc fails with actual=0 and writes zero chunks / versions.
    counter.reset();
    let err = cas
        .save_version(
            scope_a,
            occ_doc,
            &occ_v1_text,
            SaveOptions {
                expected_version: Some(1),
                ..SaveOptions::default()
            },
        )
        .await
        .expect_err("expected_version=1 on missing doc must conflict");
    match err {
        StoreError::VersionConflict {
            scope_id,
            doc_id,
            expected,
            actual,
        } => {
            assert_eq!(scope_id, scope_a);
            assert_eq!(doc_id, occ_doc);
            assert_eq!(expected, 1);
            assert_eq!(actual, 0);
        }
        other => panic!("expected VersionConflict, got {:?}", other),
    }
    assert!(cas.list_versions(scope_a, occ_doc).await.unwrap().is_empty());
    assert_eq!(counter.put_calls(), 0);

    // Expecting 0 creates v1.
    let occ1 = cas
        .save_version(
            scope_a,
            occ_doc,
            &occ_v1_text,
            SaveOptions {
                expected_version: Some(0),
                ..SaveOptions::default()
            },
        )
        .await
        .expect("expected_version=0 creates v1");
    assert_eq!(occ1.manifest.version, 1);
    assert!(!occ1.unchanged);

    // Re-saving with expected_version=0 conflicts (actual=1) and rolls back.
    let err = cas
        .save_version(
            scope_a,
            occ_doc,
            &occ_v2_text,
            SaveOptions {
                expected_version: Some(0),
                ..SaveOptions::default()
            },
        )
        .await
        .expect_err("expected_version=0 on existing doc must conflict");
    assert!(matches!(
        err,
        StoreError::VersionConflict {
            expected: 0,
            actual: 1,
            ..
        }
    ));
    assert_eq!(cas.list_versions(scope_a, occ_doc).await.unwrap().len(), 1);

    // Matching expected_version=1 appends v2.
    let occ2 = cas
        .save_version(
            scope_a,
            occ_doc,
            &occ_v2_text,
            SaveOptions {
                expected_version: Some(1),
                ..SaveOptions::default()
            },
        )
        .await
        .expect("expected_version=1 appends v2");
    assert_eq!(occ2.manifest.version, 2);

    // Restore with stale expected_version=1 conflicts (actual=2) without appending v3.
    let err = cas
        .restore(
            scope_a,
            occ_doc,
            1,
            SaveOptions {
                expected_version: Some(1),
                ..SaveOptions::default()
            },
        )
        .await
        .expect_err("restore with stale expected_version must conflict");
    assert!(matches!(
        err,
        StoreError::VersionConflict {
            expected: 1,
            actual: 2,
            ..
        }
    ));
    assert_eq!(cas.list_versions(scope_a, occ_doc).await.unwrap().len(), 2);

    // Restore with matching expected_version=2 appends v3.
    let occ3 = cas
        .restore(
            scope_a,
            occ_doc,
            1,
            SaveOptions {
                expected_version: Some(2),
                ..SaveOptions::default()
            },
        )
        .await
        .expect("restore with matching expected_version succeeds");
    assert_eq!(occ3.version, 3);
    assert_eq!(occ3.parent_version, Some(2));
    assert_eq!(occ3.restored_from, Some(1));

    // Direct ManifestStore::append_manifest enforces expected_version atomically too.
    let stale_draft = ManifestDraft {
        hash_alg: HashAlg::Sha256,
        scope_id: scope_a.to_string(),
        doc_id: occ_doc.to_string(),
        restored_from: None,
        created_at: "2026-12-30T10:00:00Z".to_string(),
        author: None,
        message: None,
        total_bytes: occ1.manifest.total_bytes,
        content_hash: occ1.manifest.content_hash.clone(),
        entries: occ1.manifest.entries.clone(),
        expected_version: Some(2),
        skip_if_unchanged: false,
    };
    let err = store
        .append_manifest(stale_draft)
        .await
        .expect_err("direct append_manifest with stale expected_version must conflict");
    assert!(matches!(
        err,
        StoreError::VersionConflict {
            expected: 2,
            actual: 3,
            ..
        }
    ));
    assert_eq!(cas.list_versions(scope_a, occ_doc).await.unwrap().len(), 3);

    // Concurrent expected_version=0 race: exactly one writer wins v1, rest get VersionConflict.
    let race_create_doc = "occ-race-create.md";
    let create_barrier = Arc::new(Barrier::new(8));
    let mut race_handles = Vec::new();
    for i in 0..8 {
        let c = cas.clone();
        let b = Arc::clone(&create_barrier);
        race_handles.push(tokio::spawn(async move {
            b.wait().await;
            c.save_version(
                scope_a,
                race_create_doc,
                &format!("# Creator {}\n\n{}\n", i, "c".repeat(300)),
                SaveOptions {
                    expected_version: Some(0),
                    ..SaveOptions::default()
                },
            )
            .await
        }));
    }
    let mut winners = 0usize;
    let mut conflicts = 0usize;
    for h in race_handles {
        match h.await.unwrap() {
            Ok(res) => {
                assert_eq!(res.manifest.version, 1);
                winners += 1;
            }
            Err(StoreError::VersionConflict {
                expected: 0,
                actual: 1,
                ..
            }) => {
                conflicts += 1;
            }
            Err(other) => panic!("unexpected error in create race: {:?}", other),
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(conflicts, 7);
    assert_eq!(
        cas.list_versions(scope_a, race_create_doc).await.unwrap().len(),
        1
    );

    // Concurrent expected_version=1 race (mix of save and restore): exactly one wins v2.
    let update_barrier = Arc::new(Barrier::new(8));
    let mut update_handles = Vec::new();
    for i in 0..8 {
        let c = cas.clone();
        let b = Arc::clone(&update_barrier);
        update_handles.push(tokio::spawn(async move {
            b.wait().await;
            if i % 2 == 0 {
                c.save_version(
                    scope_a,
                    race_create_doc,
                    &format!("# Updater {}\n\n{}\n", i, "u".repeat(300)),
                    SaveOptions {
                        expected_version: Some(1),
                        ..SaveOptions::default()
                    },
                )
                .await
                .map(|r| r.manifest.version)
            } else {
                c.restore(
                    scope_a,
                    race_create_doc,
                    1,
                    SaveOptions {
                        expected_version: Some(1),
                        ..SaveOptions::default()
                    },
                )
                .await
                .map(|m| m.version)
            }
        }));
    }
    let mut upd_winners = 0usize;
    let mut upd_conflicts = 0usize;
    for h in update_handles {
        match h.await.unwrap() {
            Ok(ver) => {
                assert_eq!(ver, 2);
                upd_winners += 1;
            }
            Err(StoreError::VersionConflict {
                expected: 1,
                actual: 2,
                ..
            }) => {
                upd_conflicts += 1;
            }
            Err(other) => panic!("unexpected error in update race: {:?}", other),
        }
    }
    assert_eq!(upd_winners, 1);
    assert_eq!(upd_conflicts, 7);
    assert_eq!(
        cas.list_versions(scope_a, race_create_doc).await.unwrap().len(),
        2
    );

    // 11. `skip_if_unchanged` hit, off, stale expected_version precedence, and concurrent dedup
    let dedup_doc = "dedup-doc.md";
    let dedup_text_a = format!("# Dedup A\n\n{}\n", "dedup-a-".repeat(50));
    let dedup_text_b = format!("# Dedup B\n\n{}\n", "dedup-b-".repeat(50));

    // First save with skip_if_unchanged=true creates v1 with unchanged=false.
    let d1 = cas
        .save_version(
            scope_a,
            dedup_doc,
            &dedup_text_a,
            SaveOptions {
                skip_if_unchanged: true,
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(d1.manifest.version, 1);
    assert!(!d1.unchanged);

    // Saving identical content with skip_if_unchanged=true returns v1, unchanged=true, zero put_chunks.
    counter.reset();
    let d1_skip = cas
        .save_version(
            scope_a,
            dedup_doc,
            &dedup_text_a,
            SaveOptions {
                skip_if_unchanged: true,
                expected_version: Some(1),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(d1_skip.manifest.version, 1);
    assert!(d1_skip.unchanged);
    assert_eq!(d1_skip.chunks_written, 0);
    assert_eq!(counter.put_calls(), 0);
    assert_eq!(cas.list_versions(scope_a, dedup_doc).await.unwrap().len(), 1);

    // Saving identical content with skip_if_unchanged=false (default) still creates v2.
    let d2 = cas
        .save_version(scope_a, dedup_doc, &dedup_text_a, SaveOptions::default())
        .await
        .unwrap();
    assert_eq!(d2.manifest.version, 2);
    assert!(!d2.unchanged);

    // Stale expected_version MUST fail even when skip_if_unchanged=true and content matches latest.
    let err = cas
        .save_version(
            scope_a,
            dedup_doc,
            &dedup_text_a,
            SaveOptions {
                expected_version: Some(1),
                skip_if_unchanged: true,
                ..SaveOptions::default()
            },
        )
        .await
        .expect_err("stale expected_version must win over skip_if_unchanged");
    assert!(matches!(
        err,
        StoreError::VersionConflict {
            expected: 1,
            actual: 2,
            ..
        }
    ));

    // Concurrent identical saves with skip_if_unchanged=true produce only ONE new version (v3).
    let dedup_barrier = Arc::new(Barrier::new(8));
    let mut dedup_handles = Vec::new();
    for _ in 0..8 {
        let c = cas.clone();
        let body = dedup_text_b.clone();
        let b = Arc::clone(&dedup_barrier);
        dedup_handles.push(tokio::spawn(async move {
            b.wait().await;
            c.save_version(
                scope_a,
                dedup_doc,
                &body,
                SaveOptions {
                    skip_if_unchanged: true,
                    ..SaveOptions::default()
                },
            )
            .await
            .unwrap()
        }));
    }
    let mut created_count = 0usize;
    let mut skipped_count = 0usize;
    for h in dedup_handles {
        let res = h.await.unwrap();
        assert_eq!(res.manifest.version, 3);
        if res.unchanged {
            skipped_count += 1;
        } else {
            created_count += 1;
        }
    }
    assert_eq!(created_count, 1);
    assert_eq!(skipped_count, 7);
    assert_eq!(cas.list_versions(scope_a, dedup_doc).await.unwrap().len(), 3);

    // 12. Chunk deduplication, ascending hash write order, and cross-document reverse-order concurrency
    let mut blocks: Vec<String> = (0..6)
        .map(|i| format!("块序号{:02}-{}", i, "跨文档并发反序写块防死锁测试载荷".repeat(16)))
        .collect();
    // Sort blocks by descending hash so forward document order is strictly reverse-hash order.
    blocks.sort_by(|a, b| {
        let ha = hash_bytes(HashAlg::Sha256, format!("{}\n\n", a).as_bytes());
        let hb = hash_bytes(HashAlg::Sha256, format!("{}\n\n", b).as_bytes());
        hb.cmp(&ha)
    });

    // Document with reverse-hash blocks AND duplicate block reference:
    // put_chunks MUST receive deduplicated, strictly ascending hashes,
    // while Manifest.entries MUST preserve original order and duplicate reference.
    let dup_doc_text = format!(
        "{}\n\n{}\n\n{}\n\n{}\n",
        blocks[0], blocks[1], blocks[0], blocks[2]
    );
    counter.reset();
    let dup_res = cas
        .save_version(scope_a, "dup-order-doc", &dup_doc_text, SaveOptions::default())
        .await
        .unwrap();
    // The atomic writer issues SQL inside the manifest transaction. A test-only
    // trigger checks the actual insertion order there (scripts/test-postgres.sh).
    #[cfg(feature = "postgres")]
    let atomic = store.atomic_writer().is_some();
    #[cfg(not(feature = "postgres"))]
    let atomic = false;
    if atomic {
        assert_eq!(counter.put_calls(), 0);
        assert_eq!(dup_res.chunks_written + dup_res.chunks_reused, 3);
    } else {
        let batches = counter.written_batches();
        assert_eq!(batches.len(), 1);
        let written = &batches[0];
        assert_eq!(written.len(), 3);
        assert!(
            written.windows(2).all(|w| w[0] < w[1]),
            "put_chunks must receive strictly ascending deduplicated hashes: {:?}",
            written
        );
    }
    let chunk_entries: Vec<ChunkHash> = dup_res
        .manifest
        .entries
        .iter()
        .filter_map(|e| match e {
            ManifestEntry::Chunk { hash, .. } => Some(hash.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(chunk_entries.len(), 4);
    assert_eq!(chunk_entries[0], chunk_entries[2]);
    assert_eq!(
        cas.get_latest(scope_a, "dup-order-doc").await.unwrap().text,
        dup_doc_text
    );

    // Direct ChunkStore::put_chunks with unsorted duplicates & corrupted duplicate check.
    let direct_payloads: Vec<ChunkPayload> = blocks
        .iter()
        .map(|b| {
            let bytes = format!("direct-{}", b).into_bytes();
            let hash = hash_bytes(HashAlg::Sha256, &bytes);
            ChunkPayload { hash, bytes }
        })
        .collect();
    let mut unsorted_with_dups = vec![
        direct_payloads[5].clone(),
        direct_payloads[1].clone(),
        direct_payloads[3].clone(),
        direct_payloads[5].clone(),
        direct_payloads[0].clone(),
        direct_payloads[1].clone(),
    ];
    let inserted = store
        .put_chunks("direct-order-scope", &unsorted_with_dups)
        .await
        .unwrap();
    assert_eq!(inserted, 4);
    // Re-inserting same unsorted batch inserts 0.
    assert_eq!(
        store
            .put_chunks("direct-order-scope", &unsorted_with_dups)
            .await
            .unwrap(),
        0
    );
    // A batch containing a corrupted duplicate payload must be rejected before dedup drops it.
    let mut bad_dup = direct_payloads[0].clone();
    bad_dup.bytes[0] ^= 0x01;
    unsorted_with_dups.push(bad_dup);
    assert!(store
        .put_chunks("direct-order-scope", &unsorted_with_dups)
        .await
        .is_err());

    // Cross-document reverse-order concurrent chunk writes within the same scope.
    let reverse_scope = "cross-doc-reverse-scope";
    let mut cross_handles = Vec::new();
    for round in 0..4usize {
        let round_blocks: Vec<String> = (0..6)
            .map(|i| {
                format!(
                    "round-{}-block-{}-{}",
                    round,
                    i,
                    "reverse-concurrent-chunk-write-".repeat(12)
                )
            })
            .collect();
        let fwd_text = round_blocks.join("\n\n") + "\n";
        let mut rev_blocks = round_blocks.clone();
        rev_blocks.reverse();
        let rev_text = rev_blocks.join("\n\n") + "\n";

        let c1 = cas.clone();
        let fwd_doc = format!("cross-fwd-{}", round);
        let fwd_expected = fwd_text.clone();
        cross_handles.push(tokio::spawn(async move {
            c1.save_version(reverse_scope, &fwd_doc, &fwd_text, SaveOptions::default())
                .await
                .unwrap();
            let got = c1.get_latest(reverse_scope, &fwd_doc).await.unwrap();
            assert_eq!(got.text, fwd_expected);
            c1.verify(reverse_scope, &fwd_doc, 1).await.unwrap();
        }));

        let c2 = cas.clone();
        let rev_doc = format!("cross-rev-{}", round);
        let rev_expected = rev_text.clone();
        cross_handles.push(tokio::spawn(async move {
            c2.save_version(reverse_scope, &rev_doc, &rev_text, SaveOptions::default())
                .await
                .unwrap();
            let got = c2.get_latest(reverse_scope, &rev_doc).await.unwrap();
            assert_eq!(got.text, rev_expected);
            c2.verify(reverse_scope, &rev_doc, 1).await.unwrap();
        }));

        // Also stress direct put_chunks concurrently in opposite orders on the same scope.
        let s1 = store.clone();
        let s2 = store.clone();
        let raw_fwd: Vec<ChunkPayload> = (0..6)
            .map(|i| {
                let bytes = format!("raw-r{}-b{}-{}", round, i, "z".repeat(300)).into_bytes();
                let hash = hash_bytes(HashAlg::Sha256, &bytes);
                ChunkPayload { hash, bytes }
            })
            .collect();
        let mut raw_rev = raw_fwd.clone();
        raw_rev.reverse();
        cross_handles.push(tokio::spawn(async move {
            s1.put_chunks(reverse_scope, &raw_fwd).await.unwrap();
        }));
        cross_handles.push(tokio::spawn(async move {
            s2.put_chunks(reverse_scope, &raw_rev).await.unwrap();
        }));
    }
    for h in cross_handles {
        h.await.unwrap();
    }

    // 13. list_documents, stats, and diff_against_text (zero writes, skips unchanged chunks)
    let docs_a = cas.list_documents(scope_a).await.unwrap();
    assert!(docs_a.iter().any(|d| d.doc_id == doc_id && d.latest_version == 3 && d.version_count == 3));
    assert!(docs_a.windows(2).all(|w| w[0].doc_id < w[1].doc_id));
    let docs_empty = cas.list_documents("never-used-scope").await.unwrap();
    assert!(docs_empty.is_empty());

    let stats_b = cas.stats(scope_b).await.unwrap();
    assert_eq!(stats_b.scope_id, scope_b);
    assert_eq!(stats_b.document_count, 1);
    assert_eq!(stats_b.version_count, 1);
    assert_eq!(stats_b.unique_chunks, 3);
    assert!(stats_b.logical_bytes > 0);
    assert_eq!(stats_b.dedup_saved_bytes, 0);

    // Save v2 in scope_b sharing 2 chunks -> dedup_saved_bytes > 0
    cas.save_version(scope_b, doc_id, &v2_text, SaveOptions::default())
        .await
        .unwrap();
    let stats_b2 = cas.stats(scope_b).await.unwrap();
    assert_eq!(stats_b2.document_count, 1);
    assert_eq!(stats_b2.version_count, 2);
    assert_eq!(stats_b2.unique_chunks, 4);
    assert!(stats_b2.dedup_saved_bytes > 0);

    // diff_against_text: identical draft loads 0 chunks from ChunkStore
    counter.reset();
    let draft_same = cas
        .diff_against_text(scope_b, doc_id, Some(1), &v1_text, &DiffOptions::default())
        .await
        .unwrap();
    assert_eq!(draft_same.old_version, 1);
    assert_eq!(draft_same.new_version, None);
    assert_eq!(draft_same.new_label.as_deref(), Some("draft"));
    assert!(draft_same.stats.is_identical);
    assert_eq!(draft_same.stats.skipped_chunks, 3);
    assert_eq!(counter.calls(), 0);

    // diff_against_text: 1 changed chunk fetches ONLY the 1 old chunk (draft chunk served from memory)
    counter.reset();
    let draft_diff = cas
        .diff_against_text(scope_b, doc_id, Some(1), &v2_text, &DiffOptions::default())
        .await
        .unwrap();
    assert_eq!(draft_diff.old_version, 1);
    assert_eq!(draft_diff.new_version, None);
    assert!(!draft_diff.stats.is_identical);
    assert_eq!(draft_diff.stats.skipped_chunks, 2);
    assert_eq!(counter.calls(), 1);
    assert_eq!(counter.fetched_hashes().len(), 1);
    // Ensure diff_against_text wrote zero versions or chunks
    assert_eq!(cas.list_versions(scope_b, doc_id).await.unwrap().len(), 2);
    assert_eq!(counter.put_calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_store_passes_full_contract() {
    run_backend_contract(InMemoryStore::new()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    let mutations: [ManifestMutation; 6] = [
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
    let mutations: [ManifestMutation; 6] = [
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fs_independent_handles_enforce_expected_version_atomically() {
    // Independent FsStore handles have separate in-process mutexes, exercising the atomic
    // filesystem `hard_link` conflict path used across OS processes.
    let dir = TempDir::new().unwrap();
    let _init = FsStore::open(dir.path()).unwrap();
    let scope = "multi-proc-fs";
    let doc = "shared-doc";

    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();
    for i in 0..6 {
        let store = FsStore::open(dir.path()).unwrap();
        let cas = TextCas::new(store.clone(), store);
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            cas.save_version(
                scope,
                doc,
                &format!("# Proc {}\n\n{}\n", i, "p".repeat(300)),
                SaveOptions {
                    expected_version: Some(0),
                    ..SaveOptions::default()
                },
            )
            .await
        }));
    }
    let mut winners = 0usize;
    let mut conflicts = 0usize;
    for h in handles {
        match h.await.unwrap() {
            Ok(res) => {
                assert_eq!(res.manifest.version, 1);
                winners += 1;
            }
            Err(StoreError::VersionConflict {
                expected: 0,
                actual,
                ..
            }) => {
                assert!(actual >= 1);
                conflicts += 1;
            }
            Err(other) => panic!("unexpected fs multi-handle error: {:?}", other),
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(conflicts, 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_independent_connections_handle_cold_start_occ_dedup_and_reverse_chunks() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("cold-start-multi-conn.db");
    // Intentionally do NOT pre-create `db_path`: all 6 connections race on cold-start init.
    let scope = "multi-conn-sqlite";
    let doc = "shared-doc";

    // 1. Cold-start concurrent expected_version=0 across 6 independent SQLite connections.
    let create_barrier = Arc::new(Barrier::new(6));
    let mut create_handles = Vec::new();
    for i in 0..6 {
        let path = db_path.clone();
        let b = Arc::clone(&create_barrier);
        create_handles.push(tokio::spawn(async move {
            b.wait().await;
            let store = tokio::task::spawn_blocking(move || SqliteStore::open(path))
                .await
                .unwrap()
                .expect("cold-start SqliteStore::open must not fail with database is locked");
            let cas = TextCas::new(store.clone(), store);
            cas.save_version(
                scope,
                doc,
                &format!("# Conn {}\n\n{}\n", i, "s".repeat(300)),
                SaveOptions {
                    expected_version: Some(0),
                    ..SaveOptions::default()
                },
            )
            .await
        }));
    }
    let mut winners = 0usize;
    let mut conflicts = 0usize;
    for h in create_handles {
        match h.await.unwrap() {
            Ok(res) => {
                assert_eq!(res.manifest.version, 1);
                winners += 1;
            }
            Err(StoreError::VersionConflict {
                expected: 0,
                actual: 1,
                ..
            }) => {
                conflicts += 1;
            }
            Err(other) => panic!("unexpected sqlite multi-conn error: {:?}", other),
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(conflicts, 5);

    // 2. Concurrent skip_if_unchanged=true across 6 independent SQLite connections.
    let dedup_body = format!("# Shared Dedup v2\n\n{}\n", "d".repeat(320));
    let dedup_barrier = Arc::new(Barrier::new(6));
    let mut dedup_handles = Vec::new();
    for _ in 0..6 {
        let path = db_path.clone();
        let body = dedup_body.clone();
        let b = Arc::clone(&dedup_barrier);
        dedup_handles.push(tokio::spawn(async move {
            let store = SqliteStore::open(&path).unwrap();
            let cas = TextCas::new(store.clone(), store);
            b.wait().await;
            cas.save_version(
                scope,
                doc,
                &body,
                SaveOptions {
                    skip_if_unchanged: true,
                    ..SaveOptions::default()
                },
            )
            .await
            .unwrap()
        }));
    }
    let mut created = 0usize;
    let mut skipped = 0usize;
    for h in dedup_handles {
        let res = h.await.unwrap();
        assert_eq!(res.manifest.version, 2);
        if res.unchanged {
            skipped += 1;
        } else {
            created += 1;
        }
    }
    assert_eq!(created, 1);
    assert_eq!(skipped, 5);
    let check_store = SqliteStore::open(&db_path).unwrap();
    let check_cas = TextCas::new(check_store.clone(), check_store);
    assert_eq!(check_cas.list_versions(scope, doc).await.unwrap().len(), 2);

    // 3. Concurrent reverse-order chunk writes across independent connections.
    let blocks: Vec<String> = (0..6)
        .map(|i| format!("sqlite-multi-conn-block-{}-{}", i, "m".repeat(300)))
        .collect();
    let fwd_text = blocks.join("\n\n") + "\n";
    let mut rev_blocks = blocks.clone();
    rev_blocks.reverse();
    let rev_text = rev_blocks.join("\n\n") + "\n";

    let chunk_barrier = Arc::new(Barrier::new(6));
    let mut chunk_handles = Vec::new();
    for i in 0..6 {
        let store = SqliteStore::open(&db_path).unwrap();
        let cas = TextCas::new(store.clone(), store);
        let text = if i % 2 == 0 {
            fwd_text.clone()
        } else {
            rev_text.clone()
        };
        let d = format!("rev-doc-{}", i);
        let b = Arc::clone(&chunk_barrier);
        chunk_handles.push(tokio::spawn(async move {
            b.wait().await;
            let res = cas
                .save_version(scope, &d, &text, SaveOptions::default())
                .await
                .unwrap();
            assert_eq!(res.manifest.version, 1);
            assert_eq!(cas.get_latest(scope, &d).await.unwrap().text, text);
        }));
    }
    for h in chunk_handles {
        h.await.unwrap();
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "run scripts/test-postgres.sh with an isolated PG17 database"]
async fn postgres_store_passes_full_contract() {
    let url = std::env::var("TEXTCAS_TEST_PG").unwrap();
    let store = textcas_store::PostgresStore::connect(&url).await.unwrap();
    run_backend_contract(store).await;
    let reopened = textcas_store::PostgresStore::connect(&url).await.unwrap();
    let cas = TextCas::new(reopened.clone(), reopened);
    assert_eq!(
        cas.get_latest("org/acme:prod", "docs/架构宪章.md")
            .await
            .unwrap()
            .text,
        sample_v1()
    );
}

#[tokio::test]
async fn fs_skip_if_unchanged_rejects_corrupted_and_missing_chunks() {
    let scope = "tenant-corrupt";
    let doc = "doc-a";
    let original = "a".repeat(300);

    enum Fault {
        SameLen,
        Truncated,
        Missing,
    }

    for (label, fault) in [
        ("same_len", Fault::SameLen),
        ("truncated", Fault::Truncated),
        ("missing", Fault::Missing),
    ] {
        let dir = TempDir::new().unwrap();
        let store = FsStore::open(dir.path()).unwrap();
        let counter = CountingChunkStore::new(store.clone());
        let cas = TextCas::new(store.clone(), counter.clone());

        let r1 = cas
            .save_version(scope, doc, &original, SaveOptions::default())
            .await
            .unwrap();
        assert_eq!(r1.manifest.version, 1);
        let chunk_hash = match &r1.manifest.entries[0] {
            ManifestEntry::Chunk { hash, .. } => hash.clone(),
            _ => panic!("expected chunk entry"),
        };
        let scope_hash = textcas_core::hash_str(HashAlg::Sha256, scope);
        let chunk_file = dir
            .path()
            .join("scopes")
            .join(scope_hash.as_str())
            .join("chunks")
            .join(&chunk_hash.as_str()[0..2])
            .join(chunk_hash.as_str());

        match fault {
            Fault::SameLen => std::fs::write(&chunk_file, "b".repeat(300)).unwrap(),
            Fault::Truncated => std::fs::write(&chunk_file, "a".repeat(100)).unwrap(),
            Fault::Missing => std::fs::remove_file(&chunk_file).unwrap(),
        }

        // Conflict precedence is preserved even when the latest version's chunk is damaged.
        counter.reset();
        let err = cas
            .save_version(
                scope,
                doc,
                &original,
                SaveOptions {
                    expected_version: Some(0),
                    skip_if_unchanged: true,
                    ..SaveOptions::default()
                },
            )
            .await
            .expect_err("stale expected_version must still conflict");
        assert!(matches!(
            err,
            StoreError::VersionConflict {
                expected: 0,
                actual: 1,
                ..
            }
        ));
        assert_eq!(counter.put_calls(), 0);

        // Matching expected_version + skip_if_unchanged MUST fail with integrity error and zero writes.
        for exp in [Some(1), None] {
            counter.reset();
            let err = cas
                .save_version(
                    scope,
                    doc,
                    &original,
                    SaveOptions {
                        expected_version: exp,
                        skip_if_unchanged: true,
                        ..SaveOptions::default()
                    },
                )
                .await
                .expect_err(&format!("fs {} (exp={:?}) must reject damaged chunk", label, exp));
            match fault {
                Fault::SameLen => {
                    assert!(matches!(err, StoreError::Core(CoreError::HashMismatch { .. })));
                }
                Fault::Truncated => {
                    assert!(matches!(err, StoreError::Core(CoreError::SizeMismatch { .. })));
                }
                Fault::Missing => {
                    assert!(matches!(err, StoreError::Core(CoreError::MissingChunk { .. })));
                }
            }
            assert_eq!(counter.put_calls(), 0, "fs {}: must perform zero chunk writes", label);
            assert_eq!(cas.list_versions(scope, doc).await.unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn sqlite_skip_if_unchanged_rejects_corrupted_and_missing_chunks() {
    let scope = "tenant-corrupt";
    let doc = "doc-a";
    let original = "a".repeat(300);

    enum Fault {
        SameLen,
        Truncated,
        Missing,
    }

    for (label, fault) in [
        ("same_len", Fault::SameLen),
        ("truncated", Fault::Truncated),
        ("missing", Fault::Missing),
    ] {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("corrupt.db");
        let store = SqliteStore::open(&db_path).unwrap();
        let counter = CountingChunkStore::new(store.clone());
        let cas = TextCas::new(store.clone(), counter.clone());

        let r1 = cas
            .save_version(scope, doc, &original, SaveOptions::default())
            .await
            .unwrap();
        let chunk_hash = match &r1.manifest.entries[0] {
            ManifestEntry::Chunk { hash, .. } => hash.clone(),
            _ => panic!("expected chunk entry"),
        };

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            match fault {
                Fault::SameLen => {
                    conn.execute(
                        "UPDATE chunks SET data = ?1 WHERE scope_id = ?2 AND hash = ?3",
                        rusqlite::params!["b".repeat(300).into_bytes(), scope, chunk_hash.as_str()],
                    )
                    .unwrap();
                }
                Fault::Truncated => {
                    conn.execute(
                        "UPDATE chunks SET data = ?1 WHERE scope_id = ?2 AND hash = ?3",
                        rusqlite::params!["a".repeat(100).into_bytes(), scope, chunk_hash.as_str()],
                    )
                    .unwrap();
                }
                Fault::Missing => {
                    conn.execute(
                        "DELETE FROM chunks WHERE scope_id = ?1 AND hash = ?2",
                        rusqlite::params![scope, chunk_hash.as_str()],
                    )
                    .unwrap();
                }
            }
        }

        // Conflict precedence is preserved even when the latest version's chunk is damaged.
        counter.reset();
        let err = cas
            .save_version(
                scope,
                doc,
                &original,
                SaveOptions {
                    expected_version: Some(0),
                    skip_if_unchanged: true,
                    ..SaveOptions::default()
                },
            )
            .await
            .expect_err("stale expected_version must still conflict");
        assert!(matches!(
            err,
            StoreError::VersionConflict {
                expected: 0,
                actual: 1,
                ..
            }
        ));
        assert_eq!(counter.put_calls(), 0);

        // Matching expected_version + skip_if_unchanged MUST fail with integrity error and zero writes.
        for exp in [Some(1), None] {
            counter.reset();
            let err = cas
                .save_version(
                    scope,
                    doc,
                    &original,
                    SaveOptions {
                        expected_version: exp,
                        skip_if_unchanged: true,
                        ..SaveOptions::default()
                    },
                )
                .await
                .expect_err(&format!(
                    "sqlite {} (exp={:?}) must reject damaged chunk",
                    label, exp
                ));
            match fault {
                Fault::SameLen => {
                    assert!(matches!(err, StoreError::Core(CoreError::HashMismatch { .. })));
                }
                Fault::Truncated => {
                    assert!(matches!(err, StoreError::Core(CoreError::SizeMismatch { .. })));
                }
                Fault::Missing => {
                    assert!(matches!(err, StoreError::Core(CoreError::MissingChunk { .. })));
                }
            }
            assert_eq!(
                counter.put_calls(),
                0,
                "sqlite {}: must perform zero chunk writes",
                label
            );
            assert_eq!(cas.list_versions(scope, doc).await.unwrap().len(), 1);
        }
    }
}

/// Simulates a concurrent dedup race where `get_latest_manifest` misses the fast path (`None`),
/// then `append_manifest` returns `unchanged = true` with a manifest whose chunk is damaged or
/// missing in the chunk store.
#[derive(Clone)]
struct RacingUnchangedManifestStore {
    returned_manifest: Manifest,
}

#[async_trait]
impl ManifestStore for RacingUnchangedManifestStore {
    async fn append_manifest(&self, _draft: ManifestDraft) -> Result<AppendResult, StoreError> {
        Ok(AppendResult {
            manifest: self.returned_manifest.clone(),
            unchanged: true,
        })
    }

    async fn get_manifest(
        &self,
        _scope_id: &str,
        _doc_id: &str,
        _version: u64,
    ) -> Result<Option<Manifest>, StoreError> {
        Ok(Some(self.returned_manifest.clone()))
    }

    async fn get_latest_manifest(
        &self,
        _scope_id: &str,
        _doc_id: &str,
    ) -> Result<Option<Manifest>, StoreError> {
        // Force `save_version` past the fast-path so it hits `append_manifest` -> `unchanged=true`.
        Ok(None)
    }

    async fn list_manifests(
        &self,
        _scope_id: &str,
        _doc_id: &str,
    ) -> Result<Vec<VersionSummary>, StoreError> {
        Ok(vec![self.returned_manifest.summary()])
    }

    async fn list_documents(&self, _scope_id: &str) -> Result<Vec<DocumentSummary>, StoreError> {
        Ok(vec![DocumentSummary {
            scope_id: self.returned_manifest.scope_id.clone(),
            doc_id: self.returned_manifest.doc_id.clone(),
            latest_version: self.returned_manifest.version,
            version_count: 1,
            total_bytes: self.returned_manifest.total_bytes,
            content_hash: self.returned_manifest.content_hash.clone(),
            updated_at: self.returned_manifest.created_at.clone(),
            author: self.returned_manifest.author.clone(),
            message: self.returned_manifest.message.clone(),
        }])
    }
}

#[derive(Clone)]
struct FaultyReadChunkStore {
    inner: InMemoryStore,
    override_get: Option<Vec<u8>>,
    drop_on_get: bool,
}

#[async_trait]
impl ChunkStore for FaultyReadChunkStore {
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
        if self.drop_on_get {
            return Ok(HashMap::new());
        }
        let mut map = self.inner.get_chunks(scope_id, hashes).await?;
        if let Some(ref corrupt) = self.override_get {
            for val in map.values_mut() {
                *val = corrupt.clone();
            }
        }
        Ok(map)
    }

    async fn has_chunk(&self, scope_id: &str, hash: &ChunkHash) -> Result<bool, StoreError> {
        self.inner.has_chunk(scope_id, hash).await
    }

    async fn chunk_stats(&self, scope_id: &str) -> Result<ChunkStoreStats, StoreError> {
        self.inner.chunk_stats(scope_id).await
    }
}

#[tokio::test]
async fn split_racing_skip_must_match_actual_input_even_when_returned_version_is_valid() {
    let seed = InMemoryStore::new();
    let original = "a".repeat(300);
    let stored = TextCas::new(seed.clone(), seed.clone())
        .save_version("s", "d", &original, SaveOptions::default())
        .await
        .unwrap();
    let manifests = RacingUnchangedManifestStore {
        returned_manifest: stored.manifest,
    };
    let cas = TextCas::new(manifests, seed.clone());
    let result = cas
        .save_version(
            "s",
            "d",
            &"b".repeat(300),
            SaveOptions {
                skip_if_unchanged: true,
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(result, Err(StoreError::Integrity(_))));
    assert_eq!(cas.get_version("s", "d", 1).await.unwrap().text, original);
    assert_eq!(seed.list_manifests("s", "d").await.unwrap().len(), 1);
}

#[tokio::test]
async fn concurrent_dedup_return_path_rejects_corrupted_and_missing_chunks() {
    let scope = "race-verify";
    let doc = "doc";
    let original = "a".repeat(300);

    // Produce a valid v1 manifest first.
    let seed = InMemoryStore::new();
    let seed_cas = TextCas::new(seed.clone(), seed);
    let r1 = seed_cas
        .save_version(scope, doc, &original, SaveOptions::default())
        .await
        .unwrap();

    // Case 1: Concurrent dedup returns `unchanged=true`, but stored chunk read back is corrupted.
    let manifest_store = RacingUnchangedManifestStore {
        returned_manifest: r1.manifest.clone(),
    };
    let corrupt_chunks = FaultyReadChunkStore {
        inner: InMemoryStore::new(),
        override_get: Some("b".repeat(300).into_bytes()),
        drop_on_get: false,
    };
    let cas_corrupt = TextCas::new(manifest_store.clone(), corrupt_chunks);
    let err = cas_corrupt
        .save_version(
            scope,
            doc,
            &original,
            SaveOptions {
                skip_if_unchanged: true,
                ..SaveOptions::default()
            },
        )
        .await
        .expect_err("concurrent dedup path must reject corrupted chunk");
    assert!(matches!(err, StoreError::Core(CoreError::HashMismatch { .. })));

    // Case 2: Concurrent dedup returns `unchanged=true`, but referenced chunk is missing.
    let missing_chunks = FaultyReadChunkStore {
        inner: InMemoryStore::new(),
        override_get: None,
        drop_on_get: true,
    };
    let cas_missing = TextCas::new(manifest_store, missing_chunks);
    let err = cas_missing
        .save_version(
            scope,
            doc,
            &original,
            SaveOptions {
                skip_if_unchanged: true,
                ..SaveOptions::default()
            },
        )
        .await
        .expect_err("concurrent dedup path must reject missing chunk");
    assert!(matches!(err, StoreError::Core(CoreError::MissingChunk { .. })));
}

#[tokio::test]
async fn changed_path_only_including_draft() {
    let cfg = textcas_core::ChunkConfig {
        max_chunk_bytes: Some(1024),
        strategy: textcas_core::ChunkStrategy::BlankLineParagraph,
        ..Default::default()
    };
    use std::fmt::Write;
    let mut before = String::new();
    let padding = "x".repeat(1020);
    for n in 0..160 {
        write!(before, "{n:04}{padding}").unwrap();
    }
    let mut after = before.clone();
    after.replace_range(100..101, "y");
    let store = InMemoryStore::new();
    let counter = CountingChunkStore::new(store.clone());
    let cas = TextCas::new(store, counter.clone()).with_chunk_config(cfg);
    let old = cas
        .save_version("tree", "doc", &before, SaveOptions::default())
        .await
        .unwrap()
        .manifest;
    let new = cas
        .save_version("tree", "doc", &after, SaveOptions::default())
        .await
        .unwrap()
        .manifest;
    let all = |s: &str| {
        textcas_core::chunk_text(s, &cfg)
            .chunks
            .into_iter()
            .map(|c| c.hash)
            .collect::<std::collections::BTreeSet<_>>()
    };
    let a = all(&before);
    let b = all(&after);
    assert!(a.intersection(&b).count() > 100);
    let expected: Vec<_> = a.symmetric_difference(&b).cloned().collect();
    assert_eq!(expected.len(), 6);
    counter.reset();
    assert!(
        cas.diff("tree", "doc", 1, 1)
            .await
            .unwrap()
            .stats
            .is_identical
    );
    assert_eq!(counter.calls(), 0);
    let diff = cas.diff("tree", "doc", 1, 2).await.unwrap();
    assert_eq!(counter.calls(), 3);
    let mut reads = counter.fetched_hashes();
    reads.sort();
    assert_eq!(reads, expected);
    assert_eq!(diff.hunks[0].old_entry_range, 0..1);
    assert_eq!(diff.hunks[0].old_byte_range, 0..1024);
    let plan = textcas_core::plan_diff(&old, &new).unwrap();
    let partial = counter
        .get_chunks("tree", plan.required_hashes())
        .await
        .unwrap();
    assert!(matches!(
        textcas_core::execute_diff(&old, &new, &plan, &partial),
        Err(CoreError::MissingChunk { .. })
    ));
    counter.reset();
    let draft = cas
        .diff_against_text("tree", "doc", Some(1), &after, &DiffOptions::default())
        .await
        .unwrap();
    let mut reads = counter.fetched_hashes();
    reads.sort();
    assert_eq!(reads, a.difference(&b).cloned().collect::<Vec<_>>());
    // The draft already supplies the rest of this single logical line.
    assert_eq!(draft.hunks[0].new_byte_range, 0..after.len() as u64);
    assert_eq!(counter.put_calls(), 0);
    assert_eq!(cas.get_latest("tree", "doc").await.unwrap().text, after);
    cas.restore("tree", "doc", 1, SaveOptions::default())
        .await
        .unwrap();
    assert_eq!(cas.get_latest("tree", "doc").await.unwrap().text, before);
}

#[cfg(feature = "zstd")]
async fn mixed_codec<S: ManifestStore + ChunkStore + Clone + 'static>(store: S) {
    use textcas_store::CompressedChunkStore;
    let cfg = textcas_core::ChunkConfig {
        max_chunk_bytes: Some(1024),
        ..Default::default()
    };
    let compressed = CompressedChunkStore::new(store.clone());
    let cas = TextCas::new(store.clone(), compressed.clone()).with_chunk_config(cfg);
    let raw =
        TextCas::new(store.clone(), compressed.with_compression(false)).with_chunk_config(cfg);
    let a = "中文🙂abc".repeat(17000);
    let b = format!("edited\n\n{a}\n\n{}", "z".repeat(1900));
    cas.save_version("mix", "doc", &a, SaveOptions::default())
        .await
        .unwrap();
    let unique: usize = textcas_core::chunk_text(&a, &cfg)
        .chunks
        .iter()
        .map(|c| c.bytes.len())
        .sum();
    assert!(store.chunk_stats("mix").await.unwrap().stored_bytes < unique as u64);
    assert_eq!(raw.get_latest("mix", "doc").await.unwrap().text, a);
    raw.save_version("mix", "doc", &b, SaveOptions::default())
        .await
        .unwrap();
    assert_eq!(cas.get_latest("mix", "doc").await.unwrap().text, b);
    assert!(
        !cas.diff("mix", "doc", 1, 2)
            .await
            .unwrap()
            .stats
            .is_identical
    );
    cas.verify("mix", "doc", 2).await.unwrap();
    let chunks = textcas_core::chunk_text(&b, &cfg).chunks;
    assert_eq!(
        cas.chunk_store().put_chunks("mix", &chunks).await.unwrap(),
        0
    );
    assert!(!cas
        .chunk_store()
        .has_chunk("other", &chunks[0].hash)
        .await
        .unwrap());
    let mut bad = chunks[0].clone();
    bad.bytes.push(0);
    assert!(cas.chunk_store().put_chunks("mix", &[bad]).await.is_err());
}

#[cfg(feature = "zstd")]
#[tokio::test]
async fn compressed_and_plain_backends() {
    let dir = TempDir::new().unwrap();
    mixed_codec(InMemoryStore::new()).await;
    mixed_codec(SqliteStore::open(dir.path().join("mix.db")).unwrap()).await;
    mixed_codec(FsStore::open(dir.path().join("fs")).unwrap()).await;
}

#[cfg(feature = "zstd")]
#[tokio::test]
async fn nested_codec_honors_explicit_encoding() {
    use textcas_store::CompressedChunkStore;
    let inner = CompressedChunkStore::new(InMemoryStore::new()).with_compression(false);
    let plain = "a".repeat(4096);
    let chunks = textcas_core::chunk_text(&plain, &Default::default()).chunks;
    inner
        .put_with_encoding("direct", &chunks, true)
        .await
        .unwrap();
    let outer = CompressedChunkStore::new(inner);
    outer.put_chunks("nested", &chunks).await.unwrap();
    outer
        .put_with_encoding("raw", &chunks, false)
        .await
        .unwrap();
    for scope in ["direct", "nested", "raw"] {
        let size = outer.chunk_stats(scope).await.unwrap().stored_bytes;
        assert_eq!(size < plain.len() as u64, scope != "raw");
        let map = outer
            .get_chunks(scope, std::slice::from_ref(&chunks[0].hash))
            .await
            .unwrap();
        assert_eq!(map[&chunks[0].hash], plain.as_bytes());
    }
}
