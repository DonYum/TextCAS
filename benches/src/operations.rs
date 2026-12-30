//! Time the public service boundary, including validation and materialization.
//! One fresh store/scope per process. Alternation keeps first and reuse costs separate.
use serde_json::json;
use std::{fs, time::Instant};
use textcas_core::{ChunkConfig, DiffOptions};
use textcas_store::{ChunkStore, CompressedChunkStore, ManifestStore, SaveOptions, TextCas};

pub async fn run<S: ManifestStore + ChunkStore + Clone>(store: S, args: &[String]) {
    let path = &args[3];
    let a = fs::read_to_string(path).unwrap();
    let b = fs::read_to_string(format!("{path}.{}", args[4])).unwrap();
    let cfg = ChunkConfig {
        max_chunk_bytes: match args[5].as_str() {
            "flat" => None,
            "tree" => Some(2048),
            _ => panic!("unknown shape"),
        },
        ..crate::gc::config()
    };
    let iterations = args[7].parse::<u64>().unwrap();
    match args[6].as_str() {
        "raw" => measure(store.clone(), store, cfg, &a, &b, iterations).await,
        "zstd" => {
            measure(
                store.clone(),
                CompressedChunkStore::new(store),
                cfg,
                &a,
                &b,
                iterations,
            )
            .await
        }
        _ => panic!("unknown codec"),
    }
}

async fn measure<M: ManifestStore, C: ChunkStore>(
    store: M,
    chunks: C,
    cfg: ChunkConfig,
    a: &str,
    b: &str,
    n: u64,
) {
    let cas = TextCas::new(store, chunks).with_chunk_config(cfg);
    let scope = &format!("ops-{}", std::process::id());
    let opts = DiffOptions {
        context_lines: Some(3),
        inline_diff: true,
    };
    let mut times = Vec::new();
    let mut written = Vec::new();
    for i in 0..n + 1 {
        let text = if i % 2 == 0 { a } else { b };
        let start = Instant::now();
        let saved = cas
            .save_version(
                scope,
                "file",
                text,
                SaveOptions {
                    expected_version: Some(i),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let save = start.elapsed().as_nanos() as u64;
        written.push(saved.chunks_written);
        assert_eq!(saved.manifest.version, i + 1);
        if i == 0 {
            times.push([save, 0, 0, 0]);
            continue;
        }
        let start = Instant::now();
        let opened = cas.get_version(scope, "file", 2).await.unwrap();
        let open = start.elapsed().as_nanos() as u64;
        assert_eq!(opened.text, b);
        drop(opened);
        let start = Instant::now();
        let result = cas
            .diff_with_options(scope, "file", 1, 2, &opts)
            .await
            .unwrap();
        let diff = start.elapsed().as_nanos() as u64;
        assert!(!result.stats.is_identical);
        let start = Instant::now();
        let draft = cas
            .diff_against_text(scope, "file", Some(1), b, &opts)
            .await
            .unwrap();
        let preview = start.elapsed().as_nanos() as u64;
        assert_eq!(result.stats.added_lines, draft.stats.added_lines);
        assert_eq!(result.stats.deleted_lines, draft.stats.deleted_lines);
        times.push([save, open, diff, preview]);
    }
    println!("{}", json!({"times":times,"written":written}));
}
