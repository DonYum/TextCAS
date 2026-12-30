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
