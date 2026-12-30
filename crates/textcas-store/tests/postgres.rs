#![cfg(feature = "postgres")]

use textcas_core::{chunk_text, ChunkConfig};
use textcas_store::{ChunkStore, PostgresStore, SaveOptions, StoreError, TextCas};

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
