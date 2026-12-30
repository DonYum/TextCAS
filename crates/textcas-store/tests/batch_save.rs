//! Batch boundaries, scope isolation, mixed encodings and rollback on corrupt reuse.
use textcas_core::{ChunkConfig, ChunkStrategy};
use textcas_store::{ChunkStore, ManifestStore, SaveOptions, TextCas};

fn config() -> ChunkConfig {
    ChunkConfig {
        strategy: ChunkStrategy::BlankLineParagraph,
        inline_threshold: 0,
        ..Default::default()
    }
}

fn document() -> String {
    use std::fmt::Write;
    let mut text = String::new();
    for i in 0..67 {
        write!(text, "{i:04096}\n\n").unwrap();
    }
    text
}

async fn exercise<S: ManifestStore + ChunkStore + Clone>(store: S) {
    let cas = TextCas::new(store.clone(), store.clone()).with_chunk_config(config());
    let original = document();
    let changed = original.replacen('0', "x", 1);
    for scope in ["batch", "control-batch"] {
        let first = cas
            .save_version(scope, "doc", &original, SaveOptions::default())
            .await
            .unwrap();
        assert_eq!(first.chunks_written, 67);
    }
    #[cfg(feature = "zstd")]
    let cas = TextCas::new(
        store.clone(),
        textcas_store::CompressedChunkStore::new(store),
    )
    .with_chunk_config(config());
    for (expected, written) in [(1, 1), (2, 0)] {
        let opts = SaveOptions {
            expected_version: Some(expected),
            ..Default::default()
        };
        let result = cas
            .save_version("batch", "doc", &changed, opts.clone())
            .await
            .unwrap();
        assert_eq!(
            (result.chunks_written, result.chunks_reused),
            (written, 67 - written)
        );
        assert!(matches!(
            cas.save_version("batch", "doc", &original, opts).await,
            Err(textcas_store::StoreError::VersionConflict { .. })
        ));
    }
    assert_eq!(cas.list_versions("batch", "doc").await.unwrap().len(), 3);
    assert_eq!(cas.get_latest("batch", "doc").await.unwrap().text, changed);
    assert_eq!(
        cas.get_latest("control-batch", "doc").await.unwrap().text,
        original
    );
}

#[tokio::test]
#[cfg(feature = "fs")]
async fn fs_many_batches_and_partial_tail() {
    let dir = tempfile::tempdir().unwrap();
    exercise(textcas_store::FsStore::open(dir.path()).unwrap()).await;
}

#[tokio::test]
#[cfg(feature = "sqlite")]
async fn sqlite_reuse_checks_stored_bytes_before_publication() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("batch.db");
    let store = textcas_store::SqliteStore::open(&path).unwrap();
    exercise(store.clone()).await;
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute(
        "UPDATE chunks SET data=zeroblob(size) WHERE scope_id='batch'",
        [],
    )
    .unwrap();
    #[cfg(feature = "zstd")]
    let chunks = textcas_store::CompressedChunkStore::new(store.clone());
    #[cfg(not(feature = "zstd"))]
    let chunks = store.clone();
    let cas = TextCas::new(store.clone(), chunks).with_chunk_config(config());
    let changed = document() + "new";
    assert!(cas
        .save_version("batch", "doc", &changed, Default::default())
        .await
        .is_err());
    assert_eq!(cas.list_versions("batch", "doc").await.unwrap().len(), 3);
    assert_eq!(store.chunk_stats("batch").await.unwrap().unique_chunks, 68);
    assert_eq!(
        cas.get_latest("control-batch", "doc").await.unwrap().text,
        document()
    );
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires fresh disposable PG17"]
async fn postgres_large_save_still_verifies_existing_keys() {
    let url = std::env::var("TEXTCAS_TEST_PG").unwrap();
    let store = textcas_store::PostgresStore::connect(&url).await.unwrap();
    exercise(store.clone()).await;
    let admin = std::env::var("TEXTCAS_TEST_ADMIN").unwrap();
    let (db, conn) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    let driver = tokio::spawn(conn);
    db.execute(
        "UPDATE textcas_chunks SET body=set_byte(body,0,120) WHERE scope_id='batch'",
        &[],
    )
    .await
    .unwrap();
    let cas = TextCas::new(store.clone(), store.clone()).with_chunk_config(config());
    assert!(cas
        .save_version("batch", "doc", &(document() + "new"), Default::default())
        .await
        .is_err());
    assert_eq!(cas.list_versions("batch", "doc").await.unwrap().len(), 3);
    assert_eq!(store.chunk_stats("batch").await.unwrap().unique_chunks, 68);
    assert_eq!(
        cas.get_latest("control-batch", "doc").await.unwrap().text,
        document()
    );
    drop(db);
    driver.await.unwrap().unwrap();
}
