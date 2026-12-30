use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use textcas_core::{
    hash_bytes, ChunkConfig, ChunkHash, ChunkPayload, CoreError, HashAlg, Manifest, ManifestEntry,
    SCHEMA_VERSION,
};
use textcas_store::{
    ChunkMaintenance, ChunkStore, DeleteOptions, ExportOptions, FsStore, GcOptions, ImportOptions,
    InMemoryStore, ManifestMaintenance, ManifestStore, PrunePolicy, SaveOptions, SqliteStore,
    StoreError, TextCas, DEFAULT_GC_MIN_AGE,
};

fn long_block(tag: &str) -> String {
    format!("{}-{}", tag, "内容寻址存储生命周期与垃圾回收测试块。".repeat(12))
}

async fn run_lifecycle_and_gc_contract<S>(store: S)
where
    S: ManifestStore + ChunkStore + ManifestMaintenance + ChunkMaintenance + Clone + 'static,
{
    let cas = TextCas::new(store.clone(), store.clone());
    let scope_a = "lifecycle/scope-a";
    let scope_b = "lifecycle/scope-b";

    let shared = long_block("shared");
    let only_a1 = long_block("only-a1");
    let only_a2 = long_block("only-a2");
    let only_b = long_block("only-b");

    let doc_a_v1 = format!("# Doc A\n\n{}\n\n{}\n", shared, only_a1);
    let doc_a_v2 = format!("# Doc A\n\n{}\n\n{}\n", shared, only_a2);
    let doc_b_v1 = format!("# Doc B\n\n{}\n\n{}\n", shared, only_b);

    // Save doc-a (v1, v2) and doc-b (v1) in scope_a, plus mirror in scope_b.
    let ra1 = cas
        .save_version(
            scope_a,
            "doc-a",
            &doc_a_v1,
            SaveOptions {
                created_at: Some("2026-01-01T00:00:00Z".into()),
                author: Some("alice".into()),
                message: Some("a v1".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    let ra2 = cas
        .save_version(
            scope_a,
            "doc-a",
            &doc_a_v2,
            SaveOptions {
                created_at: Some("2026-01-05T00:00:00Z".into()),
                author: Some("alice".into()),
                message: Some("a v2".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    // Restore v1 as v3 so we also verify pruning v1 when v3.restored_from = 1.
    let ra3 = cas
        .restore(
            scope_a,
            "doc-a",
            1,
            SaveOptions {
                created_at: Some("2026-01-10T00:00:00Z".into()),
                author: Some("bob".into()),
                message: Some("restore v1".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(ra3.version, 3);
    assert_eq!(ra3.restored_from, Some(1));

    // Save v4 with only_a2 so only_a1 is referenced by v1 & v3.
    let _ra4 = cas
        .save_version(
            scope_a,
            "doc-a",
            &doc_a_v2,
            SaveOptions {
                created_at: Some("2026-01-15T00:00:00Z".into()),
                author: Some("bob".into()),
                message: Some("a v4".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();

    let _rb1 = cas
        .save_version(scope_a, "doc-b", &doc_b_v1, SaveOptions::default())
        .await
        .unwrap();

    // Populate scope_b with identical content to prove strict scope isolation.
    cas.save_version(scope_b, "doc-a", &doc_a_v1, SaveOptions::default())
        .await
        .unwrap();

    let shared_hash = ra1
        .manifest
        .entries
        .iter()
        .find_map(|e| match e {
            ManifestEntry::Chunk { hash, .. } => Some(hash.clone()),
            _ => None,
        })
        .unwrap();
    let only_a1_hash = ra1
        .manifest
        .entries
        .iter()
        .filter_map(|e| match e {
            ManifestEntry::Chunk { hash, .. } => Some(hash.clone()),
            _ => None,
        })
        .nth(1)
        .unwrap();
    let only_a2_hash = ra2
        .manifest
        .entries
        .iter()
        .filter_map(|e| match e {
            ManifestEntry::Chunk { hash, .. } => Some(hash.clone()),
            _ => None,
        })
        .nth(1)
        .unwrap();

    // 1. Prune dry_run has zero side effects.
    let dry_prune = cas
        .prune_document(
            scope_a,
            "doc-a",
            &PrunePolicy {
                retain_latest_n: Some(1),
                retain_after: Some("2026-01-10T00:00:00Z".into()),
                dry_run: true,
            },
        )
        .await
        .unwrap();
    assert!(dry_prune.dry_run);
    assert_eq!(dry_prune.pruned_versions, 2); // v1, v2 would be pruned; union keeps v3 & v4
    assert_eq!(dry_prune.retained_versions, 2);
    assert_eq!(cas.list_versions(scope_a, "doc-a").await.unwrap().len(), 4);

    // 2. Real prune with union semantics (retain_latest_n=1 OR retain_after=2026-01-10 -> keeps v3, v4).
    let real_prune = cas
        .prune_document(
            scope_a,
            "doc-a",
            &PrunePolicy {
                retain_latest_n: Some(1),
                retain_after: Some("2026-01-10T00:00:00Z".into()),
                dry_run: false,
            },
        )
        .await
        .unwrap();
    assert!(!real_prune.dry_run);
    assert_eq!(real_prune.pruned_versions, 2);
    assert_eq!(real_prune.retained_versions, 2);
    let remaining: Vec<u64> = cas
        .list_versions(scope_a, "doc-a")
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.version)
        .collect();
    assert_eq!(remaining, vec![3, 4]);
    // Pruned document with v3.restored_from = 1 (< min_retained = 3) MUST pass full verify!
    cas.verify_scope(scope_a).await.unwrap();

    // 3. Prune keep-latest guardrail: retain_latest_n=0 and future retain_after still keep v4!
    let floor_prune = cas
        .prune_document(
            scope_a,
            "doc-a",
            &PrunePolicy {
                retain_latest_n: Some(0),
                retain_after: Some("2099-01-01T00:00:00Z".into()),
                dry_run: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(floor_prune.pruned_versions, 1); // prunes v3, keeps v4!
    assert_eq!(floor_prune.retained_versions, 1);
    let remaining2: Vec<u64> = cas
        .list_versions(scope_a, "doc-a")
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.version)
        .collect();
    assert_eq!(remaining2, vec![4]);
    cas.verify_scope(scope_a).await.unwrap();

    // Now only_a1 is unreferenced in scope_a (v1 and v3 are pruned), while shared & only_a2 & only_b are live!
    // 4. GC dry_run reports exact reclaimable chunk with ZERO side effects.
    let dry_gc = cas
        .gc(
            scope_a,
            GcOptions {
                dry_run: true,
                min_age: Duration::ZERO,
            },
        )
        .await
        .unwrap();
    assert!(dry_gc.dry_run);
    assert_eq!(dry_gc.scanned_manifests, 2); // doc-a v4 + doc-b v1
    assert_eq!(dry_gc.reachable_chunks, 3); // shared, only_a2, only_b
    assert_eq!(dry_gc.reclaimed_chunks, 1); // only_a1
    assert!(dry_gc.reclaimed_bytes > 0);
    assert!(store.has_chunk(scope_a, &only_a1_hash).await.unwrap());

    // 5. Real GC reclaims only_a1 while preserving shared, only_a2, only_b, AND scope_b!
    let real_gc = cas
        .gc(
            scope_a,
            GcOptions {
                dry_run: false,
                min_age: Duration::ZERO,
            },
        )
        .await
        .unwrap();
    assert!(!real_gc.dry_run);
    assert_eq!(real_gc.reclaimed_chunks, 1);
    assert_eq!(real_gc.reclaimed_bytes, dry_gc.reclaimed_bytes);
    assert!(!store.has_chunk(scope_a, &only_a1_hash).await.unwrap());
    assert!(store.has_chunk(scope_a, &shared_hash).await.unwrap());
    assert!(store.has_chunk(scope_a, &only_a2_hash).await.unwrap());
    // scope_b still has its own copy of only_a1_hash untouched!
    assert!(store.has_chunk(scope_b, &only_a1_hash).await.unwrap());

    // 6. Delete doc-a; shared chunk MUST survive because doc-b still references it!
    let del = cas.delete_document(scope_a, "doc-a").await.unwrap();
    assert_eq!(del.deleted_versions, 1);
    assert!(matches!(
        cas.delete_document(scope_a, "doc-a").await,
        Err(StoreError::DocumentNotFound { .. })
    ));

    let gc_after_del = cas
        .gc(
            scope_a,
            GcOptions {
                dry_run: false,
                min_age: Duration::ZERO,
            },
        )
        .await
        .unwrap();
    assert_eq!(gc_after_del.scanned_manifests, 1); // doc-b v1
    assert_eq!(gc_after_del.reachable_chunks, 2); // shared, only_b
    assert_eq!(gc_after_del.reclaimed_chunks, 1); // only_a2
    assert!(!store.has_chunk(scope_a, &only_a2_hash).await.unwrap());
    assert!(store.has_chunk(scope_a, &shared_hash).await.unwrap());
    assert_eq!(cas.get_latest(scope_a, "doc-b").await.unwrap().text, doc_b_v1);
    cas.verify_scope(scope_a).await.unwrap();

    // 7. Grace period (`min_age`) protects newly written concurrent chunks while sweeping old orphans!
    let old_orphan_bytes = long_block("orphan-old").into_bytes();
    let old_orphan_hash = hash_bytes(HashAlg::Sha256, &old_orphan_bytes);
    store
        .put_chunks(
            scope_a,
            &[ChunkPayload {
                hash: old_orphan_hash.clone(),
                bytes: old_orphan_bytes.clone(),
            }],
        )
        .await
        .unwrap();

    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(160)))
        .await
        .unwrap();

    // Simulate a concurrent writer whose chunk landed right before GC starts (no manifest yet).
    let fresh_inflight_bytes = long_block("inflight-fresh").into_bytes();
    let fresh_inflight_hash = hash_bytes(HashAlg::Sha256, &fresh_inflight_bytes);
    store
        .put_chunks(
            scope_a,
            &[ChunkPayload {
                hash: fresh_inflight_hash.clone(),
                bytes: fresh_inflight_bytes.clone(),
            }],
        )
        .await
        .unwrap();

    let gc_grace = cas
        .gc(
            scope_a,
            GcOptions {
                dry_run: false,
                min_age: Duration::from_millis(80),
            },
        )
        .await
        .unwrap();
    assert_eq!(gc_grace.reclaimed_chunks, 1);
    assert_eq!(gc_grace.reclaimed_bytes, old_orphan_bytes.len() as u64);
    assert!(!store.has_chunk(scope_a, &old_orphan_hash).await.unwrap());
    assert!(
        store.has_chunk(scope_a, &fresh_inflight_hash).await.unwrap(),
        "concurrent in-flight chunk within min_age must not be reclaimed"
    );

    // 8. Canonical `ManifestEntry::Tree` nodes and their child chunks are marked reachable by GC.
    let leaf_bytes = long_block("tree-leaf").into_bytes();
    let leaf_hash = hash_bytes(HashAlg::Sha256, &leaf_bytes);
    let tree_json = format!(
        r#"{{"depth":1,"entries":[{{"type":"chunk","hash":"{}","size":{}}}]}}"#,
        leaf_hash,
        leaf_bytes.len()
    );
    let tree_bytes = tree_json.into_bytes();
    let tree_hash = hash_bytes(HashAlg::Sha256, &tree_bytes);
    store
        .put_chunks(
            scope_a,
            &[
                ChunkPayload {
                    hash: leaf_hash.clone(),
                    bytes: leaf_bytes.clone(),
                },
                ChunkPayload {
                    hash: tree_hash.clone(),
                    bytes: tree_bytes.clone(),
                },
            ],
        )
        .await
        .unwrap();
    let tree_manifest = Manifest {
        schema: SCHEMA_VERSION,
        hash_alg: HashAlg::Sha256,
        scope_id: scope_a.to_string(),
        doc_id: "future-tree-doc".to_string(),
        version: 1,
        parent_version: None,
        restored_from: None,
        created_at: "2026-01-20T00:00:00Z".to_string(),
        author: None,
        message: Some("synthetic tree entry".to_string()),
        total_bytes: leaf_bytes.len() as u64,
        content_hash: leaf_hash.clone(),
        entries: vec![ManifestEntry::Tree {
            hash: tree_hash.clone(),
            size: leaf_bytes.len() as u64,
            depth: Some(1),
        }],
    };
    store.put_manifest_exact(&tree_manifest).await.unwrap();

    // Sweep with min_age=0: fresh_inflight_hash gets reclaimed, while tree_hash AND leaf_hash survive!
    let gc_tree = cas
        .gc(
            scope_a,
            GcOptions {
                dry_run: false,
                min_age: Duration::ZERO,
            },
        )
        .await
        .unwrap();
    assert_eq!(gc_tree.reclaimed_chunks, 1);
    assert!(!store.has_chunk(scope_a, &fresh_inflight_hash).await.unwrap());
    assert!(store.has_chunk(scope_a, &tree_hash).await.unwrap());
    assert!(store.has_chunk(scope_a, &leaf_hash).await.unwrap());

    // 9. delete_scope wipes scope_a completely without touching scope_b!
    let del_scope = cas.delete_scope(scope_a).await.unwrap();
    assert_eq!(del_scope.deleted_documents, 2); // doc-b + future-tree-doc
    assert_eq!(del_scope.deleted_versions, 2);
    assert_eq!(del_scope.deleted_chunks, 4); // shared, only_b, tree_hash, leaf_hash
    assert!(cas.list_documents(scope_a).await.unwrap().is_empty());
    assert_eq!(store.chunk_stats(scope_a).await.unwrap().unique_chunks, 0);

    // scope_b is completely intact and passes verify!
    assert_eq!(cas.list_documents(scope_b).await.unwrap().len(), 1);
    cas.verify_scope(scope_b).await.unwrap();

    // Deleting an already-empty scope is idempotent.
    let del_empty = cas.delete_scope(scope_a).await.unwrap();
    assert_eq!(del_empty.deleted_documents, 0);
    assert_eq!(del_empty.deleted_chunks, 0);
}

#[tokio::test]
async fn lifecycle_and_gc_memory_backend() {
    run_lifecycle_and_gc_contract(InMemoryStore::new()).await;
}

#[tokio::test]
async fn lifecycle_and_gc_fs_backend() {
    let dir = TempDir::new().unwrap();
    let store = FsStore::open(dir.path().join("fs")).unwrap();
    run_lifecycle_and_gc_contract(store).await;
}

#[tokio::test]
async fn lifecycle_and_gc_sqlite_backend() {
    let dir = TempDir::new().unwrap();
    let store = SqliteStore::open(dir.path().join("cas.db")).unwrap();
    run_lifecycle_and_gc_contract(store).await;
}

#[tokio::test]
async fn lifecycle_and_gc_mixed_sqlite_manifests_and_fs_chunks() {
    let dir = TempDir::new().unwrap();
    let m_store = SqliteStore::open(dir.path().join("manifests.db")).unwrap();
    let c_store = FsStore::open(dir.path().join("chunks-fs")).unwrap();
    let cas = TextCas::new(m_store, c_store.clone());

    let shared = long_block("mixed-shared");
    let exclusive = long_block("mixed-exclusive");
    let other = long_block("mixed-other");
    cas.save_version(
        "mixed",
        "doc1",
        &format!("{}\n\n{}\n", shared, exclusive),
        SaveOptions::default(),
    )
    .await
    .unwrap();
    cas.save_version(
        "mixed",
        "doc2",
        &format!("{}\n\n{}\n", shared, other),
        SaveOptions::default(),
    )
    .await
    .unwrap();

    cas.delete_document("mixed", "doc1").await.unwrap();
    let gc = cas
        .gc(
            "mixed",
            GcOptions {
                dry_run: false,
                min_age: Duration::ZERO,
            },
        )
        .await
        .unwrap();
    assert_eq!(gc.scanned_manifests, 1);
    assert_eq!(gc.reachable_chunks, 2);
    assert_eq!(gc.reclaimed_chunks, 1);
    cas.verify_scope("mixed").await.unwrap();
}

#[tokio::test]
async fn portable_ndjson_cross_backend_migration_and_tamper_rejection() {
    let dir = TempDir::new().unwrap();
    let sqlite_src = SqliteStore::open(dir.path().join("src.db")).unwrap();
    let fs_mid = FsStore::open(dir.path().join("mid-fs")).unwrap();
    let mem_mid = InMemoryStore::new();
    let sqlite_dst = SqliteStore::open(dir.path().join("dst.db")).unwrap();

    let cas_src = TextCas::new(sqlite_src.clone(), sqlite_src.clone());
    let cas_fs = TextCas::new(fs_mid.clone(), fs_mid.clone());
    let cas_mem = TextCas::new(mem_mid.clone(), mem_mid.clone());
    let cas_dst = TextCas::new(sqlite_dst.clone(), sqlite_dst.clone());

    let scope = "migrate/prod";
    let shared = long_block("migrate-shared");
    let text1 = format!("# 文档一 🌏\n\n{}\n\n{}\n", shared, long_block("d1-v1"));
    let text2 = format!("# 文档一 🌏\n\n{}\n\n{}\n", shared, long_block("d1-v2"));
    let text3 = format!("# 文档一 🌏\n\n{}\n\n{}\n", shared, long_block("d1-v3"));
    let doc2_text = format!("# 文档二\n\n{}\n\n<<3324b119791196463aed7b77e50426cb>>\n", shared);

    cas_src
        .save_version(
            scope,
            "charter.md",
            &text1,
            SaveOptions {
                author: Some("alice".into()),
                message: Some("v1".into()),
                created_at: Some("2026-01-01T00:00:00Z".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    cas_src
        .save_version(
            scope,
            "charter.md",
            &text2,
            SaveOptions {
                author: Some("bob".into()),
                message: Some("v2".into()),
                created_at: Some("2026-01-02T00:00:00Z".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    cas_src
        .restore(
            scope,
            "charter.md",
            1,
            SaveOptions {
                author: Some("alice".into()),
                message: Some("rollback to v1".into()),
                created_at: Some("2026-01-03T00:00:00Z".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    cas_src
        .save_version(
            scope,
            "charter.md",
            &text3,
            SaveOptions {
                author: Some("carol".into()),
                message: Some("v4".into()),
                created_at: Some("2026-01-04T00:00:00Z".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    cas_src
        .save_version(scope, "notes.md", &doc2_text, SaveOptions::default())
        .await
        .unwrap();

    // Prune charter.md to latest 2 versions (v3 with restored_from=1, v4) so export/import
    // must preserve non-1 starting version numbers losslessly!
    cas_src
        .prune_document(
            scope,
            "charter.md",
            &PrunePolicy {
                retain_latest_n: Some(2),
                retain_after: None,
                dry_run: false,
            },
        )
        .await
        .unwrap();
    cas_src.verify_scope(scope).await.unwrap();

    // 1. Export SQLite -> NDJSON -> Import FS -> full verify
    let mut buf1 = Vec::new();
    let exp1 = cas_src
        .export_ndjson(scope, ExportOptions::default(), &mut buf1)
        .await
        .unwrap();
    assert_eq!(exp1.documents, 2);
    assert_eq!(exp1.manifests, 3); // charter v3, v4 + notes v1
    assert!(exp1.chunks >= 3);

    let imp1 = cas_fs
        .import_ndjson(ImportOptions::default(), Cursor::new(&buf1))
        .await
        .unwrap();
    assert_eq!(imp1.source_scope_id, scope);
    assert_eq!(imp1.target_scope_id, scope);
    assert_eq!(imp1.documents_imported, 2);
    assert_eq!(imp1.manifests_inserted, 3);
    assert_eq!(imp1.manifests_skipped, 0);
    assert_eq!(imp1.chunks_written, exp1.chunks);
    cas_fs.verify_scope(scope).await.unwrap();

    // Check exact version preservation & content equality on FS.
    assert_eq!(
        cas_fs.get_version(scope, "charter.md", 3).await.unwrap().text,
        text1
    );
    assert_eq!(
        cas_fs.get_version(scope, "charter.md", 4).await.unwrap().text,
        text3
    );
    assert_eq!(
        cas_fs.get_latest(scope, "notes.md").await.unwrap().text,
        doc2_text
    );
    let m3 = cas_fs.get_manifest(scope, "charter.md", 3).await.unwrap();
    assert_eq!(m3.restored_from, Some(1));
    assert_eq!(m3.parent_version, Some(2));

    // Re-importing the exact same archive into FS is 100% idempotent!
    let imp_repeat = cas_fs
        .import_ndjson(ImportOptions::default(), Cursor::new(&buf1))
        .await
        .unwrap();
    assert_eq!(imp_repeat.manifests_inserted, 0);
    assert_eq!(imp_repeat.manifests_skipped, 3);
    assert_eq!(imp_repeat.chunks_written, 0);
    assert_eq!(imp_repeat.chunks_reused, exp1.chunks);

    // 2. Export FS -> NDJSON -> Import InMemory with --target-scope -> full verify
    let mut buf2 = Vec::new();
    let _exp2 = cas_fs
        .export_ndjson(scope, ExportOptions::default(), &mut buf2)
        .await
        .unwrap();
    let imp2 = cas_mem
        .import_ndjson(
            ImportOptions {
                target_scope: Some("migrate/staging".into()),
            },
            Cursor::new(&buf2),
        )
        .await
        .unwrap();
    assert_eq!(imp2.source_scope_id, scope);
    assert_eq!(imp2.target_scope_id, "migrate/staging");
    cas_mem.verify_scope("migrate/staging").await.unwrap();

    // 3. Single-doc export from InMemory -> Import into fresh SQLite -> full verify
    let mut buf3 = Vec::new();
    let exp3 = cas_mem
        .export_ndjson(
            "migrate/staging",
            ExportOptions {
                doc_id: Some("charter.md".into()),
            },
            &mut buf3,
        )
        .await
        .unwrap();
    assert_eq!(exp3.documents, 1);
    assert_eq!(exp3.manifests, 2);

    let imp3 = cas_dst
        .import_ndjson(ImportOptions::default(), Cursor::new(&buf3))
        .await
        .unwrap();
    assert_eq!(imp3.documents_imported, 1);
    assert_eq!(imp3.manifests_inserted, 2);
    cas_dst.verify_scope("migrate/staging").await.unwrap();
    assert_eq!(
        cas_dst
            .get_version("migrate/staging", "charter.md", 4)
            .await
            .unwrap()
            .text,
        text3
    );

    // 4. Tamper detection: corrupting a chunk, truncating footer, or conflicting target fails with Integrity error!
    let ndjson_str = String::from_utf8(buf1.clone()).unwrap();
    // 4a. Truncate footer
    let without_footer: String = ndjson_str
        .lines()
        .take(ndjson_str.lines().count() - 1)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let fresh_mem = InMemoryStore::new();
    let fresh_cas = TextCas::new(fresh_mem.clone(), fresh_mem.clone());
    assert!(matches!(
        fresh_cas
            .import_ndjson(ImportOptions::default(), Cursor::new(without_footer.as_bytes()))
            .await,
        Err(StoreError::Integrity(_))
    ));
    assert!(fresh_cas.list_documents(scope).await.unwrap().is_empty());

    // 4b. Tamper a single character inside a chunk payload
    let tampered = ndjson_str.replacen("migrate-shared", "migrate-TAMPER", 1);
    assert!(fresh_cas
        .import_ndjson(ImportOptions::default(), Cursor::new(tampered.as_bytes()))
        .await
        .is_err());
    assert!(fresh_cas.list_documents(scope).await.unwrap().is_empty());

    // 4c. Target conflict: existing doc has different content at v1 -> import fails cleanly with zero writes
    let conflict_mem = InMemoryStore::new();
    let conflict_cas = TextCas::new(conflict_mem.clone(), conflict_mem.clone());
    conflict_cas
        .save_version(scope, "notes.md", "completely different v1", SaveOptions::default())
        .await
        .unwrap();
    assert!(matches!(
        conflict_cas
            .import_ndjson(ImportOptions::default(), Cursor::new(&buf1))
            .await,
        Err(StoreError::Integrity(_))
    ));
    // charter.md must NOT have been partially inserted when notes.md conflicted!
    assert!(conflict_cas
        .list_versions(scope, "charter.md")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn concurrent_writes_under_gc_with_grace_period_never_lose_chunks() {
    let dir = TempDir::new().unwrap();
    let store = SqliteStore::open(dir.path().join("concurrent-gc.db")).unwrap();
    let cas = TextCas::new(store.clone(), store.clone());
    let scope = "concurrent/gc";

    // Seed an initial doc and delete it so GC has real work to do.
    cas.save_version(scope, "seed", &long_block("seed-orphan"), SaveOptions::default())
        .await
        .unwrap();
    cas.delete_document(scope, "seed").await.unwrap();

    let mut handles = Vec::new();
    for i in 0..8usize {
        let c = cas.clone();
        handles.push(tokio::spawn(async move {
            for v in 0..5usize {
                let text = format!("# Worker {} Rev {}\n\n{}\n", i, v, long_block(&format!("w{}-r{}", i, v)));
                c.save_version(scope, &format!("doc-{}", i), &text, SaveOptions::default())
                    .await
                    .unwrap();
            }
        }));
    }

    // Run GC concurrently with a 60s grace period — must never delete any in-flight chunk!
    let gc_cas = cas.clone();
    let gc_handle = tokio::spawn(async move {
        for _ in 0..10 {
            let _ = gc_cas
                .gc(
                    scope,
                    GcOptions {
                        dry_run: false,
                        min_age: Duration::from_secs(60),
                    },
                )
                .await
                .unwrap();
            tokio::task::yield_now().await;
        }
    });

    for h in handles {
        h.await.unwrap();
    }
    gc_handle.await.unwrap();

    let reports = cas.verify_scope(scope).await.unwrap();
    assert_eq!(reports.len(), 40);
    // Sanity check ChunkHash import usage
    let _empty: Option<ChunkHash> = None;
}

#[tokio::test]
async fn fastcdc_tree_documents_survive_gc_and_cross_backend_ndjson_migration() {
    let dir = TempDir::new().unwrap();
    let sqlite = SqliteStore::open(dir.path().join("tree-src.db")).unwrap();
    let fs = FsStore::open(dir.path().join("tree-dst-fs")).unwrap();

    let cfg = textcas_core::ChunkConfig {
        max_chunk_bytes: Some(1024),
        ..Default::default()
    };
    let cas_src = TextCas::new(sqlite.clone(), sqlite.clone()).with_chunk_config(cfg);
    let cas_dst = TextCas::new(fs.clone(), fs.clone()).with_chunk_config(cfg);

    use std::fmt::Write as _;
    let mut big_live = String::new();
    let mut big_temp = String::new();
    for i in 0..120 {
        let _ = writeln!(big_live, "live-segment-{:04}-{}", i, "大文本递归树块内容。".repeat(4));
        let _ = writeln!(big_temp, "temp-segment-{:04}-{}", i, "待删除临时树文档。".repeat(4));
    }

    let live_res = cas_src
        .save_version("tree-scope", "live-tree.md", &big_live, SaveOptions::default())
        .await
        .unwrap();
    assert!(
        live_res.manifest.entries.iter().any(ManifestEntry::is_tree),
        "expected FastCDC tree entry"
    );
    cas_src
        .save_version("tree-scope", "temp-tree.md", &big_temp, SaveOptions::default())
        .await
        .unwrap();

    // Delete temp-tree.md and run GC: all tree & leaf chunks of temp-tree.md are reclaimed,
    // while every tree node and leaf chunk of live-tree.md stays intact!
    cas_src
        .delete_document("tree-scope", "temp-tree.md")
        .await
        .unwrap();
    let gc = cas_src
        .gc(
            "tree-scope",
            GcOptions {
                dry_run: false,
                min_age: Duration::ZERO,
            },
        )
        .await
        .unwrap();
    assert_eq!(gc.scanned_manifests, 1);
    assert!(gc.reachable_chunks > 1);
    assert!(gc.reclaimed_chunks > 1);
    cas_src.verify_scope("tree-scope").await.unwrap();
    assert_eq!(
        cas_src
            .get_latest("tree-scope", "live-tree.md")
            .await
            .unwrap()
            .text,
        big_live
    );

    // Export FastCDC tree document from SQLite -> NDJSON -> Import into FS -> full verify!
    let mut archive = Vec::new();
    let exp = cas_src
        .export_ndjson("tree-scope", ExportOptions::default(), &mut archive)
        .await
        .unwrap();
    assert_eq!(exp.documents, 1);
    assert_eq!(exp.chunks, gc.reachable_chunks);

    let imp = cas_dst
        .import_ndjson(ImportOptions::default(), Cursor::new(&archive))
        .await
        .unwrap();
    assert_eq!(imp.manifests_inserted, 1);
    assert_eq!(imp.chunks_written, exp.chunks);
    cas_dst.verify_scope("tree-scope").await.unwrap();
    assert_eq!(
        cas_dst
            .get_latest("tree-scope", "live-tree.md")
            .await
            .unwrap()
            .text,
        big_live
    );
}

#[tokio::test]
async fn safe_rust_defaults_are_dry_run_and_grace_period() {
    let gc_def = GcOptions::default();
    assert!(gc_def.dry_run);
    assert_eq!(gc_def.min_age, DEFAULT_GC_MIN_AGE);
    assert!(gc_def.min_age >= Duration::from_secs(60));

    let prune_def = PrunePolicy::default();
    assert!(prune_def.dry_run);

    let del_def = DeleteOptions::default();
    assert!(del_def.dry_run);

    let mem = InMemoryStore::new();
    let cas = TextCas::new(mem.clone(), mem.clone());
    let scope = "defaults-scope";
    cas.save_version(scope, "doc", &long_block("safe-default"), SaveOptions::default())
        .await
        .unwrap();

    // Default delete_document_with_options & delete_scope_with_options preview without deleting.
    let del_doc_preview = cas
        .delete_document_with_options(scope, "doc", DeleteOptions::default())
        .await
        .unwrap();
    assert!(del_doc_preview.dry_run);
    assert_eq!(del_doc_preview.deleted_versions, 1);
    assert_eq!(cas.list_documents(scope).await.unwrap().len(), 1);

    let del_scope_preview = cas
        .delete_scope_with_options(scope, DeleteOptions::default())
        .await
        .unwrap();
    assert!(del_scope_preview.dry_run);
    assert_eq!(del_scope_preview.deleted_documents, 1);
    assert_eq!(cas.list_documents(scope).await.unwrap().len(), 1);
    cas.verify_scope(scope).await.unwrap();
}

#[tokio::test]
async fn missing_or_corrupt_tree_root_aborts_gc_with_zero_deletions() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("tree-fail-closed.db");
    let store = SqliteStore::open(&db_path).unwrap();
    let cfg = ChunkConfig {
        max_chunk_bytes: Some(1024),
        ..Default::default()
    };
    let cas = TextCas::new(store.clone(), store.clone()).with_chunk_config(cfg);

    use std::fmt::Write as _;
    let mut big_text = String::new();
    for i in 0..120 {
        let _ = writeln!(big_text, "tree-guard-{:04}-{}", i, "树根防误删回归测试。".repeat(4));
    }

    let saved = cas
        .save_version("tree-safe", "big.md", &big_text, SaveOptions::default())
        .await
        .unwrap();
    let root_hash = saved
        .manifest
        .entries
        .iter()
        .find_map(|e| match e {
            ManifestEntry::Tree { hash, .. } => Some(hash.clone()),
            _ => None,
        })
        .expect("expected tree root");

    // Also add an unrelated orphan chunk to prove GC deletes ZERO chunks when tree marking fails.
    let orphan_bytes = long_block("unrelated-orphan").into_bytes();
    let orphan_hash = hash_bytes(HashAlg::Sha256, &orphan_bytes);
    store
        .put_chunks(
            "tree-safe",
            &[ChunkPayload {
                hash: orphan_hash.clone(),
                bytes: orphan_bytes,
            }],
        )
        .await
        .unwrap();

    let stats_before = store.chunk_stats("tree-safe").await.unwrap();
    assert!(stats_before.unique_chunks > 5);

    // Temporarily remove the tree root directly from SQLite.
    let saved_root_row: (i64, Vec<u8>, String) = {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let row: (i64, Vec<u8>, String) = conn
            .query_row(
                "SELECT size, data, created_at FROM chunks WHERE scope_id = 'tree-safe' AND hash = ?1",
                [root_hash.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        conn.execute(
            "DELETE FROM chunks WHERE scope_id = 'tree-safe' AND hash = ?1",
            [root_hash.as_str()],
        )
        .unwrap();
        row
    };

    // GC MUST fail with MissingChunk and delete ZERO child/orphan chunks!
    let err = cas
        .gc(
            "tree-safe",
            GcOptions {
                dry_run: false,
                min_age: Duration::ZERO,
            },
        )
        .await
        .expect_err("GC must fail when tree root is missing");
    assert!(
        matches!(err, StoreError::Core(CoreError::MissingChunk { .. })),
        "expected MissingChunk, got {:?}",
        err
    );
    let stats_after_missing = store.chunk_stats("tree-safe").await.unwrap();
    assert_eq!(
        stats_after_missing.unique_chunks,
        stats_before.unique_chunks - 1,
        "GC must not delete any child chunks when tree root is missing"
    );

    // Also test corrupted tree root payload -> GC fails with integrity/core error and deletes ZERO chunks!
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO chunks (scope_id, hash, size, data, created_at) VALUES ('tree-safe', ?1, 7, ?2, ?3)",
            rusqlite::params![root_hash.as_str(), b"corrupt".as_slice(), &saved_root_row.2],
        )
        .unwrap();
    }
    assert!(
        cas.gc(
            "tree-safe",
            GcOptions {
                dry_run: false,
                min_age: Duration::ZERO,
            },
        )
        .await
        .is_err()
    );
    let stats_after_corrupt = store.chunk_stats("tree-safe").await.unwrap();
    assert_eq!(stats_after_corrupt.unique_chunks, stats_before.unique_chunks);

    // Restore original tree root -> document reconstructs and verifies 100%!
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE chunks SET size = ?1, data = ?2 WHERE scope_id = 'tree-safe' AND hash = ?3",
            rusqlite::params![saved_root_row.0, &saved_root_row.1, root_hash.as_str()],
        )
        .unwrap();
    }
    cas.verify_scope("tree-safe").await.unwrap();
    assert_eq!(
        cas.get_latest("tree-safe", "big.md").await.unwrap().text,
        big_text
    );
}

#[tokio::test]
async fn concurrent_old_orphan_reuse_vs_zero_min_age_gc_never_loses_chunks() {
    let dir = TempDir::new().unwrap();
    let sqlite_path = dir.path().join("race-reuse.db");
    let fs_root = dir.path().join("race-reuse-fs");

    // Exercise SQLite (two independent connections) and FS (two independent handles) plus Memory.
    let s1 = SqliteStore::open(&sqlite_path).unwrap();
    let s2 = SqliteStore::open(&sqlite_path).unwrap();
    exercise_orphan_reuse_race(TextCas::new(s1.clone(), s1), TextCas::new(s2.clone(), s2)).await;

    let f1 = FsStore::open(&fs_root).unwrap();
    let f2 = FsStore::open(&fs_root).unwrap();
    exercise_orphan_reuse_race(TextCas::new(f1.clone(), f1), TextCas::new(f2.clone(), f2)).await;

    let m = InMemoryStore::new();
    exercise_orphan_reuse_race(TextCas::new(m.clone(), m.clone()), TextCas::new(m.clone(), m)).await;
}

async fn exercise_orphan_reuse_race<M, C>(cas_gc: TextCas<M, C>, cas_writer: TextCas<M, C>)
where
    M: ManifestStore + ManifestMaintenance + Clone + 'static,
    C: ChunkStore + ChunkMaintenance + Clone + 'static,
{
    let scope = "race-reuse-scope";
    for round in 0..8usize {
        let reused_body = format!(
            "# Reused {}\n\n{}\n",
            round,
            long_block(&format!("orphan-reuse-{}", round))
        );
        // Create and delete a doc so its chunk becomes an unreferenced orphan.
        cas_writer
            .save_version(scope, &format!("seed-{}", round), &reused_body, SaveOptions::default())
            .await
            .unwrap();
        cas_writer
            .delete_document(scope, &format!("seed-{}", round))
            .await
            .unwrap();

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);
        let gc_handle = {
            let c = cas_gc.clone();
            tokio::spawn(async move {
                b1.wait().await;
                c.gc(
                    scope,
                    GcOptions {
                        dry_run: false,
                        min_age: Duration::ZERO,
                    },
                )
                .await
                .unwrap()
            })
        };
        let writer_handle = {
            let c = cas_writer.clone();
            let doc = format!("reused-{}", round);
            let body = reused_body.clone();
            tokio::spawn(async move {
                b2.wait().await;
                c.save_version(scope, &doc, &body, SaveOptions::default())
                    .await
                    .unwrap()
            })
        };

        let _ = gc_handle.await.unwrap();
        let _ = writer_handle.await.unwrap();

        // The newly committed doc reusing the old orphan MUST ALWAYS pass verify!
        cas_writer.verify_scope(scope).await.unwrap();
        assert_eq!(
            cas_writer
                .get_latest(scope, &format!("reused-{}", round))
                .await
                .unwrap()
                .text,
            reused_body
        );
    }
}

/// Deterministic regression for split-backend (SQLite manifests + FS chunks) GC:
/// injects a concurrent save reusing an old orphan chunk RIGHT BEFORE `delete_chunks` executes
/// (after the secondary manifest re-check) at `min_age == 0`, proving the reused chunk is NEVER
/// deleted and the new document passes full `verify_scope`.
#[tokio::test]
async fn split_backend_sqlite_manifests_fs_chunks_hook_before_delete_preserves_reused_chunk() {
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use textcas_store::{ChunkStoreStats, StoredChunkMeta};

    #[derive(Clone)]
    struct HookedFsChunkStore {
        inner: FsStore,
        writer_cas: TextCas<SqliteStore, FsStore>,
        scope: String,
        reused_body: String,
        fired: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ChunkStore for HookedFsChunkStore {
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
            self.inner.get_chunks(scope_id, hashes).await
        }
        async fn has_chunk(&self, scope_id: &str, hash: &ChunkHash) -> Result<bool, StoreError> {
            self.inner.has_chunk(scope_id, hash).await
        }
        async fn chunk_stats(&self, scope_id: &str) -> Result<ChunkStoreStats, StoreError> {
            self.inner.chunk_stats(scope_id).await
        }
    }

    #[async_trait]
    impl ChunkMaintenance for HookedFsChunkStore {
        async fn list_scope_chunks(
            &self,
            scope_id: &str,
        ) -> Result<Vec<StoredChunkMeta>, StoreError> {
            self.inner.list_scope_chunks(scope_id).await
        }
        async fn delete_chunks(
            &self,
            scope_id: &str,
            hashes: &[ChunkHash],
            created_before_unix: Option<(i64, u32)>,
        ) -> Result<(u64, u64), StoreError> {
            if !self.fired.swap(true, Ordering::SeqCst) {
                // Inject a save reusing the old orphan chunk AFTER secondary manifest check
                // and IMMEDIATELY BEFORE the chunk deletion runs!
                self.writer_cas
                    .save_version(
                        &self.scope,
                        "hook-reused.md",
                        &self.reused_body,
                        SaveOptions::default(),
                    )
                    .await
                    .unwrap();
                // Document is valid right before sweep runs.
                self.writer_cas.verify_scope(&self.scope).await.unwrap();
            }
            self.inner
                .delete_chunks(scope_id, hashes, created_before_unix)
                .await
        }
        async fn delete_scope_chunks(&self, scope_id: &str) -> Result<(u64, u64), StoreError> {
            self.inner.delete_scope_chunks(scope_id).await
        }
    }

    let dir = TempDir::new().unwrap();
    let sqlite = SqliteStore::open(dir.path().join("split-m.db")).unwrap();
    let fs = FsStore::open(dir.path().join("split-c")).unwrap();
    let writer_cas = TextCas::new(sqlite.clone(), fs.clone());

    let scope = "split-hook-scope";
    let reused_body = format!("# Hook Reused\n\n{}\n", long_block("split-old-orphan"));
    writer_cas
        .save_version(scope, "seed.md", &reused_body, SaveOptions::default())
        .await
        .unwrap();
    writer_cas.delete_document(scope, "seed.md").await.unwrap();

    // Sleep briefly so the orphan chunk is clearly older than gc_mark_start.
    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(50)))
        .await
        .unwrap();

    let fired = Arc::new(AtomicBool::new(false));
    let hooked = HookedFsChunkStore {
        inner: fs.clone(),
        writer_cas: writer_cas.clone(),
        scope: scope.to_string(),
        reused_body: reused_body.clone(),
        fired: Arc::clone(&fired),
    };
    let gc_cas = TextCas::new(sqlite.clone(), hooked);

    let report = gc_cas
        .gc(
            scope,
            GcOptions {
                dry_run: false,
                min_age: Duration::ZERO,
            },
        )
        .await
        .unwrap();
    assert!(fired.load(Ordering::SeqCst), "test hook must have fired");
    assert_eq!(
        report.reclaimed_chunks, 0,
        "chunk reused right before delete_chunks must NOT be reclaimed"
    );

    writer_cas.verify_scope(scope).await.unwrap();
    assert_eq!(
        writer_cas
            .get_latest(scope, "hook-reused.md")
            .await
            .unwrap()
            .text,
        reused_body
    );
}

#[derive(Clone)]
struct PauseBeforeManifestStore {
    inner: SqliteStore,
    gc_cas: TextCas<SqliteStore, FsStore>,
    scope: String,
    gc_report: Arc<std::sync::Mutex<Option<textcas_store::GcReport>>>,
    child_root: Option<std::path::PathBuf>,
}

impl PauseBeforeManifestStore {
    async fn run_gc(&self) -> Result<(), StoreError> {
        if let Some(root) = &self.child_root {
            // An independent process cannot see the parent's in-memory write pins.
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "split_save_survives_cross_process_gc_before_publication",
                    "--nocapture",
                ])
                .env("TEXTCAS_GC_CHILD_ROOT", root)
                .env("TEXTCAS_GC_CHILD_SCOPE", &self.scope)
                .output()?;
            assert!(result.status.success(), "{result:?}");
            let report = std::fs::read(root.join("report.json"))?;
            *self.gc_report.lock().unwrap() = Some(serde_json::from_slice(&report)?);
            return Ok(());
        }
        let report = self
            .gc_cas
            .gc(
                &self.scope,
                GcOptions {
                    dry_run: false,
                    min_age: Duration::ZERO,
                },
            )
            .await?;
        *self.gc_report.lock().unwrap() = Some(report);
        Ok(())
    }
}

async fn split_gc_child(root: std::ffi::OsString) {
    let root = std::path::PathBuf::from(root);
    let scope = std::env::var("TEXTCAS_GC_CHILD_SCOPE").unwrap();
    let manifests = SqliteStore::open(root.join("manifests.db")).unwrap();
    let chunks = FsStore::open(root.join("chunks")).unwrap();
    let cas = TextCas::new(manifests, chunks);
    let report = cas
        .gc(
            &scope,
            GcOptions {
                min_age: Duration::ZERO,
                dry_run: false,
            },
        )
        .await
        .unwrap();
    std::fs::write(root.join("report.json"), serde_json::to_vec(&report).unwrap()).unwrap();
}

#[async_trait::async_trait]
impl ManifestStore for PauseBeforeManifestStore {
    async fn append_manifest(
        &self,
        draft: textcas_store::ManifestDraft,
    ) -> Result<textcas_store::AppendResult, StoreError> {
        self.run_gc().await?;
        self.inner.append_manifest(draft).await
    }

    async fn get_manifest(
        &self,
        scope_id: &str,
        doc_id: &str,
        version: u64,
    ) -> Result<Option<textcas_core::Manifest>, StoreError> {
        self.inner.get_manifest(scope_id, doc_id, version).await
    }

    async fn get_latest_manifest(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Option<textcas_core::Manifest>, StoreError> {
        self.inner.get_latest_manifest(scope_id, doc_id).await
    }

    async fn list_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Vec<textcas_core::VersionSummary>, StoreError> {
        self.inner.list_manifests(scope_id, doc_id).await
    }

    async fn list_documents(
        &self,
        scope_id: &str,
    ) -> Result<Vec<textcas_store::DocumentSummary>, StoreError> {
        self.inner.list_documents(scope_id).await
    }
}

#[async_trait::async_trait]
impl ManifestMaintenance for PauseBeforeManifestStore {
    async fn delete_document_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<u64, StoreError> {
        self.inner.delete_document_manifests(scope_id, doc_id).await
    }

    async fn delete_scope_manifests(&self, scope_id: &str) -> Result<(u64, u64), StoreError> {
        self.inner.delete_scope_manifests(scope_id).await
    }

    async fn delete_manifest_versions(
        &self,
        scope_id: &str,
        doc_id: &str,
        versions: &[u64],
    ) -> Result<u64, StoreError> {
        self.inner
            .delete_manifest_versions(scope_id, doc_id, versions)
            .await
    }

    async fn list_scope_manifests(
        &self,
        scope_id: &str,
    ) -> Result<Vec<textcas_core::Manifest>, StoreError> {
        self.inner.list_scope_manifests(scope_id).await
    }

    async fn list_doc_manifests(
        &self,
        scope_id: &str,
        doc_id: &str,
    ) -> Result<Vec<textcas_core::Manifest>, StoreError> {
        self.inner.list_doc_manifests(scope_id, doc_id).await
    }

    async fn put_manifest_exact(
        &self,
        manifest: &textcas_core::Manifest,
    ) -> Result<textcas_store::ImportManifestOutcome, StoreError> {
        self.run_gc().await?;
        self.inner.put_manifest_exact(manifest).await
    }
}

/// Deterministic regression for split-backend (SQLite manifests + FS chunks):
/// writer reuses an old orphan chunk, pauses AFTER `put_chunks` and BEFORE `append_manifest`,
/// while another instance runs `gc(..., min_age = 0)` on the same scope and sees 0 manifests.
/// The reused chunk MUST NOT be reclaimed, and the saved document MUST pass `verify_scope`.
#[tokio::test]
async fn split_backend_save_reusing_old_orphan_paused_before_manifest_survives_zero_min_age_gc() {
    check_split_save(false).await;
}

#[tokio::test]
async fn split_save_survives_cross_process_gc_before_publication() {
    if let Some(root) = std::env::var_os("TEXTCAS_GC_CHILD_ROOT") {
        return split_gc_child(root).await;
    }
    check_split_save(true).await;
}

async fn check_split_save(separate_process: bool) {
    let dir = TempDir::new().unwrap();
    let sqlite = SqliteStore::open(dir.path().join("manifests.db")).unwrap();
    let fs = FsStore::open(dir.path().join("chunks")).unwrap();
    let plain_cas = TextCas::new(sqlite.clone(), fs.clone());

    let scope = if separate_process {
        "split-xproc-save"
    } else {
        "split-pause-save"
    };
    let body = "A".repeat(3600);
    plain_cas
        .save_version(scope, "seed.md", &body, SaveOptions::default())
        .await
        .unwrap();
    plain_cas.delete_document(scope, "seed.md").await.unwrap();

    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(50)))
        .await
        .unwrap();

    let gc_report = Arc::new(std::sync::Mutex::new(None));
    let hooked_m = PauseBeforeManifestStore {
        inner: sqlite.clone(),
        gc_cas: plain_cas.clone(),
        scope: scope.to_string(),
        gc_report: Arc::clone(&gc_report),
        child_root: separate_process.then(|| dir.path().to_path_buf()),
    };
    let writer_cas = TextCas::new(hooked_m, fs.clone());

    let saved = writer_cas
        .save_version(scope, "reused.md", &body, SaveOptions::default())
        .await
        .unwrap();
    assert_eq!(saved.chunks_reused, 1);

    let report = gc_report
        .lock()
        .unwrap()
        .clone()
        .expect("GC hook must have fired before append_manifest");
    assert_eq!(report.scanned_manifests, 0);
    assert_eq!(
        report.reclaimed_chunks, 0,
        "in-flight reused chunk must be protected from min_age=0 GC before manifest publish"
    );
    assert_eq!(report.reclaimed_bytes, 0);

    plain_cas.verify_scope(scope).await.unwrap();
    assert_eq!(
        plain_cas.get_latest(scope, "reused.md").await.unwrap().text,
        body
    );

    // Once the document is deleted and no write pin is active, min_age=0 GC reclaims the chunk.
    plain_cas.delete_document(scope, "reused.md").await.unwrap();
    let after = plain_cas
        .gc(
            scope,
            GcOptions {
                dry_run: false,
                min_age: Duration::ZERO,
            },
        )
        .await
        .unwrap();
    assert_eq!(after.reclaimed_chunks, 1);
    assert_eq!(after.reclaimed_bytes, 3600);
}

/// Deterministic regression for split-backend (SQLite manifests + FS chunks) NDJSON import:
/// importer writes a new chunk to FS, pauses BEFORE `put_manifest_exact` publishes the manifest
/// to SQLite, while another instance runs `gc(..., min_age = 0)` on the same scope and sees
/// 0 manifests. The imported chunk MUST NOT be reclaimed, and the scope MUST pass `verify_scope`.
#[tokio::test]
async fn split_backend_ndjson_import_paused_before_manifest_survives_zero_min_age_gc() {
    check_split_import(false).await;
}

#[tokio::test]
async fn split_import_survives_cross_process_gc_before_publication() {
    check_split_import(true).await;
}

async fn check_split_import(separate_process: bool) {
    let src_mem = InMemoryStore::new();
    let src_cas = TextCas::new(src_mem.clone(), src_mem);
    let scope = if separate_process {
        "split-xproc-import"
    } else {
        "split-pause-import"
    };
    let body = "B".repeat(3600);
    src_cas
        .save_version(scope, "imported.md", &body, SaveOptions::default())
        .await
        .unwrap();

    let mut archive_buf = Vec::new();
    src_cas
        .export_ndjson(scope, ExportOptions::default(), &mut archive_buf)
        .await
        .unwrap();

    let dir = TempDir::new().unwrap();
    let sqlite = SqliteStore::open(dir.path().join("manifests.db")).unwrap();
    let fs = FsStore::open(dir.path().join("chunks")).unwrap();
    let gc_cas = TextCas::new(sqlite.clone(), fs.clone());

    let gc_report = Arc::new(std::sync::Mutex::new(None));
    let hooked_m = PauseBeforeManifestStore {
        inner: sqlite.clone(),
        gc_cas: gc_cas.clone(),
        scope: scope.to_string(),
        gc_report: Arc::clone(&gc_report),
        child_root: separate_process.then(|| dir.path().to_path_buf()),
    };
    let import_cas = TextCas::new(hooked_m, fs.clone());

    let import_report = import_cas
        .import_ndjson(ImportOptions::default(), Cursor::new(&archive_buf))
        .await
        .unwrap();
    assert_eq!(import_report.chunks_written, 1);
    assert_eq!(import_report.manifests_inserted, 1);

    let report = gc_report
        .lock()
        .unwrap()
        .clone()
        .expect("GC hook must have fired before put_manifest_exact");
    assert_eq!(report.scanned_manifests, 0);
    assert_eq!(
        report.reclaimed_chunks, 0,
        "in-flight imported chunk must be protected from min_age=0 GC before manifest publish"
    );
    assert_eq!(report.reclaimed_bytes, 0);

    gc_cas.verify_scope(scope).await.unwrap();
    assert_eq!(
        gc_cas.get_latest(scope, "imported.md").await.unwrap().text,
        body
    );
}
