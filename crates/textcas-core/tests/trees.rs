use serde::Deserialize;
use std::collections::HashMap;
use textcas_core::*;

#[derive(Deserialize)]
struct Fixture {
    text: String,
    blobs: HashMap<ChunkHash, String>,
    cases: Vec<Case>,
}
#[derive(Deserialize)]
struct Case {
    name: String,
    manifest: Manifest,
    error: Option<String>,
    overrides: HashMap<ChunkHash, String>,
}

#[test]
fn tree_vectors() {
    let fixtures: Fixture =
        serde_json::from_str(include_str!("../../../spec/vectors/v1-trees.json")).unwrap();
    for case in fixtures.cases {
        let map = fixtures
            .blobs
            .clone()
            .into_iter()
            .chain(case.overrides)
            .map(|(h, s)| (h, s.into_bytes()))
            .collect();
        let result = reconstruct_text(&case.manifest, &map);
        let verified = verify_manifest_integrity(&case.manifest, &map);
        match case.error {
            None => {
                assert_eq!(result.unwrap(), fixtures.text);
                let report = verified.unwrap();
                assert_eq!(report.unique_chunks_verified, 4);
                assert_eq!(report.chunk_entries, 4);
            }
            Some(expected) => {
                let err = result.unwrap_err();
                assert_eq!(verified.unwrap_err(), err);
                let kind = match err {
                    CoreError::HashMismatch { .. } => "hash",
                    CoreError::SizeMismatch { .. } => "size",
                    CoreError::InvalidTree(_) => "tree",
                    _ => panic!("{}: {err}", case.name),
                };
                assert_eq!(kind, expected, "{}", case.name);
            }
        }
    }
}

#[test]
fn utf8_and_opt_in_boundaries() {
    let text = "中文✅a\r\n".repeat(1500);
    let base = ChunkConfig {
        strategy: ChunkStrategy::BlankLineParagraph,
        ..Default::default()
    };
    assert!(!chunk_text(&text, &base).entries[0].is_tree());
    for limit in [1, 5, 1023, 1024, 2049, text.len() - 1, text.len()] {
        let cfg = ChunkConfig {
            max_chunk_bytes: Some(limit),
            ..base
        };
        let doc = chunk_text(&text, &cfg);
        assert_eq!(doc.entries[0].is_tree(), limit < text.len());
        let map: HashMap<_, _> = doc.chunks.into_iter().map(|c| (c.hash, c.bytes)).collect();
        let m = Manifest {
            schema: 1,
            scope_id: "s".into(),
            doc_id: "d".into(),
            version: 1,
            parent_version: None,
            restored_from: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            author: None,
            message: None,
            hash_alg: cfg.hash_alg,
            total_bytes: doc.total_bytes,
            content_hash: doc.content_hash,
            entries: doc.entries,
        };
        assert_eq!(reconstruct_text(&m, &map).unwrap(), text);
        let mut stack = m.entries;
        while let Some(e) = stack.pop() {
            match &e {
                ManifestEntry::Tree { hash, .. } => {
                    stack.extend(tree::children(cfg.hash_alg, &e, &map[hash]).unwrap())
                }
                ManifestEntry::Chunk { size, .. } => assert!(*size <= limit.max(4) as u64),
                _ => panic!(),
            }
        }
    }
}

fn version(entries: Vec<ManifestEntry>, text: &str) -> Manifest {
    Manifest {
        schema: 1,
        scope_id: "s".into(),
        doc_id: "d".into(),
        version: 1,
        parent_version: None,
        restored_from: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        author: None,
        message: None,
        hash_alg: HashAlg::Sha256,
        total_bytes: text.len() as u64,
        content_hash: hash_str(HashAlg::Sha256, text),
        entries,
    }
}

#[test]
fn repeated_draft_subtree_needs_no_stored_bytes() {
    let cfg = ChunkConfig {
        max_chunk_bytes: Some(1024),
        strategy: ChunkStrategy::BlankLineParagraph,
        ..Default::default()
    };
    let block = format!("{}\n\n", "a".repeat(2048));
    let draft = block.repeat(2);
    let base = format!("{block}old");
    let old = version(chunk_text(&base, &cfg).entries, &base);
    let plan = plan_diff_against_text(&old, &draft, &cfg).unwrap();
    let empty = HashMap::new();
    assert_eq!(
        plan.missing_hashes(cfg.hash_alg, &empty).unwrap(),
        Vec::<ChunkHash>::new()
    );
    let result =
        execute_diff_against_text(&old, &draft, &plan, &empty, &DiffOptions::default()).unwrap();
    assert_eq!(result.stats.loaded_chunks, 0);
    assert_eq!(result.hunks[0].old_byte_range.start, block.len() as u64);
}

#[test]
fn shared_tree_at_depth_limit_expands_only_changed_copy() {
    let alg = HashAlg::Sha256;
    let mut map = HashMap::new();
    let hash = hash_str(alg, "a\n");
    map.insert(hash.clone(), b"a\n".to_vec());
    let mut entry = ManifestEntry::Chunk { hash, size: 2 };
    for depth in 1..=tree::MAX_TREE_DEPTH {
        let bytes = format!(
            r#"{{"depth":{depth},"entries":[{}]}}"#,
            serde_json::to_string(&entry).unwrap()
        )
        .into_bytes();
        let hash = hash_bytes(alg, &bytes);
        map.insert(hash.clone(), bytes);
        entry = ManifestEntry::Tree {
            hash,
            size: 2,
            depth: Some(depth),
        };
    }
    let old = version(
        vec![entry.clone(), ManifestEntry::Inline { text: "b\n".into() }],
        "a\nb\n",
    );
    let new = version(vec![entry.clone(), entry], "a\na\n");
    assert_eq!(reconstruct_text(&new, &map).unwrap(), "a\na\n");
    for (a, b) in [(&old, &new), (&new, &old)] {
        let plan = plan_diff(a, b).unwrap();
        let mut fetched = HashMap::new();
        for _ in 0..=tree::MAX_TREE_DEPTH {
            let need = plan.missing_hashes(alg, &fetched).unwrap();
            assert_eq!(need.len(), 1);
            fetched.insert(need[0].clone(), map[&need[0]].clone());
        }
        assert!(plan.missing_hashes(alg, &fetched).unwrap().is_empty());
        let result = execute_diff(a, b, &plan, &fetched).unwrap();
        assert_eq!(result.hunks[0].old_byte_range, 2..4);
        assert_eq!(result.stats.skipped_chunks, 1);
    }
}

#[test]
fn leaf_containing_node_json_does_not_expand_unchanged_tree() {
    let cfg = ChunkConfig {
        max_chunk_bytes: Some(1024),
        ..Default::default()
    };
    let text = format!("{}\n\n", "a".repeat(2048));
    let doc = chunk_text(&text, &cfg);
    let ManifestEntry::Tree { hash, .. } = &doc.entries[0] else {
        panic!()
    };
    let bytes = &doc.chunks.iter().find(|c| &c.hash == hash).unwrap().bytes;
    let json = std::str::from_utf8(bytes).unwrap();
    let mut entries = doc.entries.clone();
    entries.push(ManifestEntry::Chunk {
        hash: hash.clone(),
        size: bytes.len() as u64,
    });
    let old = version(entries, &format!("{text}{json}"));
    let new = version(doc.entries.clone(), &text);
    let plan = plan_diff(&old, &new).unwrap();
    let map = HashMap::from([(hash.clone(), bytes.clone())]);
    assert!(plan.missing_hashes(cfg.hash_alg, &map).unwrap().is_empty());
    let result = execute_diff(&old, &new, &plan, &map).unwrap();
    assert_eq!(result.stats.loaded_chunks, 1);
    assert_eq!(result.hunks[0].old_entry_range, 1..2);
}

#[test]
fn contradictory_inline_bytes_cannot_be_skipped_by_either_diff() {
    let left = ManifestEntry::Inline {
        text: "left".into(),
    };
    let m = version(vec![left], "east");
    let other = version(
        vec![ManifestEntry::Inline {
            text: "east".into(),
        }],
        "east",
    );
    assert!(plan_diff(&m, &other).is_err());
    let cfg = ChunkConfig {
        inline_threshold: 0,
        ..Default::default()
    };
    assert!(plan_diff_against_text(&m, "east", &cfg).is_err());
}
