use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;
use textcas_core::{
    chunk_text, execute_diff, execute_diff_against_text, execute_diff_with_options,
    format_unified_diff, hash_str, plan_diff, plan_diff_against_text, reconstruct_text,
    required_chunk_hashes, validate_rfc3339_timestamp, verify_manifest_integrity, ChunkConfig,
    ChunkHash, ChunkStrategy, CoreError, DiffLineKind, DiffOptions, HashAlg, InlineSpanKind,
    Manifest, ManifestEntry, SCHEMA_VERSION,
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
    #[serde(default)]
    enhanced_diff_vectors: Vec<EnhancedDiffVector>,
    #[serde(default)]
    draft_diff_vectors: Vec<DraftDiffVector>,
}

#[derive(Debug, Deserialize)]
struct EnhancedDiffVector {
    name: String,
    old_manifest: Manifest,
    new_manifest: Manifest,
    options: DiffOptions,
    expected_hunk_headers: Vec<String>,
    expected_unified_substrings: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DraftDiffVector {
    name: String,
    base_manifest: Manifest,
    draft_text: String,
    expected_required_hashes: Vec<String>,
    expected_skipped_chunks: usize,
    changed_chunks_only: HashMap<String, String>,
    expected_old_start_line: usize,
    expected_new_start_line: usize,
    expected_unified_substrings: Vec<String>,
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
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/vectors/v1-golden-vectors.json");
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
        max_chunk_bytes: None,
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
        assert_eq!(
            result.stats.loaded_chunks,
            vec.expected_required_hashes.len()
        );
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
fn golden_reserved_tree_requires_payload_only_for_reconstruction() {
    let golden = load_golden_vectors();
    let manifest = &golden.reserved_tree_vector.manifest;
    assert_eq!(
        golden.reserved_tree_vector.name,
        "reserved_tree_entry_parses_but_rejected_in_v01"
    );
    assert!(manifest.validate_structure().is_ok());
    assert_eq!(required_chunk_hashes(manifest).unwrap().len(), 1);
    assert!(matches!(
        reconstruct_text(manifest, &HashMap::new()),
        Err(CoreError::MissingChunk { .. })
    ));
    assert!(plan_diff(manifest, manifest)
        .unwrap()
        .required_hashes()
        .is_empty());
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
            max_chunk_bytes: None,
            inline_threshold: 0,
            strategy: ChunkStrategy::MarkdownSemantic,
            hash_alg: HashAlg::Sha256,
        },
        ChunkConfig {
            max_chunk_bytes: None,
            inline_threshold: usize::MAX,
            strategy: ChunkStrategy::MarkdownSemantic,
            hash_alg: HashAlg::Sha256,
        },
        ChunkConfig {
            max_chunk_bytes: None,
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
            max_chunk_bytes: None,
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

fn make_manifest(
    version: u64,
    text: &str,
    cfg: &ChunkConfig,
) -> (Manifest, HashMap<ChunkHash, Vec<u8>>) {
    let chunked = chunk_text(text, cfg);
    let manifest = Manifest {
        schema: SCHEMA_VERSION,
        hash_alg: cfg.hash_alg,
        scope_id: "scope-diff".to_string(),
        doc_id: "doc-diff.md".to_string(),
        version,
        parent_version: if version > 1 { Some(version - 1) } else { None },
        restored_from: None,
        created_at: "2026-12-30T10:00:00Z".to_string(),
        author: Some("tester".to_string()),
        message: None,
        total_bytes: chunked.total_bytes,
        content_hash: chunked.content_hash,
        entries: chunked.entries,
    };
    let map = chunked
        .chunks
        .into_iter()
        .map(|c| (c.hash, c.bytes))
        .collect();
    (manifest, map)
}

#[test]
fn golden_enhanced_diff_and_draft_diff_vectors() {
    let golden = load_golden_vectors();
    assert!(!golden.enhanced_diff_vectors.is_empty());
    assert!(!golden.draft_diff_vectors.is_empty());

    let cfg = ChunkConfig {
        max_chunk_bytes: None,
        inline_threshold: golden.default_inline_threshold,
        strategy: ChunkStrategy::MarkdownSemantic,
        hash_alg: HashAlg::Sha256,
    };

    for vec in &golden.enhanced_diff_vectors {
        let plan = plan_diff(&vec.old_manifest, &vec.new_manifest)
            .unwrap_or_else(|e| panic!("enhanced vector '{}' plan failed: {}", vec.name, e));
        let result = execute_diff_with_options(
            &vec.old_manifest,
            &vec.new_manifest,
            &plan,
            &HashMap::new(),
            &vec.options,
        )
        .unwrap_or_else(|e| panic!("enhanced vector '{}' execute failed: {}", vec.name, e));

        assert_eq!(result.new_version, Some(vec.new_manifest.version));
        assert_eq!(result.new_label, None);
        assert_eq!(result.hunks.len(), vec.expected_hunk_headers.len());

        // Verify every inline span partitions the line cleanly at valid UTF-8 boundaries.
        for hunk in &result.hunks {
            for line in &hunk.lines {
                if !line.inline_spans.is_empty() {
                    let mut reconstructed = String::new();
                    let mut prev_end = 0usize;
                    for span in &line.inline_spans {
                        assert_eq!(span.byte_range.start, prev_end);
                        assert!(span.byte_range.start < span.byte_range.end);
                        assert!(line.text.is_char_boundary(span.byte_range.start));
                        assert!(line.text.is_char_boundary(span.byte_range.end));
                        reconstructed.push_str(&line.text[span.byte_range.clone()]);
                        prev_end = span.byte_range.end;
                    }
                    assert_eq!(reconstructed, line.text);
                }
            }
        }

        let unified = format_unified_diff(&result);
        for header in &vec.expected_hunk_headers {
            assert!(
                unified.contains(header),
                "vector '{}' missing header '{}' in:\n{}",
                vec.name,
                header,
                unified
            );
        }
        for needle in &vec.expected_unified_substrings {
            assert!(
                unified.contains(needle),
                "vector '{}' missing '{}' in:\n{}",
                vec.name,
                needle,
                unified
            );
        }
    }

    for vec in &golden.draft_diff_vectors {
        let plan = plan_diff_against_text(&vec.base_manifest, &vec.draft_text, &cfg)
            .unwrap_or_else(|e| panic!("draft vector '{}' plan failed: {}", vec.name, e));

        let actual_required: Vec<String> = plan
            .required_hashes()
            .iter()
            .map(|h| h.as_str().to_string())
            .collect();
        assert_eq!(
            actual_required, vec.expected_required_hashes,
            "draft vector '{}' required hashes mismatch",
            vec.name
        );
        assert_eq!(
            plan.stats.skipped_chunks, vec.expected_skipped_chunks,
            "draft vector '{}' skipped_chunks mismatch",
            vec.name
        );

        let changed_only = to_chunk_map(&vec.changed_chunks_only);
        let opts = DiffOptions {
            context_lines: Some(0),
            inline_diff: true,
        };
        let result = execute_diff_against_text(
            &vec.base_manifest,
            &vec.draft_text,
            &plan,
            &changed_only,
            &opts,
        )
        .unwrap_or_else(|e| panic!("draft vector '{}' execute failed: {}", vec.name, e));

        assert_eq!(result.new_version, None);
        assert_eq!(result.new_label.as_deref(), Some("draft"));
        assert_eq!(result.stats.skipped_chunks, vec.expected_skipped_chunks);
        assert_eq!(
            result.stats.loaded_chunks,
            vec.expected_required_hashes.len()
        );
        assert_eq!(result.hunks.len(), 1);
        assert_eq!(
            result.hunks[0].old_start_line,
            Some(vec.expected_old_start_line)
        );
        assert_eq!(
            result.hunks[0].new_start_line,
            Some(vec.expected_new_start_line)
        );

        let unified = format_unified_diff(&result);
        for needle in &vec.expected_unified_substrings {
            assert!(
                unified.contains(needle),
                "draft vector '{}' missing '{}' in:\n{}",
                vec.name,
                needle,
                unified
            );
        }
    }
}

#[test]
fn mixed_cjk_english_inline_diff_and_no_trailing_newline_cases() {
    let cfg = ChunkConfig::default();

    // Case 1: Only trailing newline removed ("hello world\n" -> "hello world")
    let (m1, c1) = make_manifest(1, "hello world\n", &cfg);
    let (m2, c2) = make_manifest(2, "hello world", &cfg);
    let mut all_chunks = c1;
    all_chunks.extend(c2);
    let plan = plan_diff(&m1, &m2).unwrap();
    let res = execute_diff_with_options(
        &m1,
        &m2,
        &plan,
        &all_chunks,
        &DiffOptions {
            context_lines: Some(3),
            inline_diff: true,
        },
    )
    .unwrap();
    assert_eq!(res.hunks.len(), 1);
    assert_eq!(res.hunks[0].old_start_line, Some(1));
    assert_eq!(res.hunks[0].old_line_count, 1);
    assert_eq!(res.hunks[0].new_start_line, Some(1));
    assert_eq!(res.hunks[0].new_line_count, 1);
    assert_eq!(
        res.hunks[0].lines[0].inline_spans,
        vec![
            textcas_core::InlineSpan {
                kind: InlineSpanKind::Equal,
                byte_range: 0..11,
            },
            textcas_core::InlineSpan {
                kind: InlineSpanKind::Delete,
                byte_range: 11..12,
            },
        ]
    );
    assert_eq!(
        res.hunks[0].lines[1].inline_spans,
        vec![textcas_core::InlineSpan {
            kind: InlineSpanKind::Equal,
            byte_range: 0..11,
        }]
    );
    let unified = format_unified_diff(&res);
    assert!(unified.contains("@@ -1,1 +1,1 @@"));
    assert!(unified.contains("\\ No newline at end of file"));

    // Case 2: Mixed Chinese + English paragraph modification
    let old_p = "TextCAS 核心引擎支持 Markdown 语义切分与 two-stage diff，兼容 rustc 1.75。";
    let new_p = "TextCAS 纯核引擎支持 Markdown 段落切分与 two-stage diff，兼容 rustc 1.75+。";
    let (mp1, _) = make_manifest(1, old_p, &cfg);
    let plan_draft = plan_diff_against_text(&mp1, new_p, &cfg).unwrap();
    let res_draft = execute_diff_against_text(
        &mp1,
        new_p,
        &plan_draft,
        &HashMap::new(),
        &DiffOptions {
            context_lines: None,
            inline_diff: true,
        },
    )
    .unwrap();
    let del_line = &res_draft.hunks[0].lines[0];
    let ins_line = &res_draft.hunks[0].lines[1];
    let del_changed: Vec<&str> = del_line
        .inline_spans
        .iter()
        .filter(|s| s.kind == InlineSpanKind::Delete)
        .map(|s| &del_line.text[s.byte_range.clone()])
        .collect();
    let ins_changed: Vec<&str> = ins_line
        .inline_spans
        .iter()
        .filter(|s| s.kind == InlineSpanKind::Insert)
        .map(|s| &ins_line.text[s.byte_range.clone()])
        .collect();
    assert_eq!(del_changed, vec!["心", "语义"]);
    assert_eq!(ins_changed, vec!["纯", "段落", "+"]);
}

#[test]
fn cross_chunk_modifications_context_folding_and_line_number_fallback() {
    let cfg = ChunkConfig::default();

    // Build a 3-chunk document: chunk0 (unchanged), chunk1 (multi-line code block with 2 distant edits),
    // chunk2 (modified paragraph without trailing newline).
    let unchanged_p =
        "第一段保持完全不变的长文本，用于验证版本间对比时前部未变块零加载与草稿对比行号精确。"
            .repeat(6);
    let mut code_v1 = String::from("```rust\n");
    let mut code_v2 = String::from("```rust\n");
    for i in 1..=14 {
        if i == 2 {
            code_v1.push_str("let mode_v1 = \"legacy\"; // line 2 old\n");
            code_v2.push_str("let mode_v2 = \"enhanced\"; // line 2 new\n");
        } else if i == 13 {
            code_v1.push_str("let retries = 3; // line 13 old\n");
            code_v2.push_str("let retries = 5; // line 13 new\n");
        } else {
            let line = format!("let stable_{:02} = {}; // unchanged context line\n", i, i);
            code_v1.push_str(&line);
            code_v2.push_str(&line);
        }
    }
    code_v1.push_str("```\n\n");
    code_v2.push_str("```\n\n");

    let tail_v1 = format!("尾部段落：{}alpha", "跨块修改验证内容。".repeat(12));
    let tail_v2 = format!("尾部段落：{}beta", "跨块修改验证内容。".repeat(12));

    let doc_v1 = format!("# 标题\n\n{}\n\n{}{}", unchanged_p, code_v1, tail_v1);
    let doc_v2 = format!("# 标题\n\n{}\n\n{}{}", unchanged_p, code_v2, tail_v2);

    let (m1, c1) = make_manifest(1, &doc_v1, &cfg);
    let (m2, c2) = make_manifest(2, &doc_v2, &cfg);

    // 1. Version-to-version diff skipping chunk0:
    // Only required hashes are loaded -> chunk0 is NOT in `only_required`.
    let plan_v = plan_diff(&m1, &m2).unwrap();
    assert_eq!(plan_v.stats.skipped_chunks, 1);
    assert_eq!(plan_v.required_hashes.len(), 4); // 2 old + 2 new across the 2 modified chunks

    let mut only_required = HashMap::new();
    for h in plan_v.required_hashes() {
        if let Some(b) = c1.get(h).or_else(|| c2.get(h)) {
            only_required.insert(h.clone(), b.clone());
        }
    }

    let opts = DiffOptions {
        context_lines: Some(1),
        inline_diff: true,
    };
    let res_v = execute_diff_with_options(&m1, &m2, &plan_v, &only_required, &opts).unwrap();
    // 2 folded hunks inside code block + 1 hunk for tail paragraph = 3 hunks!
    assert_eq!(res_v.hunks.len(), 3);
    assert_eq!(res_v.stats.skipped_chunks, 1);
    assert_eq!(res_v.stats.loaded_chunks, 4);
    assert_eq!(res_v.stats.added_lines, 3);
    assert_eq!(res_v.stats.deleted_lines, 3);
    // Because chunk0 was skipped and not in `only_required`, start lines fall back to None.
    assert_eq!(res_v.hunks[0].old_start_line, None);
    assert_eq!(res_v.hunks[0].new_start_line, None);
    assert_eq!(res_v.hunks[0].old_line_count, 3);
    assert_eq!(res_v.hunks[1].old_line_count, 3);
    // Adjacent changed chunks (code_v1 + tail_v1) form one Changed span, so -U 1 includes
    // the 1 preceding blank context line (line 21) alongside tail_v1 (line 22).
    assert_eq!(res_v.hunks[2].old_line_count, 2);
    let unified_v = format_unified_diff(&res_v);
    assert!(unified_v.contains("@@ bytes -"));
    assert!(unified_v.contains("\\ No newline at end of file"));

    // 2. Draft diff (m1 vs doc_v2):
    // Still skips chunk0 (ZERO load of chunk0!) and requests ONLY the 2 old changed chunks,
    // yet computes exact document line numbers for ALL 3 hunks!
    let plan_d = plan_diff_against_text(&m1, &doc_v2, &cfg).unwrap();
    assert_eq!(plan_d.stats.skipped_chunks, 1);
    assert_eq!(plan_d.required_hashes.len(), 2); // ONLY old changed chunks!

    let mut draft_chunks = HashMap::new();
    for h in plan_d.required_hashes() {
        draft_chunks.insert(h.clone(), c1.get(h).unwrap().clone());
    }
    let res_d = execute_diff_against_text(&m1, &doc_v2, &plan_d, &draft_chunks, &opts).unwrap();
    assert_eq!(res_d.hunks.len(), 3);
    assert_eq!(res_d.stats.skipped_chunks, 1);
    assert_eq!(res_d.stats.loaded_chunks, 2);
    // Line 1: # 标题, 2: blank, 3: unchanged_p, 4: blank, 5: ```rust, 6: stable_01, 7: mode_v1 (changed)
    // With -U 1: hunk 0 covers lines 6..=8 -> @@ -6,3 +6,3 @@
    assert_eq!(res_d.hunks[0].old_start_line, Some(6));
    assert_eq!(res_d.hunks[0].old_line_count, 3);
    assert_eq!(res_d.hunks[0].new_start_line, Some(6));
    assert_eq!(res_d.hunks[0].new_line_count, 3);
    // Line 18 is retries (line 13 of code): -U 1 covers 17..=19 -> @@ -17,3 +17,3 @@
    assert_eq!(res_d.hunks[1].old_start_line, Some(17));
    assert_eq!(res_d.hunks[1].old_line_count, 3);
    // Line 20: ```, 21: blank (context line), 22: tail_v1 (no trailing newline) -> @@ -21,2 +21,2 @@
    assert_eq!(res_d.hunks[2].old_start_line, Some(21));
    assert_eq!(res_d.hunks[2].old_line_count, 2);

    let unified_d = format_unified_diff(&res_d);
    assert!(unified_d.contains("@@ -6,3 +6,3 @@"));
    assert!(unified_d.contains("@@ -17,3 +17,3 @@"));
    assert!(unified_d.contains("@@ -21,2 +21,2 @@"));
    assert!(unified_d.contains("[-alpha-]"));
    assert!(unified_d.contains("{+beta+}"));

    // 3. Identical draft fast-path: ZERO chunks loaded, is_identical=true.
    let plan_same = plan_diff_against_text(&m1, &doc_v1, &cfg).unwrap();
    assert!(plan_same.stats.is_identical);
    assert!(plan_same.required_hashes.is_empty());
    assert_eq!(plan_same.stats.skipped_chunks, 3);
    let res_same =
        execute_diff_against_text(&m1, &doc_v1, &plan_same, &HashMap::new(), &opts).unwrap();
    assert!(res_same.stats.is_identical);
    assert_eq!(res_same.stats.loaded_chunks, 0);
    assert_eq!(res_same.stats.skipped_chunks, 3);
}

#[test]
fn mid_line_boundary_indentation_resolves_full_line_or_falls_back_without_extra_chunk_io() {
    let cfg = ChunkConfig::default();
    let opts_u0 = DiffOptions {
        context_lines: Some(0),
        inline_diff: true,
    };

    // 1. Adding two leading spaces to line 3 ("a\n\nsame\n" -> "a\n\n  same\n"):
    //    Markdown chunker splits after the two spaces, creating a mid-line boundary.
    //    Since the following unchanged entry is inline (available without extra chunk I/O),
    //    both version-to-version diff and draft diff must emit a full line-3 replacement.
    let v1 = "a\n\nsame\n";
    let v2 = "a\n\n  same\n";
    let (m1, _) = make_manifest(1, v1, &cfg);
    let (m2, _) = make_manifest(2, v2, &cfg);

    let plan_v = plan_diff(&m1, &m2).unwrap();
    let res_v = execute_diff_with_options(&m1, &m2, &plan_v, &HashMap::new(), &opts_u0).unwrap();
    assert_eq!(res_v.hunks.len(), 1);
    assert_eq!(res_v.hunks[0].old_start_line, Some(3));
    assert_eq!(res_v.hunks[0].old_line_count, 1);
    assert_eq!(res_v.hunks[0].new_start_line, Some(3));
    assert_eq!(res_v.hunks[0].new_line_count, 1);
    assert_eq!(res_v.hunks[0].old_byte_range, 3..8);
    assert_eq!(res_v.hunks[0].new_byte_range, 3..10);
    assert!(!res_v.hunks[0].ends_mid_line);
    let unified_v = format_unified_diff(&res_v);
    assert!(unified_v.contains("@@ -3,1 +3,1 @@"), "got:\n{}", unified_v);
    assert!(unified_v.contains("-same\n"), "got:\n{}", unified_v);
    assert!(unified_v.contains("+{+  +}same\n"), "got:\n{}", unified_v);
    assert!(
        !unified_v.contains("No newline at end of file"),
        "must not emit spurious No newline:\n{}",
        unified_v
    );

    let plan_d = plan_diff_against_text(&m1, v2, &cfg).unwrap();
    let res_d =
        execute_diff_against_text(&m1, v2, &plan_d, &HashMap::new(), &opts_u0).unwrap();
    assert_eq!(res_d.hunks[0].old_start_line, Some(3));
    assert_eq!(res_d.hunks[0].new_start_line, Some(3));
    let unified_d = format_unified_diff(&res_d);
    assert!(unified_d.contains("@@ -3,1 +3,1 @@"), "got:\n{}", unified_d);
    assert!(unified_d.contains("-same\n"), "got:\n{}", unified_d);
    assert!(unified_d.contains("+{+  +}same\n"), "got:\n{}", unified_d);
    assert!(!unified_d.contains("No newline at end of file"));

    // 2. Reverse direction: removing two leading spaces ("a\n\n  same\n" -> "a\n\nsame\n").
    let plan_rev = plan_diff(&m2, &m1).unwrap();
    let res_rev =
        execute_diff_with_options(&m2, &m1, &plan_rev, &HashMap::new(), &opts_u0).unwrap();
    let unified_rev = format_unified_diff(&res_rev);
    assert!(unified_rev.contains("@@ -3,1 +3,1 @@"), "got:\n{}", unified_rev);
    assert!(unified_rev.contains("-[-  -]same\n"), "got:\n{}", unified_rev);
    assert!(unified_rev.contains("+same\n"), "got:\n{}", unified_rev);
    assert!(!unified_rev.contains("No newline at end of file"));

    // 3. Leading mid-line boundary: indentation unchanged, word modified ("a\n\n  same\n" -> "a\n\n  diff\n").
    let v3 = "a\n\n  diff\n";
    let (m3, _) = make_manifest(3, v3, &cfg);
    let plan_lead = plan_diff(&m2, &m3).unwrap();
    let res_lead =
        execute_diff_with_options(&m2, &m3, &plan_lead, &HashMap::new(), &opts_u0).unwrap();
    let unified_lead = format_unified_diff(&res_lead);
    assert!(unified_lead.contains("@@ -3,1 +3,1 @@"), "got:\n{}", unified_lead);
    assert!(unified_lead.contains("-  [-same-]\n"), "got:\n{}", unified_lead);
    assert!(unified_lead.contains("+  {+diff+}\n"), "got:\n{}", unified_lead);

    // 4. Unloaded unchanged Chunk after mid-line boundary (> 256 bytes paragraph on line 3):
    //    - Version-to-version diff MUST NOT load the unchanged chunk, falls back to exact byte
    //      coordinates, and avoids misleading @@ -2,0 +3,1 @@ or spurious "No newline".
    //    - Draft diff ALSO loads 0 chunks, yet reconstructs full line 3 from draft_text!
    let long_line = format!("{}\n", "超过内联阈值的中文长段落用于验证未变块零加载。".repeat(6));
    let long_v1 = format!("a\n\n{}", long_line);
    let long_v2 = format!("a\n\n  {}", long_line);
    let (lm1, _) = make_manifest(1, &long_v1, &cfg);
    let (lm2, _) = make_manifest(2, &long_v2, &cfg);

    let lplan_v = plan_diff(&lm1, &lm2).unwrap();
    assert_eq!(lplan_v.stats.skipped_chunks, 1);
    assert!(lplan_v.required_hashes().is_empty());
    let lres_v =
        execute_diff_with_options(&lm1, &lm2, &lplan_v, &HashMap::new(), &opts_u0).unwrap();
    assert_eq!(lres_v.stats.skipped_chunks, 1);
    assert_eq!(lres_v.stats.loaded_chunks, 0);
    assert_eq!(lres_v.hunks.len(), 1);
    assert_eq!(lres_v.hunks[0].old_start_line, None);
    assert_eq!(lres_v.hunks[0].new_start_line, None);
    assert_eq!(lres_v.hunks[0].old_byte_range, 3..3);
    assert_eq!(lres_v.hunks[0].new_byte_range, 3..5);
    assert!(lres_v.hunks[0].ends_mid_line);
    let lunified_v = format_unified_diff(&lres_v);
    assert!(lunified_v.contains("@@ bytes -3..3 +3..5"), "got:\n{}", lunified_v);
    assert!(!lunified_v.contains("@@ -2,0 +3,1 @@"), "got:\n{}", lunified_v);
    assert!(
        !lunified_v.contains("No newline at end of file"),
        "got:\n{}",
        lunified_v
    );

    let lplan_d = plan_diff_against_text(&lm1, &long_v2, &cfg).unwrap();
    assert_eq!(lplan_d.stats.skipped_chunks, 1);
    assert!(lplan_d.required_hashes().is_empty());
    let lres_d =
        execute_diff_against_text(&lm1, &long_v2, &lplan_d, &HashMap::new(), &opts_u0).unwrap();
    assert_eq!(lres_d.stats.skipped_chunks, 1);
    assert_eq!(lres_d.stats.loaded_chunks, 0);
    assert_eq!(lres_d.hunks.len(), 1);
    assert_eq!(lres_d.hunks[0].old_start_line, Some(3));
    assert_eq!(lres_d.hunks[0].old_line_count, 1);
    assert_eq!(lres_d.hunks[0].new_start_line, Some(3));
    assert_eq!(lres_d.hunks[0].new_line_count, 1);
    assert!(!lres_d.hunks[0].ends_mid_line);
    let lunified_d = format_unified_diff(&lres_d);
    assert!(lunified_d.contains("@@ -3,1 +3,1 @@"), "got:\n{}", lunified_d);
    assert!(
        !lunified_d.contains("No newline at end of file"),
        "got:\n{}",
        lunified_d
    );
}

#[test]
fn standalone_cr_and_crlf_line_endings_report_accurate_line_numbers() {
    let cfg = ChunkConfig::default();

    // Standalone CR separating "# h", blank line, and body, with trailing CR.
    let cr_v1 = "# h\r\rold\r";
    let cr_v2 = "# h\r\rnew\r";
    let (m1, _) = make_manifest(1, cr_v1, &cfg);
    let (m2, _) = make_manifest(2, cr_v2, &cfg);

    for inline in [false, true] {
        let opts = DiffOptions {
            context_lines: Some(0),
            inline_diff: inline,
        };
        let plan_v = plan_diff(&m1, &m2).unwrap();
        let res_v = execute_diff_with_options(&m1, &m2, &plan_v, &HashMap::new(), &opts).unwrap();
        assert_eq!(res_v.hunks.len(), 1);
        assert_eq!(res_v.hunks[0].old_start_line, Some(3));
        assert_eq!(res_v.hunks[0].old_line_count, 1);
        assert_eq!(res_v.hunks[0].new_start_line, Some(3));
        assert_eq!(res_v.hunks[0].new_line_count, 1);

        let unified_v = format_unified_diff(&res_v);
        assert!(unified_v.contains("@@ -3,1 +3,1 @@"), "got:\n{}", unified_v);
        assert!(
            !unified_v.contains("No newline at end of file"),
            "CR-terminated lines must not report No newline:\n{}",
            unified_v
        );
        if inline {
            assert!(unified_v.contains("-[-old-]"), "got:\n{}", unified_v);
            assert!(unified_v.contains("+{+new+}"), "got:\n{}", unified_v);
        } else {
            assert!(unified_v.contains("-old"), "got:\n{}", unified_v);
            assert!(unified_v.contains("+new"), "got:\n{}", unified_v);
        }

        let plan_d = plan_diff_against_text(&m1, cr_v2, &cfg).unwrap();
        let res_d =
            execute_diff_against_text(&m1, cr_v2, &plan_d, &HashMap::new(), &opts).unwrap();
        assert_eq!(res_d.hunks[0].old_start_line, Some(3));
        assert_eq!(res_d.hunks[0].new_start_line, Some(3));
        let unified_d = format_unified_diff(&res_d);
        assert!(unified_d.contains("@@ -3,1 +3,1 @@"), "got:\n{}", unified_d);
        assert!(!unified_d.contains("No newline at end of file"));
    }

    // CRLF must count each "\r\n" as a single line break.
    let crlf_v1 = "# h\r\n\r\nold\r\n";
    let crlf_v2 = "# h\r\n\r\nnew\r\n";
    let (cm1, _) = make_manifest(1, crlf_v1, &cfg);
    let (cm2, _) = make_manifest(2, crlf_v2, &cfg);
    let cplan = plan_diff(&cm1, &cm2).unwrap();
    let cres = execute_diff_with_options(
        &cm1,
        &cm2,
        &cplan,
        &HashMap::new(),
        &DiffOptions {
            context_lines: Some(0),
            inline_diff: false,
        },
    )
    .unwrap();
    assert_eq!(cres.hunks[0].old_start_line, Some(3));
    assert_eq!(cres.hunks[0].new_start_line, Some(3));
    assert!(!format_unified_diff(&cres).contains("No newline at end of file"));
}

#[test]
fn huge_context_radius_does_not_overflow_or_panic() {
    let cfg = ChunkConfig::default();
    let (m1, _) = make_manifest(1, "a\nold\n", &cfg);
    let (m2, _) = make_manifest(2, "a\nnew\n", &cfg);

    for radius in [usize::MAX, (usize::MAX / 2) + 1] {
        let opts = DiffOptions {
            context_lines: Some(radius),
            inline_diff: true,
        };
        let plan_v = plan_diff(&m1, &m2).unwrap();
        let res_v = execute_diff_with_options(&m1, &m2, &plan_v, &HashMap::new(), &opts).unwrap();
        assert_eq!(res_v.hunks.len(), 1);
        assert_eq!(res_v.hunks[0].old_start_line, Some(1));
        assert_eq!(res_v.hunks[0].old_line_count, 2);
        assert_eq!(res_v.hunks[0].new_start_line, Some(1));
        assert_eq!(res_v.hunks[0].new_line_count, 2);

        let plan_d = plan_diff_against_text(&m1, "a\nnew\n", &cfg).unwrap();
        let res_d =
            execute_diff_against_text(&m1, "a\nnew\n", &plan_d, &HashMap::new(), &opts).unwrap();
        assert_eq!(res_d.hunks.len(), 1);
        assert_eq!(res_d.hunks[0].old_start_line, Some(1));
        assert_eq!(res_d.hunks[0].old_line_count, 2);
    }
}

#[test]
fn moving_one_rare_line_across_repeated_lines_keeps_the_long_match() {
    let cfg = ChunkConfig {
        inline_threshold: 0,
        strategy: ChunkStrategy::BlankLineParagraph,
        max_chunk_bytes: None,
        ..Default::default()
    };
    let repeated = "A\n".repeat(600);
    let (old, mut bodies) = make_manifest(1, &format!("X\n{repeated}"), &cfg);
    let (new, right) = make_manifest(2, &format!("{repeated}X\n"), &cfg);
    bodies.extend(right);
    let plan = plan_diff(&old, &new).unwrap();
    let opts = DiffOptions {
        context_lines: Some(3),
        inline_diff: true,
    };
    let result = execute_diff_with_options(&old, &new, &plan, &bodies, &opts).unwrap();
    assert_eq!((result.stats.deleted_lines, result.stats.added_lines), (1, 1));
    assert_eq!(result.hunks.len(), 2);
    let head = &result.hunks[0];
    let tail = &result.hunks[1];
    assert_eq!((head.old_start_line, head.new_start_line), (Some(1), Some(1)));
    assert_eq!(head.old_byte_range, 0..8);
    assert_eq!(head.new_byte_range, 0..6);
    assert_eq!(head.lines[0].kind, DiffLineKind::Delete);
    assert_eq!(head.lines[0].text, "X\n");
    assert_eq!((tail.old_start_line, tail.new_start_line), (Some(599), Some(598)));
    assert_eq!(tail.old_byte_range, 1196..1202);
    assert_eq!(tail.new_byte_range, 1194..1202);
    let last = tail.lines.last().unwrap();
    assert_eq!(last.kind, DiffLineKind::Insert);
    assert_eq!(last.text, "X\n");
}

#[test]
fn large_contiguous_and_common_heavy_source_diff_preserves_semantics_and_determinism() {
    let cfg = ChunkConfig {
        inline_threshold: 0,
        strategy: ChunkStrategy::BlankLineParagraph,
        max_chunk_bytes: None,
        hash_alg: HashAlg::Sha256,
    };
    let opts = DiffOptions {
        context_lines: Some(3),
        inline_diff: true,
    };

    // Build a document with an unchanged prefix chunk, a large changed middle chunk
    // (2,100 lines including repeated braces that exercise common-line alignment
    // plus accented Latin / CJK / emoji inline diffs), and an unchanged suffix chunk.
    let prefix = format!("// unchanged prefix\n{}\n\n", "fn keep_before() {}\n".repeat(40));
    let suffix = format!("// unchanged suffix\n{}\n", "fn keep_after() {}\n".repeat(40));

    let mut old_mid = String::new();
    let mut new_mid = String::new();
    for i in 0..700usize {
        old_mid.push_str(&format!("fn old_fn_{i:04}(café: &str) -> usize {{\n"));
        old_mid.push_str("    let x = 1;\n");
        old_mid.push_str("}\n");

        new_mid.push_str(&format!("fn new_fn_{i:04}(café_v2: &str) -> usize {{\n"));
        if i % 3 == 0 {
            new_mid.push_str("    let x = 1;\n");
        } else {
            new_mid.push_str(&format!("    let y = {i}; // 变更🍎\n"));
        }
        new_mid.push_str("}\n");
    }
    old_mid.push('\n');
    new_mid.push('\n');

    let old_text = format!("{prefix}{old_mid}{suffix}");
    let new_text = format!("{prefix}{new_mid}{suffix}");

    let (m1, c1) = make_manifest(1, &old_text, &cfg);
    let (m2, c2) = make_manifest(2, &new_text, &cfg);
    let plan = plan_diff(&m1, &m2).unwrap();

    // Verify zero chunk I/O for unchanged prefix and suffix chunks.
    assert_eq!(plan.stats.skipped_chunks, 2);
    assert_eq!(plan.required_hashes.len(), 2);

    let mut needed = HashMap::new();
    for h in &plan.required_hashes {
        if let Some(b) = c1.get(h).or_else(|| c2.get(h)) {
            needed.insert(h.clone(), b.clone());
        }
    }

    let r1 = execute_diff_with_options(&m1, &m2, &plan, &needed, &opts).unwrap();
    let r2 = execute_diff_with_options(&m1, &m2, &plan, &needed, &opts).unwrap();
    assert_eq!(r1, r2, "diff output must be deterministic");
    assert_eq!(r1.stats.loaded_chunks, 2);
    assert_eq!(r1.stats.skipped_chunks, 2);
    assert!(!r1.hunks.is_empty());

    // Reconstruct every hunk's old/new slices and verify lossless byte ranges + inline spans.
    for hunk in &r1.hunks {
        let old_slice = &old_text[hunk.old_byte_range.start as usize..hunk.old_byte_range.end as usize];
        let new_slice = &new_text[hunk.new_byte_range.start as usize..hunk.new_byte_range.end as usize];
        let mut recon_old = String::new();
        let mut recon_new = String::new();
        for line in &hunk.lines {
            match line.kind {
                DiffLineKind::Equal => {
                    recon_old.push_str(&line.text);
                    recon_new.push_str(&line.text);
                }
                DiffLineKind::Delete => recon_old.push_str(&line.text),
                DiffLineKind::Insert => recon_new.push_str(&line.text),
            }
            if !line.inline_spans.is_empty() {
                let mut pos = 0usize;
                for sp in &line.inline_spans {
                    assert_eq!(sp.byte_range.start, pos);
                    assert!(sp.byte_range.end > sp.byte_range.start);
                    assert!(line.text.is_char_boundary(sp.byte_range.end));
                    pos = sp.byte_range.end;
                }
                assert_eq!(pos, line.text.len());
            }
        }
        assert_eq!(recon_old, old_slice);
        assert_eq!(recon_new, new_slice);
    }

    // Verify accented Latin word token stays intact (not split at ASCII/non-ASCII boundary).
    let (am1, _) = make_manifest(1, "let café = 1;\n", &ChunkConfig::default());
    let (am2, _) = make_manifest(2, "let café_v2 = 1;\n", &ChunkConfig::default());
    let aplan = plan_diff(&am1, &am2).unwrap();
    let ares = execute_diff_with_options(&am1, &am2, &aplan, &HashMap::new(), &opts).unwrap();
    let del_line = ares.hunks[0]
        .lines
        .iter()
        .find(|l| l.kind == DiffLineKind::Delete)
        .unwrap();
    let del_span = del_line
        .inline_spans
        .iter()
        .find(|s| s.kind == InlineSpanKind::Delete)
        .unwrap();
    assert_eq!(&del_line.text[del_span.byte_range.clone()], "café");
}

#[test]
fn blank_line_chunking_handles_single_chunk_and_mixed_crlf_losslessly() {
    let cfg = ChunkConfig {
        inline_threshold: 0,
        strategy: ChunkStrategy::BlankLineParagraph,
        max_chunk_bytes: None,
        hash_alg: HashAlg::Sha256,
    };

    // Single-chunk fast path must produce identical content_hash and chunk hash.
    let single = "single paragraph without blank lines\nline two\n";
    let doc = chunk_text(single, &cfg);
    assert_eq!(doc.entries.len(), 1);
    assert_eq!(doc.chunks.len(), 1);
    assert_eq!(doc.content_hash, hash_str(HashAlg::Sha256, single));
    assert_eq!(doc.chunks[0].hash, doc.content_hash);

    // Mixed LF, CRLF, consecutive blank lines, and trailing blank lines.
    let mixed = "para1\n\npara2\n\r\npara3\r\n\r\n\r\npara4\n\n\n\n中文字段🍎\n\r\n";
    let doc_mixed = chunk_text(mixed, &cfg);
    assert_eq!(doc_mixed.entries.len(), 5);
    assert_eq!(doc_mixed.content_hash, hash_str(HashAlg::Sha256, mixed));
    let mut chunks = HashMap::new();
    for c in &doc_mixed.chunks {
        chunks.insert(c.hash.clone(), c.bytes.clone());
    }
    let m = Manifest {
        schema: SCHEMA_VERSION,
        hash_alg: HashAlg::Sha256,
        scope_id: "s".into(),
        doc_id: "d".into(),
        version: 1,
        parent_version: None,
        restored_from: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        author: None,
        message: None,
        total_bytes: doc_mixed.total_bytes,
        content_hash: doc_mixed.content_hash,
        entries: doc_mixed.entries,
    };
    assert_eq!(reconstruct_text(&m, &chunks).unwrap(), mixed);
}
