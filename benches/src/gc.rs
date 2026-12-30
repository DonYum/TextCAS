use serde_json::json;
use std::time::{Duration, Instant};
use textcas_core::{chunk_text, ChunkConfig, ChunkStrategy};
use textcas_store::{ChunkStore, GcOptions, PostgresStore, TextCas};

pub fn config() -> ChunkConfig {
    ChunkConfig {
        strategy: ChunkStrategy::BlankLineParagraph,
        inline_threshold: 0,
        ..Default::default()
    }
}

pub fn sweep() -> GcOptions {
    GcOptions {
        dry_run: false,
        min_age: Duration::ZERO,
    }
}

fn page(n: usize) -> String {
    // Exactly 1,000 distinct, 128-byte paragraphs per page.
    (n * 1000..(n + 1) * 1000)
        .map(|i| format!("{i:0126}\n\n"))
        .collect()
}

pub async fn run(store: PostgresStore, mode: &str, percent: usize) {
    assert!(matches!(percent, 10 | 50 | 90));
    let cas = TextCas::new(store.clone(), store.clone()).with_chunk_config(config());
    let scope = format!("bench-gc-{percent}");
    let live = 110 * (100 - percent) / 100;
    let remaining = (live * 1000) as u64;
    match mode {
        "seed" => {
            assert_eq!(store.chunk_stats(&scope).await.unwrap().unique_chunks, 0);
            for i in 0..110 {
                let body = page(i);
                if i < live {
                    cas.save_version(&scope, &format!("p{i}"), &body, Default::default())
                        .await
                        .unwrap();
                } else {
                    let data = chunk_text(&body, &config());
                    store.put_chunks(&scope, &data.chunks).await.unwrap();
                }
            }
            assert_eq!(
                store.chunk_stats(&scope).await.unwrap().unique_chunks,
                110000
            );
        }
        "sweep" => {
            let start = Instant::now();
            let report = cas.gc(&scope, sweep()).await.unwrap();
            let ns = start.elapsed().as_nanos() as u64;
            assert_eq!(report.scanned_manifests, live as u64);
            assert_eq!(report.reachable_chunks, remaining);
            assert_eq!(report.reclaimed_chunks, 110000 - remaining);
            assert_eq!(report.reclaimed_bytes, report.reclaimed_chunks * 128);
            println!("{}", json!({"percent":percent,"ns":ns,"report":report}));
        }
        "verify" => {
            assert_eq!(
                store.chunk_stats(&scope).await.unwrap().unique_chunks,
                remaining
            );
            for i in 0..live {
                assert_eq!(
                    cas.get_version(&scope, &format!("p{i}"), 1)
                        .await
                        .unwrap()
                        .text,
                    page(i)
                );
            }
            assert_eq!(
                cas.gc(
                    &scope,
                    GcOptions {
                        dry_run: true,
                        min_age: Duration::ZERO
                    }
                )
                .await
                .unwrap()
                .reclaimed_chunks,
                0
            );
        }
        _ => panic!("unknown GC mode"),
    }
}
