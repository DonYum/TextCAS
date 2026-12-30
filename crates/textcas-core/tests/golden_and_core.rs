use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;
use textcas_core::{
    chunk_text, execute_diff, format_unified_diff, hash_str, plan_diff, reconstruct_text,
    required_chunk_hashes, validate_rfc3339_timestamp, verify_manifest_integrity, ChunkConfig,
    ChunkHash, ChunkStrategy, CoreError, DiffLineKind, HashAlg, Manifest, ManifestEntry,
    SCHEMA_VERSION,
};

#[derive(Debug, Deserialize)]
struct GoldenFile {
    spec_version: String,
    schema: u32,
    default_inline_threshold: usize,
    reconstruct_vectors: Vec<ReconstructVector>,
    diff_vectors: Vec<DiffVector>,
    reserved_tree_vector: ReservedTreeVector,
    invalid_vectors: Vec<InvalidVector>,
}

#[derive(Debug, Deserialize)]
struct InvalidVector {
    name: String,
    manifest: Manifest,
}

#[derive(Debug, Deserialize)]
struct ReconstructVector {
    name: String,
    expected_text: String,
    manifest: Manifest,
    chunks: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct DiffVector {
    name: String,
    old_manifest: Manifest,
    new_manifest: Manifest,
    expected_required_hashes: Vec<String>,
    expected_skipped_chunks: usize,
    changed_chunks_only: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct ReservedTreeVector {
    name: String,
    manifest: Manifest,
}

fn load_golden_vectors() -> GoldenFile {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../spec/vectors/v1-golden-vectors.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read golden vectors at {}: {}", path.display(), e));
    serde_json::from_str(&raw).expect("valid golden vector JSON")
}

fn to_chunk_map(raw: &HashMap<String, String>) -> HashMap<ChunkHash, Vec<u8>> {
    raw.iter()
        .map(|(k, v)| (ChunkHash::parse(k).unwrap(), v.as_bytes().to_vec()))
        .collect()
}

#[test]
fn golden_vectors_reconstruct_verify_and_chunk_match() {
    let golden = load_golden_vectors();
    assert_eq!(golden.spec_version, "0.1");
    assert_eq!(golden.schema, SCHEMA_VERSION);

    let cfg = ChunkConfig {
        inline_threshold: golden.default_inline_threshold,
        strategy: ChunkStrategy::MarkdownSemantic,
        hash_alg: HashAlg::Sha256,
    };

    for vec in &golden.reconstruct_vectors {
        let chunks = to_chunk_map(&vec.chunks);
        let reconstructed = reconstruct_text(&vec.manifest, &chunks)
            .unwrap_or_else(|e| panic!("vector '{}' reconstruct failed: {}", vec.name, e));
        assert_eq!(
            reconstructed, vec.expected_text,
            "vector '{}' text mismatch",
            vec.name
        );

        let report = verify_manifest_integrity(&vec.manifest, &chunks)
            .unwrap_or_else(|e| panic!("vector '{}' verify failed: {}", vec.name, e));
        assert_eq!(report.total_bytes, vec.expected_text.len() as u64);

        // Verify re-chunking produces the exact same canonical entries & hashes.
        let rechunked = chunk_text(&vec.expected_text, &cfg);
        assert_eq!(
            rechunked.entries, vec.manifest.entries,
            "vector '{}' re-chunked entries differ",
            vec.name
        );
        assert_eq!(rechunked.content_hash, vec.manifest.content_hash);
        assert_eq!(rechunked.total_bytes, vec.manifest.total_bytes);
    }
}

#[test]
fn golden_vectors_two_stage_diff_skips_unchanged_chunks() {
    let golden = load_golden_vectors();

    for vec in &golden.diff_vectors {
        let plan = plan_diff(&vec.old_manifest, &vec.new_manifest)
            .unwrap_or_else(|e| panic!("diff vector '{}' plan failed: {}", vec.name, e));

        let actual_required: Vec<String> = plan
            .required_hashes()
            .iter()
            .map(|h| h.as_str().to_string())
            .collect();
        assert_eq!(
            actual_required, vec.expected_required_hashes,
            "diff vector '{}' required hashes mismatch",
            vec.name
        );
        assert_eq!(
            plan.stats.skipped_chunks, vec.expected_skipped_chunks,
            "diff vector '{}' skipped chunk count mismatch",
            vec.name
        );

        // Crucial proof of Stage-1 skipping: `changed_chunks_only` does NOT contain
        // the unchanged chunks, yet Stage-2 succeeds completely!
        let changed_only = to_chunk_map(&vec.changed_chunks_only);
        let result = execute_diff(&vec.old_manifest, &vec.new_manifest, &plan, &changed_only)
            .unwrap_or_else(|e| panic!("diff vector '{}' execute failed: {}", vec.name, e));

        assert!(!result.stats.is_identical);
        assert_eq!(result.stats.skipped_chunks, vec.expected_skipped_chunks);
        assert_eq!(result.stats.loaded_chunks, vec.expected_required_hashes.len());
        assert_eq!(result.hunks.len(), 1);
        assert!(result.hunks[0]
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Delete));
        assert!(result.hunks[0]
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Insert));

        let rendered = format_unified_diff(&result);
        assert!(rendered.contains("skipped_chunks=2"));
        assert!(rendered.contains("loaded_chunks=2"));
    }
}

#[test]
fn golden_reserved_tree_entry_parses_and_rejects_cleanly() {
    let golden = load_golden_vectors();
    let manifest = &golden.reserved_tree_vector.manifest;
    assert_eq!(
        golden.reserved_tree_vector.name,
        "reserved_tree_entry_parses_but_rejected_in_v01"
    );
    assert!(manifest.validate_structure().is_ok());
    assert_eq!(
        required_chunk_hashes(manifest),
        Err(CoreError::UnsupportedEntryType("tree"))
    );
    assert_eq!(
        reconstruct_text(manifest, &HashMap::new()),
        Err(CoreError::UnsupportedEntryType("tree"))
    );
    assert_eq!(
        plan_diff(manifest, manifest),
        Err(CoreError::UnsupportedEntryType("tree"))
    );
}

#[test]
fn lossless_roundtrip_across_edge_cases_and_strategies() {
    let repeated_long = "重复长段落内容用于验证单文档内相同内容块自动去重。".repeat(20) + "\n\n";
    let cases = [
        "",
        " ",
        "\n\n\n",
        "\r\n\r\nhello\r\nworld",
        "# Title without trailing newline",
        "   leading spaces\n\n<<3324b119791196463aed7b77e50426cb>>\n\n",
        "Emoji 🚀🔥🎉 and 中文 mixed with `inline code`\n\n| A | B |\n|---|---|\n| 1 | 2 |\n",
        "[ref]: https://example.com\n\nParagraph using [ref].\n",
        &format!("# Section\n\n{0}{0}End.\n", repeated_long),
    ];

    let configs = [
        ChunkConfig::default(),
        ChunkConfig {
            inline_threshold: 0,
            strategy: ChunkStrategy::MarkdownSemantic,
            hash_alg: HashAlg::Sha256,
        },
        ChunkConfig {
            inline_threshold: usize::MAX,
            strategy: ChunkStrategy::MarkdownSemantic,
            hash_alg: HashAlg::Sha256,
        },
        ChunkConfig {
            inline_threshold: 64,
            strategy: ChunkStrategy::BlankLineParagraph,
            hash_alg: HashAlg::Sha256,
        },
    ];

    for text in &cases {
        for cfg in &configs {
            let chunked = chunk_text(text, cfg);
            let manifest = Manifest {
                schema: SCHEMA_VERSION,
                hash_alg: cfg.hash_alg,
                scope_id: "scope-rt".to_string(),
                doc_id: "doc-rt".to_string(),
                version: 1,
                parent_version: None,
                restored_from: None,
                created_at: "2026-12-30T09:00:00Z".to_string(),
                author: None,
                message: None,
                total_bytes: chunked.total_bytes,
                content_hash: chunked.content_hash.clone(),
                entries: chunked.entries,
            };
            let map: HashMap<ChunkHash, Vec<u8>> = chunked
                .chunks
                .into_iter()
                .map(|c| (c.hash, c.bytes))
                .collect();

            let out = reconstruct_text(&manifest, &map).expect("lossless reconstruct");
            assert_eq!(&out, text);
        }
    }

    // Verify duplicate long paragraph produces 2 chunk entries referencing 1 unique chunk.
    let dup_doc = format!("# Dup\n\n{0}{0}", repeated_long);
    let chunked = chunk_text(&dup_doc, &ChunkConfig::default());
    let chunk_entry_count = chunked
        .entries
        .iter()
        .filter(|e| matches!(e, ManifestEntry::Chunk { .. }))
        .count();
    assert_eq!(chunk_entry_count, 2);
    assert_eq!(chunked.chunks.len(), 1);
}

#[test]
fn detects_tampered_chunk_and_cross_threshold_identical_diff() {
    let text = format!("# Header\n\n{}\n", "a".repeat(300));
    let c1 = chunk_text(
        &text,
        &ChunkConfig {
            inline_threshold: 256,
            ..Default::default()
        },
    );
    let c2 = chunk_text(
        &text,
        &ChunkConfig {
            inline_threshold: 1024,
            ..Default::default()
        },
    );

    let m1 = Manifest {
        schema: SCHEMA_VERSION,
        hash_alg: HashAlg::Sha256,
        scope_id: "s1".to_string(),
        doc_id: "d1".to_string(),
        version: 1,
        parent_version: None,
        restored_from: None,
        created_at: "2026-12-30T09:00:00Z".to_string(),
        author: None,
        message: None,
        total_bytes: c1.total_bytes,
        content_hash: c1.content_hash.clone(),
        entries: c1.entries,
    };
    let m2 = Manifest {
        version: 2,
        parent_version: Some(1),
        total_bytes: c2.total_bytes,
        content_hash: c2.content_hash,
        entries: c2.entries,
        ..m1.clone()
    };

    // Identical content across different inline thresholds skips all chunk loads.
    let plan = plan_diff(&m1, &m2).unwrap();
    assert!(plan.stats.is_identical);
    assert!(plan.required_hashes.is_empty());

    // Tampered chunk bytes trigger HashMismatch.
    let mut bad_chunks = HashMap::new();
    let chunk_hash = c1.chunks[0].hash.clone();
    let mut bad_bytes = c1.chunks[0].bytes.clone();
    bad_bytes[0] = b'b';
    bad_chunks.insert(chunk_hash.clone(), bad_bytes);

    let err = reconstruct_text(&m1, &bad_chunks).unwrap_err();
    assert!(matches!(err, CoreError::HashMismatch { expected, .. } if expected == chunk_hash));

    // Invalid hash format rejected on parse.
    assert!(ChunkHash::parse("not-a-hash").is_err());
    assert_eq!(
        hash_str(HashAlg::Sha256, "").as_str(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn golden_invalid_vectors_identity_and_timestamp_validation() {
    let golden = load_golden_vectors();
    assert!(!golden.invalid_vectors.is_empty());

    for vec in &golden.invalid_vectors {
        assert!(
            vec.manifest.validate_structure().is_err(),
            "expected invalid vector '{}' to fail validate_structure()",
            vec.name
        );
    }

    // Optional parent_version omitted on v2 remains valid for schema compatibility.
    let base = &golden.reconstruct_vectors[1].manifest;
    let mut v2_omitted_parent = base.clone();
    v2_omitted_parent.version = 2;
    v2_omitted_parent.parent_version = None;
    assert!(v2_omitted_parent.validate_structure().is_ok());

    // v1 cannot carry parent_version or restored_from.
    let mut v1_with_parent = base.clone();
    v1_with_parent.parent_version = Some(1);
    assert!(matches!(
        v1_with_parent.validate_structure(),
        Err(CoreError::InvalidParentVersion {
            version: 1,
            parent_version: 1
        })
    ));
    let mut v1_with_restore = base.clone();
    v1_with_restore.restored_from = Some(1);
    assert!(matches!(
        v1_with_restore.validate_structure(),
        Err(CoreError::InvalidRestoredFrom {
            version: 1,
            restored_from: 1
        })
    ));

    // Identity mismatch detection.
    assert!(matches!(
        base.validate_identity("wrong-scope", &base.doc_id, Some(base.version)),
        Err(CoreError::ManifestIdentityMismatch {
            field: "scope_id",
            ..
        })
    ));
    assert!(matches!(
        base.validate_identity(&base.scope_id, "wrong-doc", Some(base.version)),
        Err(CoreError::ManifestIdentityMismatch {
            field: "doc_id",
            ..
        })
    ));
    assert!(matches!(
        base.validate_identity(&base.scope_id, &base.doc_id, Some(99)),
        Err(CoreError::ManifestIdentityMismatch {
            field: "version",
            ..
        })
    ));

    // Timestamp validation edge cases.
    assert!(validate_rfc3339_timestamp("2024-02-29T23:59:59Z").is_ok());
    assert!(validate_rfc3339_timestamp("2026-12-30T09:00:00.123456+08:00").is_ok());
    assert!(validate_rfc3339_timestamp("2023-02-29T00:00:00Z").is_err());
    assert!(validate_rfc3339_timestamp("2026-13-01T00:00:00Z").is_err());
    assert!(validate_rfc3339_timestamp("bad-date").is_err());
}

#[test]
fn interop_vectors_match_writer_and_policy_independent_reader() {
    #[derive(Deserialize)]
    struct Case {
        strategy: String,
        inline_threshold: usize,
        #[serde(flatten)]
        vector: ReconstructVector,
    }
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../../../spec/vectors/v1-interop.json")).unwrap();
    for case in cases {
        let v = case.vector;
        let cfg = ChunkConfig {
            inline_threshold: case.inline_threshold,
            strategy: match case.strategy.as_str() {
                "markdown" => ChunkStrategy::MarkdownSemantic,
                "paragraph" => ChunkStrategy::BlankLineParagraph,
                _ => panic!("unknown policy for {}", v.name),
            },
            ..Default::default()
        };
        let chunks = to_chunk_map(&v.chunks);
        verify_manifest_integrity(&v.manifest, &chunks).unwrap();
        assert_eq!(
            reconstruct_text(&v.manifest, &chunks).unwrap(),
            v.expected_text
        );
        let written = chunk_text(&v.expected_text, &cfg);
        assert_eq!(written.entries, v.manifest.entries, "{}", v.name);
        assert_eq!(written.content_hash, v.manifest.content_hash);
        assert_eq!(written.chunks.len(), chunks.len());
        for c in written.chunks {
            assert_eq!(chunks[&c.hash], c.bytes);
        }
    }
}
