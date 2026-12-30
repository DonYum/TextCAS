use crate::gc::{config, sweep};
use serde_json::json;
use std::{sync::Arc, time::Instant};
use textcas_core::chunk_text;
use textcas_store::*;
use tokio::sync::Barrier;

fn expected(v: u64) -> SaveOptions {
    SaveOptions {
        expected_version: Some(v),
        ..Default::default()
    }
}

fn body(i: usize, round: usize) -> String {
    // The first two fresh chunks occur in opposite orders on adjacent docs.
    let a = format!("A{round:0510}\n\n");
    let b = format!("B{round:0510}\n\n");
    let tail = format!("writer-{i}-{round}");
    if i % 2 == 0 {
        a + &b + &tail
    } else {
        b + &a + &tail
    }
}

pub async fn run<S: ManifestStore + ChunkStore + MaintenanceStore + Clone + 'static>(
    store: S,
    mode: &str,
) {
    let cas = TextCas::new(store.clone(), store.clone()).with_chunk_config(config());
    if mode == "history" {
        let mut times = Vec::new();
        let prefix = "immutable\n".repeat(100) + "\n";
        let start = Instant::now();
        for i in 0..1000 {
            let text = format!("{prefix}{i:04}");
            let t = Instant::now();
            let saved = cas
                .save_version(mode, "file", &text, expected(i))
                .await
                .unwrap();
            times.push(t.elapsed().as_nanos() as u64);
            assert_eq!(saved.manifest.version, i + 1);
        }
        let elapsed = start.elapsed().as_secs_f64();
        for i in 0..1000 {
            let read = cas.get_version(mode, "file", i + 1).await.unwrap();
            assert_eq!(read.text, format!("{prefix}{i:04}"));
        }
        let stats = store.chunk_stats(mode).await.unwrap();
        println!(
            "{}",
            json!({"times":times,"elapsed":elapsed,"verified":1000,"stats":stats})
        );
        return;
    }
    let gc = mode == "race";
    assert!(gc || mode == "mixed");
    let scope = if gc { "race" } else { "mixed" };
    const DOCS: usize = 8;
    let rounds = if gc { 20 } else { 80 };
    let orphan = "standalone";
    if gc {
        let chunks = chunk_text(orphan, &config()).chunks;
        store.put_chunks(scope, &chunks).await.unwrap();
        cas.save_version("other", "control", orphan, expected(0))
            .await
            .unwrap();
    }
    for d in 0..DOCS {
        cas.save_version(scope, &format!("doc{d}"), "seed", expected(0))
            .await
            .unwrap();
    }
    // Two writers per document read the same expected version. A barrier per
    // round ensures a deterministic single winner, even on a serialized store.
    let barrier = Arc::new(Barrier::new(DOCS * 2 + usize::from(gc)));
    let mut tasks = vec![];
    let start = Instant::now();
    for i in 0..DOCS * 2 {
        let client = cas.clone();
        let sync = barrier.clone();
        tasks.push(tokio::spawn(async move {
            let doc = format!("doc{}", i % DOCS);
            let mut results = Vec::new();
            for round in 1..=rounds {
                sync.wait().await;
                let t = Instant::now();
                let old = client.get_latest(scope, &doc).await.unwrap();
                let read = t.elapsed().as_nanos() as u64;
                assert_eq!(old.manifest.version, round as u64);
                let text = body(i, round);
                sync.wait().await;
                let t = Instant::now();
                let result = client
                    .save_version(scope, &doc, &text, expected(old.manifest.version))
                    .await;
                let write = t.elapsed().as_nanos() as u64;
                let won = match result {
                    Ok(saved) => {
                        assert_eq!(saved.manifest.version, round as u64 + 1);
                        true
                    }
                    Err(StoreError::VersionConflict {
                        expected, actual, ..
                    }) if expected == round as u64 && actual == expected + 1 => false,
                    other => panic!("unexpected write {other:?}"),
                };
                results.push((read, write, won));
            }
            (i, results)
        }));
    }
    let mut gc_times = vec![];
    let mut reclaimed = 0;
    if gc {
        for _ in 0..rounds {
            barrier.wait().await;
            barrier.wait().await;
            let t = Instant::now();
            let report = cas.gc(scope, sweep()).await.unwrap();
            gc_times.push(t.elapsed().as_nanos() as u64);
            reclaimed += report.reclaimed_chunks;
        }
    }
    let mut reads = vec![];
    let mut writes = vec![];
    let mut conflicts = vec![];
    let mut wins = vec![];
    for task in tasks {
        let (i, results) = task.await.unwrap();
        for (r, (read, write, won)) in results.into_iter().enumerate() {
            reads.push(read);
            if won {
                writes.push(write);
                wins.push((i, r + 1));
            } else {
                conflicts.push(write);
            }
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    assert_eq!(writes.len(), rounds * DOCS);
    assert_eq!(conflicts.len(), writes.len());
    if gc {
        reclaimed += cas.gc(scope, sweep()).await.unwrap().reclaimed_chunks;
        assert_eq!(reclaimed, 1);
        assert_eq!(
            cas.get_latest("other", "control").await.unwrap().text,
            orphan
        );
    }
    for (i, r) in wins {
        let got = cas
            .get_version(scope, &format!("doc{}", i % DOCS), r as u64 + 1)
            .await
            .unwrap();
        assert_eq!(got.text, body(i, r));
    }
    for d in 0..DOCS {
        let doc = format!("doc{d}");
        assert_eq!(cas.get_version(scope, &doc, 1).await.unwrap().text, "seed");
        assert_eq!(
            cas.list_versions(scope, &doc).await.unwrap().len(),
            rounds + 1
        );
    }
    println!(
        "{}",
        json!({"reads":reads,"writes":writes,"conflicts":conflicts,"elapsed":elapsed,
        "gc":gc_times,"reclaimed":reclaimed,"verified":DOCS*(rounds+1)})
    );
}
