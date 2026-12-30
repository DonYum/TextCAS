//! Single-threaded attribution harness. The setup is identical for every operation.
use std::{fs, hint::black_box, time::Instant};
use textcas_core::{ChunkConfig, ChunkStrategy, DiffOptions};
use textcas_store::{ChunkStore, CompressedChunkStore, InMemoryStore, TextCas};

#[no_mangle]
#[inline(never)]
fn measured_operation(f: &mut dyn FnMut()) {
    f();
    black_box(());
}

fn run(store: InMemoryStore, chunks: impl ChunkStore, args: &[String]) {
    let a = fs::read_to_string(&args[1]).unwrap();
    let b = fs::read_to_string(format!("{}.edit", args[1])).unwrap();
    let cfg = ChunkConfig {
        strategy: ChunkStrategy::BlankLineParagraph,
        inline_threshold: 0,
        max_chunk_bytes: Some(2048),
        ..Default::default()
    };
    let opts = DiffOptions {
        context_lines: Some(3),
        inline_diff: true,
    };
    let cas = TextCas::new(store, chunks).with_chunk_config(cfg);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for body in [&a, &b] {
        rt.block_on(cas.save_version("s", "d", body, Default::default()))
            .unwrap();
    }
    let n: usize = args[4].parse().unwrap();
    let mut elapsed = Vec::with_capacity(n);
    for _ in 0..n {
        let now = Instant::now();
        measured_operation(&mut || match args[3].as_str() {
            "open" => {
                black_box(rt.block_on(cas.get_version("s", "d", 2)).unwrap());
            }
            "save" => {
                black_box(
                    rt.block_on(cas.save_version("s", "d", &b, Default::default()))
                        .unwrap(),
                );
            }
            "draft" => {
                black_box(
                    rt.block_on(cas.diff_against_text("s", "d", Some(1), &b, &opts))
                        .unwrap(),
                );
            }
            "diff" => {
                black_box(
                    rt.block_on(cas.diff_with_options("s", "d", 1, 2, &opts))
                        .unwrap(),
                );
            }
            "idle" => {}
            _ => panic!("unknown operation"),
        });
        elapsed.push(now.elapsed().as_nanos() as u64);
    }
    println!("{elapsed:?}");
}
fn main() {
    let args: Vec<_> = std::env::args().collect();
    let store = InMemoryStore::new();
    match args[2].as_str() {
        "raw" => run(store.clone(), store, &args),
        "zstd" => run(store.clone(), CompressedChunkStore::new(store), &args),
        _ => panic!("unknown codec"),
    }
}
