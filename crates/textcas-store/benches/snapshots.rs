//! cargo bench -p textcas-store --features zstd --bench snapshots
use std::time::{Duration, Instant};
use textcas_core::{chunk_text, ChunkConfig, ChunkStrategy, Manifest};
use textcas_core::{execute_diff, plan_diff, tree::missing_chunks};
use textcas_store::{ChunkStore, CompressedChunkStore, InMemoryStore};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if !std::env::args().any(|arg| arg == "--bench") {
        return;
    }
    println!("bytes,versions,chunk_ms_per_version,diff_ms_per_pair,reads_per_diff,unique_blocks,raw_bytes,zstd_bytes,dedup_pct,combined_pct");
    for bytes in [100_000usize, 1_000_000, 10_000_000] {
        let config = ChunkConfig {
            strategy: ChunkStrategy::BlankLineParagraph,
            max_chunk_bytes: Some(32768),
            ..Default::default()
        };
        let mut seed = 42u64;
        let mut data: Vec<u8> = (0..bytes)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                b'a' + ((seed >> 32) % 26) as u8
            })
            .collect();
        let mut prev = None;
        let mut seen = std::collections::HashSet::new();
        let store = CompressedChunkStore::new(InMemoryStore::new());
        let mut raw = 0;
        let mut chunk_time = Duration::ZERO;
        let mut diff_time = Duration::ZERO;
        let mut reads = 0;
        for v in 1..=1000usize {
            let i = v * 7919 % bytes;
            data[i] = if data[i] == b'z' { b'a' } else { data[i] + 1 };
            let text = std::str::from_utf8(&data).unwrap();
            let start = Instant::now();
            let doc = chunk_text(text, &config);
            chunk_time += start.elapsed();
            let m = Manifest {
                schema: 1,
                hash_alg: config.hash_alg,
                scope_id: "bench".into(),
                doc_id: "log".into(),
                version: v as u64,
                parent_version: None,
                restored_from: None,
                created_at: "2026-01-01T00:00:00Z".into(),
                author: None,
                message: None,
                total_bytes: doc.total_bytes,
                content_hash: doc.content_hash,
                entries: doc.entries,
            };
            // Track exact distinct payloads (nodes included), avoiding any
            // re-encoding of immutable data. Write time is not measured.
            let fresh: Vec<_> = doc
                .chunks
                .into_iter()
                .filter(|c| seen.insert(c.hash.clone()))
                .collect();
            raw += fresh.iter().map(|c| c.bytes.len()).sum::<usize>();
            store.put_chunks("bench", &fresh).await.unwrap();
            if let Some(old) = prev {
                let start = Instant::now();
                let plan = plan_diff(&old, &m).unwrap();
                let mut bodies = std::collections::HashMap::new();
                loop {
                    let keys = plan.missing_hashes(config.hash_alg, &bodies).unwrap();
                    if keys.is_empty() {
                        break;
                    }
                    reads += keys.len();
                    bodies.extend(store.get_chunks("bench", &keys).await.unwrap());
                }
                let result = execute_diff(&old, &m, &plan, &bodies).unwrap();
                assert!(!result.stats.is_identical);
                assert!(result
                    .hunks
                    .iter()
                    .any(|h| h.new_byte_range.contains(&(i as u64))));
                diff_time += start.elapsed();
            }
            if v == 100 || v == 1000 {
                let stats = store.chunk_stats("bench").await.unwrap();
                let mut bodies = std::collections::HashMap::new();
                loop {
                    let keys = missing_chunks(&m, &bodies).unwrap();
                    if keys.is_empty() {
                        break;
                    }
                    bodies.extend(store.get_chunks("bench", &keys).await.unwrap());
                }
                assert_eq!(textcas_core::reconstruct_text(&m, &bodies).unwrap(), text);
                let saved = |n: u64| 100.0 * (1.0 - n as f64 / (bytes * v) as f64);
                println!(
                    "{bytes},{v},{:.3},{:.3},{:.2},{},{raw},{},{:.4},{:.4}",
                    chunk_time.as_secs_f64() * 1000. / v as f64,
                    diff_time.as_secs_f64() * 1000. / (v - 1) as f64,
                    reads as f64 / (v - 1) as f64,
                    stats.unique_chunks,
                    stats.stored_bytes,
                    saved(raw as u64),
                    saved(stats.stored_bytes)
                );
            }
            prev = Some(m);
        }
    }
}
