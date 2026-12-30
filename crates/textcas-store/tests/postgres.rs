#![cfg(feature = "postgres")]

use std::io::Cursor;
use std::time::Duration;

use tempfile::TempDir;
use textcas_core::{chunk_text, hash_bytes, ChunkConfig, ChunkPayload, HashAlg};
use textcas_store::{
    ChunkStore, ExportOptions, FsStore, GcOptions, ImportOptions, PostgresStore, PrunePolicy,
    SaveOptions, SqliteStore, StoreError, TextCas,
};

fn expect(version: u64) -> SaveOptions {
    SaveOptions {
        expected_version: Some(version),
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "run scripts/test-postgres.sh with an isolated PG17 database"]
async fn postgres_compare_and_append_and_restore() {
    let url = std::env::var("TEXTCAS_TEST_PG").unwrap();
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(8));
    let mut writers = Vec::new();
    for i in 0..8 {
        let store = PostgresStore::connect(&url).await.unwrap();
        let start = barrier.clone();
        writers.push(tokio::spawn(async move {
            let cas = TextCas::new(store.clone(), store);
            let body = format!("writer {i}").repeat(64);
            start.wait().await;
            let result = cas.save_version("race", "shared", &body, expect(0)).await;
            let hash = chunk_text(&body, &ChunkConfig::default()).chunks[0]
                .hash
                .clone();
            assert_eq!(
                cas.chunk_store().has_chunk("race", &hash).await.unwrap(),
                result.is_ok()
            );
            match result {
                Ok(r) => {
                    assert_eq!(r.manifest.version, 1);
                    1
                }
                Err(StoreError::VersionConflict {
                    expected: 0,
                    actual: 1,
                    ..
                }) => 0,
                other => panic!("unexpected result {other:?}"),
            }
        }));
    }
    let mut wins = 0;
    for writer in writers {
        wins += writer.await.unwrap();
    }
    assert_eq!(wins, 1);
    let store = PostgresStore::connect(&url).await.unwrap();
    let cas = TextCas::new(store.clone(), store);
    let first = cas.get_latest("race", "shared").await.unwrap();
    cas.save_version("race", "shared", "new", expect(1))
        .await
        .unwrap();
    assert!(matches!(
        cas.restore("race", "shared", 1, expect(1)).await,
        Err(StoreError::VersionConflict { actual: 2, .. })
    ));
    let m = cas.restore("race", "shared", 1, expect(2)).await.unwrap();
    assert_eq!(
        (m.version, m.parent_version, m.restored_from),
        (3, Some(2), Some(1))
    );
    assert_eq!(
        cas.get_latest("race", "shared").await.unwrap().text,
        first.text
    );
}

#[tokio::test]
#[ignore = "run scripts/test-postgres.sh with an isolated PG17 database"]
async fn postgres_tamper_rejects_reuse_and_rolls_back_other_chunks() {
    let url = std::env::var("TEXTCAS_TEST_PG").unwrap();
    let store = PostgresStore::connect(&url).await.unwrap();
    let cas = TextCas::new(store.clone(), store.clone());
    let original = "a".repeat(300);
    let changed = format!("{}\n\n{original}", "b".repeat(300));
    cas.save_version("bad", "doc", &original, expect(0))
        .await
        .unwrap();
    let admin = std::env::var("TEXTCAS_TEST_ADMIN").unwrap();
    let (db, conn) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    let driver = tokio::spawn(conn);
    assert_eq!(
        db.execute(
            "UPDATE textcas_chunks SET body = set_byte(body, 0, 120)
                           WHERE scope_id = 'bad'",
            &[]
        )
        .await
        .unwrap(),
        1
    );
    assert!(cas.get_latest("bad", "doc").await.is_err());
    assert!(cas.restore("bad", "doc", 1, expect(1)).await.is_err());
    assert!(cas
        .save_version("bad", "doc", &changed, expect(1))
        .await
        .is_err());
    let chunks = chunk_text(&changed, &ChunkConfig::default()).chunks;
    assert_eq!(chunks.len(), 2);
    assert!(store.put_chunks("bad", &chunks).await.is_err());
    assert_eq!(cas.list_versions("bad", "doc").await.unwrap().len(), 1);
    let count: i64 = db
        .query_one(
            "SELECT count(*) FROM textcas_chunks WHERE scope_id='bad'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 1);
    cas.save_version("clean", "doc", &original, expect(0))
        .await
        .unwrap();
    assert_eq!(cas.get_latest("clean", "doc").await.unwrap().text, original);
    db.execute(
        "UPDATE textcas_manifests SET manifest = jsonb_set(manifest, '{content_hash}',
                to_jsonb(repeat('0', 64))) WHERE scope_id='clean'",
        &[],
    )
    .await
    .unwrap();
    assert!(cas.verify("clean", "doc", 1).await.is_err());
    assert!(cas.restore("clean", "doc", 1, expect(1)).await.is_err());
    assert!(db
        .execute(
            "UPDATE textcas_manifests SET parent_version=1 WHERE scope_id='bad'",
            &[]
        )
        .await
        .is_err());
    assert!(db
        .execute(
            "UPDATE textcas_manifests SET restored_from=1 WHERE scope_id='bad'",
            &[]
        )
        .await
        .is_err());
    assert!(db
        .execute(
            "UPDATE textcas_manifests SET doc_id='swapped' WHERE scope_id='bad'",
            &[]
        )
        .await
        .is_err());
    for sql in [
        "UPDATE textcas_chunks SET size=size+1 WHERE scope_id='bad'",
        "UPDATE textcas_chunks SET hash=repeat('F',64) WHERE scope_id='bad'",
        "UPDATE textcas_chunks SET scope_id=repeat('中',86) WHERE scope_id='bad'",
    ] {
        assert!(db.execute(sql, &[]).await.is_err(), "{sql}");
    }
    drop(db);
    driver.await.unwrap().unwrap();
}

#[cfg(feature = "zstd")]
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn compressed_atomic_tree() {
    use textcas_store::CompressedChunkStore;
    let url = std::env::var("TEXTCAS_TEST_PG").unwrap();
    let store = PostgresStore::connect(&url).await.unwrap();
    let cfg = ChunkConfig {
        max_chunk_bytes: Some(1024),
        ..Default::default()
    };
    let cas = TextCas::new(store.clone(), CompressedChunkStore::new(store.clone()))
        .with_chunk_config(cfg);
    let data = "日志🍎".repeat(20000);
    cas.save_version("pgz", "doc", &data, expect(0))
        .await
        .unwrap();
    let raw: usize = chunk_text(&data, &cfg)
        .chunks
        .iter()
        .map(|c| c.bytes.len())
        .sum();
    assert!(store.chunk_stats("pgz").await.unwrap().stored_bytes < raw as u64);
    let opts = SaveOptions {
        skip_if_unchanged: true,
        ..expect(1)
    };
    assert!(
        cas.save_version("pgz", "doc", &data, opts)
            .await
            .unwrap()
            .unchanged
    );
    cas.save_version("pgz", "doc", "changed", expect(1))
        .await
        .unwrap();
    cas.restore("pgz", "doc", 1, expect(2)).await.unwrap();
    assert_eq!(cas.get_latest("pgz", "doc").await.unwrap().text, data);
}

#[tokio::test]
#[ignore = "run scripts/test-postgres.sh with an isolated PG17 database"]
async fn postgres_lifecycle_gc_and_cross_backend_export_import() {
    let url = std::env::var("TEXTCAS_TEST_PG").unwrap();
    let pg = PostgresStore::connect(&url).await.unwrap();
    let cas_pg = TextCas::new(pg.clone(), pg.clone());

    let scope = "pg-lifecycle-gc";
    let other_scope = "pg-lifecycle-other";
    let shared = format!("shared-{}", "跨文档共享块内容。".repeat(24));
    let only_a = format!("only-a-{}", "文档A独有块内容。".repeat(24));
    let only_b = format!("only-b-{}", "文档B独有块内容。".repeat(24));

    let doc_a_v1 = format!("# A v1\n\n{}\n\n{}\n", shared, only_a);
    let doc_a_v2 = format!("# A v2\n\n{}\n\n{}\n", shared, "v2-diff-".repeat(45));
    let doc_b_v1 = format!("# B v1\n\n{}\n\n{}\n", shared, only_b);

    cas_pg
        .save_version(
            scope,
            "doc-a",
            &doc_a_v1,
            SaveOptions {
                created_at: Some("2026-01-01T00:00:00Z".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    cas_pg
        .save_version(
            scope,
            "doc-a",
            &doc_a_v2,
            SaveOptions {
                created_at: Some("2026-01-02T00:00:00Z".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    // Restore v1 as v3, then prune v1 to verify PG allows pruning without FK violation!
    cas_pg
        .restore(
            scope,
            "doc-a",
            1,
            SaveOptions {
                created_at: Some("2026-01-03T00:00:00Z".into()),
                ..SaveOptions::default()
            },
        )
        .await
        .unwrap();
    cas_pg
        .save_version(scope, "doc-b", &doc_b_v1, SaveOptions::default())
        .await
        .unwrap();
    cas_pg
        .save_version(other_scope, "doc-a", &doc_a_v1, SaveOptions::default())
        .await
        .unwrap();

    // Prune doc-a keeping latest 2 versions (v2, v3 where v3.restored_from = 1).
    let prune = cas_pg
        .prune_document(
            scope,
            "doc-a",
            &PrunePolicy {
                retain_latest_n: Some(2),
                retain_after: None,
                dry_run: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(prune.pruned_versions, 1);
    assert_eq!(prune.retained_versions, 2);
    cas_pg.verify_scope(scope).await.unwrap();

    // Cross-backend round-trip: PG -> SQLite -> FS -> PG (new scope) -> full verify!
    let dir = TempDir::new().unwrap();
    let sqlite = SqliteStore::open(dir.path().join("from-pg.db")).unwrap();
    let fs = FsStore::open(dir.path().join("from-sqlite-fs")).unwrap();
    let cas_sqlite = TextCas::new(sqlite.clone(), sqlite.clone());
    let cas_fs = TextCas::new(fs.clone(), fs.clone());

    let mut pg_archive = Vec::new();
    let exp_pg = cas_pg
        .export_ndjson(scope, ExportOptions::default(), &mut pg_archive)
        .await
        .unwrap();
    assert_eq!(exp_pg.documents, 2);
    assert_eq!(exp_pg.manifests, 3);

    cas_sqlite
        .import_ndjson(ImportOptions::default(), Cursor::new(&pg_archive))
        .await
        .unwrap();
    cas_sqlite.verify_scope(scope).await.unwrap();

    let mut sqlite_archive = Vec::new();
    cas_sqlite
        .export_ndjson(scope, ExportOptions::default(), &mut sqlite_archive)
        .await
        .unwrap();
    cas_fs
        .import_ndjson(ImportOptions::default(), Cursor::new(&sqlite_archive))
        .await
        .unwrap();
    cas_fs.verify_scope(scope).await.unwrap();

    let mut fs_archive = Vec::new();
    cas_fs
        .export_ndjson(scope, ExportOptions::default(), &mut fs_archive)
        .await
        .unwrap();
    let pg_reimported = cas_pg
        .import_ndjson(
            ImportOptions {
                target_scope: Some("pg-reimported".into()),
            },
            Cursor::new(&fs_archive),
        )
        .await
        .unwrap();
    assert_eq!(pg_reimported.documents_imported, 2);
    assert_eq!(pg_reimported.manifests_inserted, 3);
    cas_pg.verify_scope("pg-reimported").await.unwrap();

    // Delete doc-a in PG, test dry_run GC, then real GC preserves shared chunk for doc-b.
    cas_pg.delete_document(scope, "doc-a").await.unwrap();
    let dry = cas_pg
        .gc(
            scope,
            GcOptions {
                dry_run: true,
                min_age: Duration::ZERO,
            },
        )
        .await
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.reclaimed_chunks, 2); // only_a + v2-diff
    let real = cas_pg
        .gc(
            scope,
            GcOptions {
                dry_run: false,
                min_age: Duration::ZERO,
            },
        )
        .await
        .unwrap();
    assert_eq!(real.reclaimed_chunks, 2);
    assert_eq!(real.reclaimed_bytes, dry.reclaimed_bytes);
    cas_pg.verify_scope(scope).await.unwrap();

    // Grace period min_age on PG protects freshly written orphan chunks.
    let old_bytes = format!("pg-old-{}", "x".repeat(300)).into_bytes();
    let old_hash = hash_bytes(HashAlg::Sha256, &old_bytes);
    pg.put_chunks(
        scope,
        &[ChunkPayload {
            hash: old_hash.clone(),
            bytes: old_bytes,
        }],
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(160)).await;
    let new_bytes = format!("pg-new-{}", "y".repeat(300)).into_bytes();
    let new_hash = hash_bytes(HashAlg::Sha256, &new_bytes);
    pg.put_chunks(
        scope,
        &[ChunkPayload {
            hash: new_hash.clone(),
            bytes: new_bytes,
        }],
    )
    .await
    .unwrap();

    let gc_grace = cas_pg
        .gc(
            scope,
            GcOptions {
                dry_run: false,
                min_age: Duration::from_millis(80),
            },
        )
        .await
        .unwrap();
    assert_eq!(gc_grace.reclaimed_chunks, 1);
    assert!(!pg.has_chunk(scope, &old_hash).await.unwrap());
    assert!(pg.has_chunk(scope, &new_hash).await.unwrap());

    // delete_scope cleans up scope without affecting other_scope.
    let del_scope = cas_pg.delete_scope(scope).await.unwrap();
    assert_eq!(del_scope.deleted_documents, 1);
    assert!(cas_pg.list_documents(scope).await.unwrap().is_empty());
    cas_pg.verify_scope(other_scope).await.unwrap();

    // Regression 1: concurrent old-orphan reuse vs GC (both 0ms and 100ms min_age) on separate
    // PostgreSQL connections MUST NEVER drop a reused chunk!
    let race_scope = "pg-gc-reuse-race";
    let pg_writer = PostgresStore::connect(&url).await.unwrap();
    let cas_writer = TextCas::new(pg_writer.clone(), pg_writer.clone());
    for (round, min_age) in [
        (0usize, Duration::ZERO),
        (1, Duration::ZERO),
        (2, Duration::from_millis(100)),
        (3, Duration::from_millis(100)),
    ] {
        let reused_body = format!(
            "# PG Reuse {}\n\n{}\n",
            round,
            format!("pg-reuse-{}-", round).repeat(40)
        );
        cas_writer
            .save_version(
                race_scope,
                &format!("seed-{round}"),
                &reused_body,
                SaveOptions::default(),
            )
            .await
            .unwrap();
        cas_writer
            .delete_document(race_scope, &format!("seed-{round}"))
            .await
            .unwrap();
        if !min_age.is_zero() {
            tokio::time::sleep(Duration::from_millis(160)).await;
        }
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let b1 = barrier.clone();
        let b2 = barrier.clone();
        let gc_task = {
            let c = cas_pg.clone();
            tokio::spawn(async move {
                b1.wait().await;
                c.gc(
                    race_scope,
                    GcOptions {
                        dry_run: false,
                        min_age,
                    },
                )
                .await
                .unwrap()
            })
        };
        let write_task = {
            let c = cas_writer.clone();
            let body = reused_body.clone();
            let doc = format!("live-{round}");
            tokio::spawn(async move {
                b2.wait().await;
                c.save_version(race_scope, &doc, &body, SaveOptions::default())
                    .await
                    .unwrap()
            })
        };
        let _ = gc_task.await.unwrap();
        let _ = write_task.await.unwrap();
        cas_pg.verify_scope(race_scope).await.unwrap();
        assert_eq!(
            cas_pg
                .get_latest(race_scope, &format!("live-{round}"))
                .await
                .unwrap()
                .text,
            reused_body
        );
    }

    // Regression 2: missing FastCDC tree root on PG aborts GC with zero deletions!
    let tree_scope = "pg-gc-tree-fail-closed";
    let cfg = ChunkConfig {
        max_chunk_bytes: Some(1024),
        ..Default::default()
    };
    let cas_tree = TextCas::new(pg.clone(), pg.clone()).with_chunk_config(cfg);
    let mut big_text = String::new();
    for i in 0..120 {
        big_text.push_str(&format!("pg-tree-{:04}-{}\n", i, "递归树节点保护测试。".repeat(4)));
    }
    let saved = cas_tree
        .save_version(tree_scope, "big.md", &big_text, SaveOptions::default())
        .await
        .unwrap();
    let root_hash = saved
        .manifest
        .entries
        .iter()
        .find_map(|e| match e {
            textcas_core::ManifestEntry::Tree { hash, .. } => Some(hash.clone()),
            _ => None,
        })
        .expect("expected FastCDC tree root");
    let before_count = pg.chunk_stats(tree_scope).await.unwrap().unique_chunks;
    assert!(before_count > 5);

    let admin = std::env::var("TEXTCAS_TEST_ADMIN").unwrap();
    let (admin_db, conn) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    let driver = tokio::spawn(conn);
    let row = admin_db
        .query_one(
            "DELETE FROM textcas_chunks WHERE scope_id = $1 AND hash = $2 RETURNING size, body",
            &[&tree_scope, &root_hash.as_str()],
        )
        .await
        .unwrap();
    let root_size: i64 = row.get(0);
    let root_body: Vec<u8> = row.get(1);

    assert!(
        cas_tree
            .gc(
                tree_scope,
                GcOptions {
                    dry_run: false,
                    min_age: Duration::ZERO,
                },
            )
            .await
            .is_err()
    );
    assert_eq!(
        pg.chunk_stats(tree_scope).await.unwrap().unique_chunks,
        before_count - 1,
        "GC must not delete child chunks when tree root is missing"
    );

    admin_db
        .execute(
            "INSERT INTO textcas_chunks (scope_id, hash, size, body) VALUES ($1, $2, $3, $4)",
            &[&tree_scope, &root_hash.as_str(), &root_size, &root_body],
        )
        .await
        .unwrap();
    drop(admin_db);
    driver.await.unwrap().unwrap();
    cas_tree.verify_scope(tree_scope).await.unwrap();

    // Regression 3: concurrent multi-doc archive import vs zero-min-age GC on separate PG connections!
    let import_src = "pg-import-src";
    let import_dst = "pg-import-dst";
    for i in 0..40usize {
        let body = format!("# Import {i}\n\n{}\n", format!("pg-imp-{i}-").repeat(40));
        cas_writer
            .save_version(import_src, &format!("doc-{i:03}.md"), &body, SaveOptions::default())
            .await
            .unwrap();
    }
    let mut archive_buf = Vec::new();
    cas_writer
        .export_ndjson(import_src, ExportOptions::default(), &mut archive_buf)
        .await
        .unwrap();

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let b1 = barrier.clone();
    let b2 = barrier.clone();
    let imp_task = {
        let c = cas_writer.clone();
        let data = archive_buf.clone();
        tokio::spawn(async move {
            b1.wait().await;
            c.import_ndjson(
                ImportOptions {
                    target_scope: Some(import_dst.into()),
                },
                Cursor::new(data),
            )
            .await
            .unwrap()
        })
    };
    let gc_loop_task = {
        let c = cas_pg.clone();
        tokio::spawn(async move {
            b2.wait().await;
            for _ in 0..10 {
                let _ = c
                    .gc(
                        import_dst,
                        GcOptions {
                            dry_run: false,
                            min_age: Duration::ZERO,
                        },
                    )
                    .await
                    .unwrap();
            }
        })
    };
    let imp_res = imp_task.await.unwrap();
    gc_loop_task.await.unwrap();
    assert_eq!(imp_res.documents_imported, 40);
    assert_eq!(imp_res.manifests_inserted, 40);
    let verified = cas_pg.verify_scope(import_dst).await.unwrap();
    assert_eq!(verified.len(), 40);
}

#[tokio::test]
#[ignore = "run scripts/test-postgres.sh with an isolated PG17 database"]
async fn postgres_pipelined_visibility_skip_unchanged_and_inline_paths() {
    let url = std::env::var("TEXTCAS_TEST_PG").unwrap();
    let store = PostgresStore::connect(&url).await.unwrap();
    let cas = TextCas::new(store.clone(), store.clone());

    let scope = "pg-pipeline-reg";
    let doc = "doc-inline";

    // Inline-only document path (empty chunks slice) + skip_if_unchanged under pipelined Wave 1.
    let v1 = cas
        .save_version(scope, doc, "short inline body\n", expect(0))
        .await
        .unwrap();
    assert_eq!(v1.manifest.version, 1);
    assert_eq!(v1.chunks_written, 0);
    assert!(!v1.unchanged);

    let skipped = cas
        .save_version(
            scope,
            doc,
            "short inline body\n",
            SaveOptions {
                expected_version: Some(1),
                skip_if_unchanged: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(skipped.unchanged);
    assert_eq!(skipped.manifest.version, 1);

    // Conflict with skip_if_unchanged=true must still return VersionConflict.
    let err = cas
        .save_version(
            scope,
            doc,
            "short inline body\n",
            SaveOptions {
                expected_version: Some(0),
                skip_if_unchanged: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::VersionConflict {
            expected: 0,
            actual: 1,
            ..
        }
    ));

    // Concurrent serialized writers on same doc: every loser must observe the winner's new
    // version via fresh READ COMMITTED snapshot after advisory lock acquisition.
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(12));
    let mut handles = Vec::new();
    for i in 0..12usize {
        let c = cas.clone();
        let b = barrier.clone();
        handles.push(tokio::spawn(async move {
            let body = format!("body-{i}-{}", "x".repeat(300));
            b.wait().await;
            c.save_version(scope, doc, &body, expect(1)).await
        }));
    }
    let mut wins = 0;
    let mut conflicts = 0;
    for h in handles {
        match h.await.unwrap() {
            Ok(r) => {
                assert_eq!(r.manifest.version, 2);
                wins += 1;
            }
            Err(StoreError::VersionConflict {
                expected: 1,
                actual: 2,
                ..
            }) => conflicts += 1,
            other => panic!("unexpected result: {other:?}"),
        }
    }
    assert_eq!(wins, 1);
    assert_eq!(conflicts, 11);
    cas.verify_scope(scope).await.unwrap();
}
