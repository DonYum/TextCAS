use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use similar::{capture_diff_slices, Algorithm, ChangeTag, DiffOp, TextDiff};

use crate::error::CoreError;
use crate::hash::{hash_str, ChunkHash};
use crate::manifest::{Manifest, ManifestEntry};
use crate::reconstruct::verify_chunk;

/// A contiguous segment in a Stage-1 [`DiffPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanSegment {
    /// Identical entries skipped in Stage 1 without loading any chunk bodies.
    Unchanged {
        old_entry_range: Range<usize>,
        new_entry_range: Range<usize>,
        old_byte_range: Range<u64>,
        new_byte_range: Range<u64>,
        skipped_chunks: usize,
    },
    /// Changed entries whose chunk bodies must be loaded for Stage-2 fine-grained diff.
    Changed {
        old_entry_range: Range<usize>,
        new_entry_range: Range<usize>,
        old_byte_range: Range<u64>,
        new_byte_range: Range<u64>,
    },
}

/// Statistics captured during Stage-1 Manifest diff planning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffPlanStats {
    pub is_identical: bool,
    pub unchanged_entries: usize,
    pub skipped_chunks: usize,
    pub required_unique_chunks: usize,
    pub changed_segments: usize,
}

/// Output of Stage-1 Sans-I/O diff planning (`plan_diff`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffPlan {
    pub segments: Vec<PlanSegment>,
    pub required_hashes: Vec<ChunkHash>,
    pub stats: DiffPlanStats,
}

impl DiffPlan {
    pub fn required_hashes(&self) -> &[ChunkHash] {
        &self.required_hashes
    }
}

/// Line-level change tag inside a Stage-2 [`DiffHunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Equal,
    Delete,
    Insert,
}

/// A single line inside a [`DiffHunk`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

/// Fine-grained line diff for one changed manifest span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub old_entry_range: Range<usize>,
    pub new_entry_range: Range<usize>,
    pub old_byte_range: Range<u64>,
    pub new_byte_range: Range<u64>,
    pub lines: Vec<DiffLine>,
}

/// Summary statistics of a completed two-stage [`DiffResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStats {
    pub is_identical: bool,
    pub skipped_chunks: usize,
    pub loaded_chunks: usize,
    pub hunks: usize,
    pub added_lines: usize,
    pub deleted_lines: usize,
}

/// Output of Stage-2 Sans-I/O diff execution (`execute_diff`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffResult {
    pub scope_id: String,
    pub doc_id: String,
    pub old_version: u64,
    pub new_version: u64,
    pub hunks: Vec<DiffHunk>,
    pub stats: DiffStats,
}

/// **Stage 1 (Zero I/O)**: Align two manifests by entry content signature.
///
/// Identical entries (including matching chunk hashes and even inline/chunk entries with
/// identical text across threshold changes) are skipped immediately without adding their
/// hashes to [`DiffPlan::required_hashes`].
pub fn plan_diff(old: &Manifest, new: &Manifest) -> Result<DiffPlan, CoreError> {
    old.validate_structure()?;
    new.validate_structure()?;
    old.ensure_v01_entries_supported()?;
    new.ensure_v01_entries_supported()?;

    if old.hash_alg != new.hash_alg {
        return Err(CoreError::HashAlgorithmMismatch {
            old: old.hash_alg,
            new: new.hash_alg,
        });
    }

    // Fast path: identical full-document content_hash skips all chunk I/O.
    if old.content_hash == new.content_hash && old.total_bytes == new.total_bytes {
        let skipped_chunks = old
            .entries
            .iter()
            .filter(|e| matches!(e, ManifestEntry::Chunk { .. }))
            .count();
        let segments = if old.entries.is_empty() && new.entries.is_empty() {
            Vec::new()
        } else {
            vec![PlanSegment::Unchanged {
                old_entry_range: 0..old.entries.len(),
                new_entry_range: 0..new.entries.len(),
                old_byte_range: 0..old.total_bytes,
                new_byte_range: 0..new.total_bytes,
                skipped_chunks,
            }]
        };
        return Ok(DiffPlan {
            segments,
            required_hashes: Vec::new(),
            stats: DiffPlanStats {
                is_identical: true,
                unchanged_entries: old.entries.len(),
                skipped_chunks,
                required_unique_chunks: 0,
                changed_segments: 0,
            },
        });
    }

    let old_sigs: Vec<ChunkHash> = old
        .entries
        .iter()
        .map(|e| entry_signature(old.hash_alg, e))
        .collect::<Result<_, _>>()?;
    let new_sigs: Vec<ChunkHash> = new
        .entries
        .iter()
        .map(|e| entry_signature(new.hash_alg, e))
        .collect::<Result<_, _>>()?;

    let old_offsets = compute_byte_offsets(&old.entries);
    let new_offsets = compute_byte_offsets(&new.entries);

    let ops = capture_diff_slices(Algorithm::Patience, &old_sigs, &new_sigs);

    let mut segments = Vec::with_capacity(ops.len());
    let mut required_set = BTreeSet::new();
    let mut unchanged_entries = 0usize;
    let mut skipped_chunks = 0usize;
    let mut changed_segments = 0usize;

    for op in ops {
        match op {
            DiffOp::Equal {
                old_index,
                new_index,
                len,
            } => {
                let old_range = old_index..(old_index + len);
                let new_range = new_index..(new_index + len);
                let chunk_count = old.entries[old_range.clone()]
                    .iter()
                    .filter(|e| matches!(e, ManifestEntry::Chunk { .. }))
                    .count();
                unchanged_entries += len;
                skipped_chunks += chunk_count;
                segments.push(PlanSegment::Unchanged {
                    old_byte_range: old_offsets[old_range.start]..old_offsets[old_range.end],
                    new_byte_range: new_offsets[new_range.start]..new_offsets[new_range.end],
                    old_entry_range: old_range,
                    new_entry_range: new_range,
                    skipped_chunks: chunk_count,
                });
            }
            DiffOp::Delete {
                old_index,
                old_len,
                new_index,
            } => {
                let old_range = old_index..(old_index + old_len);
                let new_range = new_index..new_index;
                collect_chunk_hashes(&old.entries[old_range.clone()], &mut required_set);
                changed_segments += 1;
                segments.push(PlanSegment::Changed {
                    old_byte_range: old_offsets[old_range.start]..old_offsets[old_range.end],
                    new_byte_range: new_offsets[new_range.start]..new_offsets[new_range.end],
                    old_entry_range: old_range,
                    new_entry_range: new_range,
                });
            }
            DiffOp::Insert {
                old_index,
                new_index,
                new_len,
            } => {
                let old_range = old_index..old_index;
                let new_range = new_index..(new_index + new_len);
                collect_chunk_hashes(&new.entries[new_range.clone()], &mut required_set);
                changed_segments += 1;
                segments.push(PlanSegment::Changed {
                    old_byte_range: old_offsets[old_range.start]..old_offsets[old_range.end],
                    new_byte_range: new_offsets[new_range.start]..new_offsets[new_range.end],
                    old_entry_range: old_range,
                    new_entry_range: new_range,
                });
            }
            DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => {
                let old_range = old_index..(old_index + old_len);
                let new_range = new_index..(new_index + new_len);
                collect_chunk_hashes(&old.entries[old_range.clone()], &mut required_set);
                collect_chunk_hashes(&new.entries[new_range.clone()], &mut required_set);
                changed_segments += 1;
                segments.push(PlanSegment::Changed {
                    old_byte_range: old_offsets[old_range.start]..old_offsets[old_range.end],
                    new_byte_range: new_offsets[new_range.start]..new_offsets[new_range.end],
                    old_entry_range: old_range,
                    new_entry_range: new_range,
                });
            }
        }
    }

    let required_hashes: Vec<ChunkHash> = required_set.into_iter().collect();
    let stats = DiffPlanStats {
        is_identical: changed_segments == 0,
        unchanged_entries,
        skipped_chunks,
        required_unique_chunks: required_hashes.len(),
        changed_segments,
    };

    Ok(DiffPlan {
        segments,
        required_hashes,
        stats,
    })
}

/// **Stage 2 (Pure Compute)**: Compute fine-grained line diffs over only the changed spans
/// identified by `plan`, verifying every referenced chunk hash in `chunks`.
pub fn execute_diff(
    old: &Manifest,
    new: &Manifest,
    plan: &DiffPlan,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
) -> Result<DiffResult, CoreError> {
    old.validate_structure()?;
    new.validate_structure()?;
    old.ensure_v01_entries_supported()?;
    new.ensure_v01_entries_supported()?;

    let mut hunks = Vec::new();
    let mut added_lines = 0usize;
    let mut deleted_lines = 0usize;

    for segment in &plan.segments {
        if let PlanSegment::Changed {
            old_entry_range,
            new_entry_range,
            old_byte_range,
            new_byte_range,
        } = segment
        {
            let old_text = assemble_slice(old, old_entry_range.clone(), chunks)?;
            let new_text = assemble_slice(new, new_entry_range.clone(), chunks)?;

            let text_diff = TextDiff::from_lines(&old_text, &new_text);
            let mut lines = Vec::new();
            for change in text_diff.iter_all_changes() {
                let kind = match change.tag() {
                    ChangeTag::Equal => DiffLineKind::Equal,
                    ChangeTag::Delete => {
                        deleted_lines += 1;
                        DiffLineKind::Delete
                    }
                    ChangeTag::Insert => {
                        added_lines += 1;
                        DiffLineKind::Insert
                    }
                };
                lines.push(DiffLine {
                    kind,
                    text: change.value().to_string(),
                });
            }

            if lines.iter().any(|l| l.kind != DiffLineKind::Equal) {
                hunks.push(DiffHunk {
                    old_entry_range: old_entry_range.clone(),
                    new_entry_range: new_entry_range.clone(),
                    old_byte_range: old_byte_range.clone(),
                    new_byte_range: new_byte_range.clone(),
                    lines,
                });
            }
        }
    }

    let is_identical = hunks.is_empty();
    let stats = DiffStats {
        is_identical,
        skipped_chunks: plan.stats.skipped_chunks,
        loaded_chunks: plan.required_hashes.len(),
        hunks: hunks.len(),
        added_lines,
        deleted_lines,
    };

    Ok(DiffResult {
        scope_id: new.scope_id.clone(),
        doc_id: new.doc_id.clone(),
        old_version: old.version,
        new_version: new.version,
        hunks,
        stats,
    })
}

/// Format a [`DiffResult`] as human-readable unified diff text.
pub fn format_unified_diff(result: &DiffResult) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "--- {}/{}@v{}",
        result.scope_id, result.doc_id, result.old_version
    );
    let _ = writeln!(
        out,
        "+++ {}/{}@v{}",
        result.scope_id, result.doc_id, result.new_version
    );

    if result.stats.is_identical {
        let _ = writeln!(
            out,
            "(no differences; skipped {} unchanged chunk(s), loaded 0 chunks)",
            result.stats.skipped_chunks
        );
        return out;
    }

    for hunk in &result.hunks {
        let _ = writeln!(
            out,
            "@@ bytes -{}..{} +{}..{} (entries -{}..{} +{}..{}) @@",
            hunk.old_byte_range.start,
            hunk.old_byte_range.end,
            hunk.new_byte_range.start,
            hunk.new_byte_range.end,
            hunk.old_entry_range.start,
            hunk.old_entry_range.end,
            hunk.new_entry_range.start,
            hunk.new_entry_range.end,
        );
        for line in &hunk.lines {
            let prefix = match line.kind {
                DiffLineKind::Equal => ' ',
                DiffLineKind::Delete => '-',
                DiffLineKind::Insert => '+',
            };
            out.push(prefix);
            out.push_str(&line.text);
            if !line.text.ends_with('\n') {
                out.push('\n');
                out.push_str("\\ No newline at end of file\n");
            }
        }
    }

    let _ = writeln!(
        out,
        "# stats: +{} -{} lines | hunks={} | skipped_chunks={} | loaded_chunks={}",
        result.stats.added_lines,
        result.stats.deleted_lines,
        result.stats.hunks,
        result.stats.skipped_chunks,
        result.stats.loaded_chunks
    );
    out
}

fn entry_signature(alg: crate::hash::HashAlg, entry: &ManifestEntry) -> Result<ChunkHash, CoreError> {
    match entry {
        ManifestEntry::Inline { text } => Ok(hash_str(alg, text)),
        ManifestEntry::Chunk { hash, .. } => Ok(hash.clone()),
        ManifestEntry::Tree { .. } => Err(CoreError::UnsupportedEntryType("tree")),
    }
}

fn compute_byte_offsets(entries: &[ManifestEntry]) -> Vec<u64> {
    let mut offsets = Vec::with_capacity(entries.len() + 1);
    let mut acc = 0u64;
    offsets.push(0);
    for entry in entries {
        acc += entry.byte_len();
        offsets.push(acc);
    }
    offsets
}

fn collect_chunk_hashes(entries: &[ManifestEntry], out: &mut BTreeSet<ChunkHash>) {
    for entry in entries {
        if let ManifestEntry::Chunk { hash, .. } = entry {
            out.insert(hash.clone());
        }
    }
}

fn assemble_slice(
    manifest: &Manifest,
    range: Range<usize>,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
) -> Result<String, CoreError> {
    let mut buf = String::new();
    for entry in &manifest.entries[range] {
        match entry {
            ManifestEntry::Inline { text } => buf.push_str(text),
            ManifestEntry::Chunk { hash, size } => {
                let bytes = chunks
                    .get(hash)
                    .ok_or_else(|| CoreError::MissingChunk { hash: hash.clone() })?;
                let verified = verify_chunk(manifest.hash_alg, hash, *size, bytes)?;
                buf.push_str(verified);
            }
            ManifestEntry::Tree { .. } => {
                return Err(CoreError::UnsupportedEntryType("tree"));
            }
        }
    }
    Ok(buf)
}
