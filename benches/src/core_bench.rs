use criterion::{Criterion, SamplingMode, Throughput};
use serde_json::json;
use std::{
    collections::HashMap,
    fs,
    hint::black_box,
    time::{Duration, Instant},
};
use textcas_core::*;
use textcas_store::{ChunkStore, CompressedChunkStore, InMemoryStore};

fn manifest(doc: &ChunkedDocument, version: u64) -> Manifest {
    Manifest {
        schema: 1,
        hash_alg: HashAlg::Sha256,
        scope_id: "bench".into(),
        doc_id: "file".into(),
        version,
        parent_version: version.checked_sub(1).filter(|v| *v > 0),
        restored_from: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        author: None,
        message: None,
        total_bytes: doc.total_bytes,
        content_hash: doc.content_hash.clone(),
        entries: doc.entries.clone(),
    }
}

fn timings<T>(mut f: impl FnMut() -> T) -> Vec<u64> {
    for _ in 0..3 {
        black_box(f());
    }
    (0..100)
        .map(|_| {
            let t = Instant::now();
            black_box(f());
            t.elapsed().as_nanos() as u64
        })
        .collect()
}

// Writes use the current-thread runtime. Linux schedstat reports scheduled
// CPU nanoseconds separately from time waiting for a CPU.
fn cpu_ns<T>(mut f: impl FnMut() -> T) -> u64 {
    let clock = || -> u64 {
        fs::read_to_string("/proc/thread-self/schedstat")
            .expect("Linux schedstat required")
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    let start = clock();
    let mut iterations = 0;
    loop {
        black_box(f());
        iterations += 1;
        if iterations >= 5 && (iterations % 16 == 0 || iterations == 5) {
            let elapsed = clock() - start;
            if elapsed >= 30_000_000 || iterations >= 4096 {
                assert!(elapsed > 0);
                return elapsed / iterations;
            }
        }
    }
}

pub fn run(mode: &str, path: &str, shape: &str) {
    let a = fs::read_to_string(path).unwrap();
    let b = fs::read_to_string(format!("{path}.edit")).unwrap();
    let max_chunk_bytes = match shape {
        "flat" => None,
        "tree" => Some(2048),
        "tree8k" => Some(8192),
        "tree16k" => Some(16384),
        other => panic!("unknown shape: {other}"),
    };
    let cfg = ChunkConfig {
        inline_threshold: 0,
        strategy: ChunkStrategy::BlankLineParagraph,
        max_chunk_bytes,
        ..Default::default()
    };
    let first = chunk_text(&a, &cfg);
    let edited = chunk_text(&b, &cfg);
    let (old, new) = (manifest(&first, 1), manifest(&edited, 2));
    let all: HashMap<_, _> = first
        .chunks
        .iter()
        .chain(&edited.chunks)
        .map(|c| (c.hash.clone(), c.bytes.clone()))
        .collect();
    assert_eq!(reconstruct_text(&old, &all).unwrap(), a);
    assert_eq!(reconstruct_text(&new, &all).unwrap(), b);
    let plan = || plan_diff(&old, &new).unwrap();
    let p = plan();
    let mut bodies = HashMap::new();
    loop {
        let keys = p.missing_hashes(cfg.hash_alg, &bodies).unwrap();
        if keys.is_empty() {
            break;
        }
        for k in keys {
            bodies.insert(k.clone(), all[&k].clone());
        }
    }
    let options = DiffOptions {
        context_lines: Some(3),
        inline_diff: true,
    };
    let execute =
        |p: &DiffPlan| execute_diff_with_options(&old, &new, p, &bodies, &options).unwrap();
    let diff = || execute(&plan());
    let stats = diff().stats;
    assert!(!stats.is_identical && stats.added_lines > 0 && stats.deleted_lines > 0);
    let chunk = || chunk_text(black_box(&a), &cfg);
    if mode == "cross" {
        println!(
            "{}",
            json!({"chunk":timings(chunk),"diff":timings(diff),"hash":new.content_hash,
            "entries":new.entries.len(),"loaded":stats.loaded_chunks})
        );
        return;
    }
    let trees = new
        .entries
        .iter()
        .filter(|e| matches!(e, ManifestEntry::Tree { .. }))
        .count();
    if shape == "flat" {
        assert_eq!(trees, 0);
    } else if shape == "tree" {
        assert!(trees > 0);
    }
    let bytes = |d: &ChunkedDocument| d.chunks.iter().map(|c| c.bytes.len()).sum::<usize>();
    let fresh = all.values().map(Vec::len).sum::<usize>() - bytes(&first);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let write = |on| {
        let store = CompressedChunkStore::new(InMemoryStore::new()).with_compression(on);
        rt.block_on(store.put_chunks("bench", &first.chunks))
            .unwrap();
        store
    };
    let stored = |on| {
        rt.block_on(write(on).chunk_stats("bench"))
            .unwrap()
            .stored_bytes
    };
    let mut c = Criterion::default()
        .output_directory(std::path::Path::new("target/criterion"))
        .without_plots()
        .warm_up_time(Duration::from_millis(60))
        .measurement_time(Duration::from_millis(150))
        .sample_size(20)
        .nresamples(2000);
    let mut group = c.benchmark_group(format!("{}-{}", path.rsplit('/').next().unwrap(), shape));
    group.sampling_mode(SamplingMode::Flat);
    group.throughput(Throughput::Bytes(a.len() as u64));
    group.bench_function("first", |b| b.iter(chunk));
    group.bench_function("edit", |ben| ben.iter(|| chunk_text(black_box(&b), &cfg)));
    group.bench_function("plan", |b| b.iter(plan));
    group.bench_function("execute", |b| b.iter(|| execute(&p)));
    group.bench_function("diff", |b| b.iter(diff));
    group.bench_function("raw", |b| b.iter(|| write(false)));
    group.bench_function("zstd", |b| b.iter(|| write(true)));
    group.finish();
    println!(
        "{}",
        json!({"fresh":fresh,"total":bytes(&edited),"raw":stored(false),"zstd":stored(true),
        "raw_cpu":cpu_ns(||write(false)),"zstd_cpu":cpu_ns(||write(true)),
        "trees":trees,"manifest":serde_json::to_vec(&new).unwrap().len(),"loaded":bodies.len(),
        "read_bytes":bodies.values().map(Vec::len).sum::<usize>()})
    );
}
