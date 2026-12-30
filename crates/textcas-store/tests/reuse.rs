//! Conflicting input metadata is a test double. No hash function is replaced.
use textcas_core::{ChunkConfig, ManifestEntry};
use textcas_store::{
    traits::AtomicWriter, ChunkStore, ManifestDraft, ManifestStore, SaveOptions, StoreError,
    TextCas,
};

async fn exercise<S: AtomicWriter + ManifestStore + ChunkStore + Clone>(store: S) {
    let cas = TextCas::new(store.clone(), store.clone());
    let first = cas
        .save_version("reuse", "doc", "left", Default::default())
        .await
        .unwrap()
        .manifest;
    let mut draft = ManifestDraft {
        scope_id: first.scope_id.clone(),
        doc_id: first.doc_id.clone(),
        restored_from: None,
        created_at: first.created_at.clone(),
        author: None,
        message: None,
        hash_alg: first.hash_alg,
        total_bytes: first.total_bytes,
        content_hash: first.content_hash.clone(),
        entries: vec![ManifestEntry::Inline {
            text: "east".into(),
        }],
        expected_version: Some(0),
        skip_if_unchanged: true,
    };
    assert!(matches!(
        store.save(draft.clone(), &[]).await,
        Err(StoreError::VersionConflict { .. })
    ));
    draft.expected_version = Some(1);
    assert!(store.append_manifest(draft.clone()).await.is_err());
    assert!(
        store.save(draft.clone(), &[]).await.is_err(),
        "silently skipped different bytes"
    );
    assert_eq!(cas.get_latest("reuse", "doc").await.unwrap().text, "left");
    assert_eq!(cas.list_versions("reuse", "doc").await.unwrap().len(), 1);

    // Low-level callers may supply a reference to a previously stored body.
    let flat = textcas_core::chunk_text(
        "left",
        &ChunkConfig {
            inline_threshold: 0,
            ..Default::default()
        },
    );
    draft.entries = flat.entries;
    store.put_chunks("other", &flat.chunks).await.unwrap();
    assert!(store.save(draft.clone(), &[]).await.is_err());
    store.put_chunks("reuse", &flat.chunks).await.unwrap();
    assert!(store.save(draft, &[]).await.unwrap().unchanged);

    // Different partitions of identical text (shared subtrees vs one flat chunk).
    let text = "abcd".repeat(256);
    let tree = TextCas::new(store.clone(), store.clone()).with_chunk_config(ChunkConfig {
        max_chunk_bytes: Some(4),
        ..Default::default()
    });
    let saved = tree
        .save_version("reuse", "tree", &text, Default::default())
        .await
        .unwrap();
    assert!(saved.manifest.entries[0].is_tree());
    for writer in [&cas, &tree] {
        let result = writer
            .save_version(
                "reuse",
                "tree",
                &text,
                SaveOptions {
                    expected_version: Some(1),
                    skip_if_unchanged: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(result.unchanged);
        assert_eq!(result.chunks_written, 0);
        assert_eq!(result.manifest, saved.manifest);
    }
    assert_eq!(cas.get_latest("reuse", "tree").await.unwrap().text, text);
}

#[tokio::test]
#[cfg(feature = "memory")]
async fn memory_reuse() {
    exercise(textcas_store::InMemoryStore::default()).await;
}

#[tokio::test]
#[cfg(feature = "fs")]
async fn fs_reuse() {
    let dir = tempfile::tempdir().unwrap();
    exercise(textcas_store::FsStore::open(dir.path()).unwrap()).await;
}

#[tokio::test]
#[cfg(feature = "sqlite")]
async fn sqlite_reuse() {
    let dir = tempfile::tempdir().unwrap();
    exercise(textcas_store::SqliteStore::open(dir.path().join("reuse.db")).unwrap()).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL 17"]
async fn postgres_reuse() {
    exercise(
        textcas_store::PostgresStore::connect(&std::env::var("TEXTCAS_TEST_PG").unwrap())
            .await
            .unwrap(),
    )
    .await;
}

#[tokio::test]
#[cfg(feature = "sqlite")]
async fn warmed_scope_cannot_mask_corrupt_import_target() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let store = textcas_store::SqliteStore::open(&path).unwrap();
    let cas = TextCas::new(store.clone(), store);
    let text = "same content".repeat(40);
    cas.save_version("source", "doc", &text, Default::default())
        .await
        .unwrap();
    let mut archive = Vec::new();
    cas.export_ndjson("source", Default::default(), &mut archive)
        .await
        .unwrap();
    let opts = textcas_store::ImportOptions {
        target_scope: Some("target".into()),
    };
    cas.import_ndjson(opts.clone(), archive.as_slice())
        .await
        .unwrap();
    for scope in ["source", "target"] {
        assert_eq!(cas.get_latest(scope, "doc").await.unwrap().text, text);
    }
    let db = rusqlite::Connection::open(path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE chunks SET data=zeroblob(size) WHERE scope_id='target'",
            []
        )
        .unwrap(),
        1
    );
    assert!(cas.get_latest("target", "doc").await.is_err());
    assert!(cas
        .restore("target", "doc", 1, Default::default())
        .await
        .is_err());
    assert!(matches!(
        cas.import_ndjson(opts, archive.as_slice()).await,
        Err(StoreError::Core(
            textcas_core::CoreError::HashMismatch { .. }
        ))
    ));
    assert_eq!(cas.list_versions("target", "doc").await.unwrap().len(), 1);
    assert_eq!(cas.get_latest("source", "doc").await.unwrap().text, text);
}
