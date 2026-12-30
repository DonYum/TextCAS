use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use similar::{capture_diff_slices, group_diff_ops, Algorithm, DiffOp};

use crate::chunker::{chunk_text, ChunkConfig};
use crate::error::CoreError;
use crate::hash::{hash_str, ChunkHash, HashAlg};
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

/// Output of Stage-1 Sans-I/O diff planning (`plan_diff` / `plan_diff_against_text`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffPlan {
    pub segments: Vec<PlanSegment>,
    pub required_hashes: Vec<ChunkHash>,
    pub stats: DiffPlanStats,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trees: Option<Box<TreePlan>>,
}

impl DiffPlan {
    pub fn required_hashes(&self) -> &[ChunkHash] {
        &self.required_hashes
    }
}

/// Configuration for Stage-2 fine-grained diff execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiffOptions {
    /// Maximum unchanged context lines kept around changes within each changed span.
    /// `None` emits all lines of each changed span (preserving v0.1 behavior).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_lines: Option<usize>,
    /// Compute inline word/CJK-level highlight spans on paired deleted/inserted lines.
    #[serde(default)]
    pub inline_diff: bool,
}

/// Line-level change tag inside a Stage-2 [`DiffHunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Equal,
    Delete,
    Insert,
}

/// Inline highlight tag within a [`DiffLine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InlineSpanKind {
    Equal,
    Delete,
    Insert,
}

/// UTF-8 byte range within [`DiffLine::text`] representing an inline word/CJK diff span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineSpan {
    pub kind: InlineSpanKind,
    pub byte_range: Range<usize>,
}

/// A single line inside a [`DiffHunk`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
    /// Optional inline word/CJK-level highlight spans (populated when `DiffOptions::inline_diff`
    /// is enabled on paired deleted/inserted lines).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inline_spans: Vec<InlineSpan>,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Fine-grained line diff for one hunk inside a changed manifest span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub old_entry_range: Range<usize>,
    pub new_entry_range: Range<usize>,
    pub old_byte_range: Range<u64>,
    pub new_byte_range: Range<u64>,
    /// 1-based starting line number in the old document (or `0` / preceding line on pure insert),
    /// populated when all preceding entries have known line counts without loading skipped chunks
    /// and the hunk does not end on an unresolved mid-line chunk boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_start_line: Option<usize>,
    /// Number of old-side lines covered by this hunk.
    #[serde(default)]
    pub old_line_count: usize,
    /// 1-based starting line number in the new document (or `0` / preceding line on pure delete),
    /// populated when all preceding entries have known line counts without loading skipped chunks
    /// and the hunk does not end on an unresolved mid-line chunk boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_start_line: Option<usize>,
    /// Number of new-side lines covered by this hunk.
    #[serde(default)]
    pub new_line_count: usize,
    /// True when this hunk ends mid-line right before a skipped (unloaded) unchanged chunk,
    /// so its trailing line fragment is not an EOF missing newline.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ends_mid_line: bool,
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

/// Output of Stage-2 Sans-I/O diff execution (`execute_diff` / `execute_diff_with_options` /
/// `execute_diff_against_text`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffResult {
    pub scope_id: String,
    pub doc_id: String,
    pub old_version: u64,
    /// Target version number for version-to-version diffs, or `None` for unpersisted draft diffs.
    pub new_version: Option<u64>,
    /// Optional label for the new target (e.g. `"draft"` for unpersisted draft diffs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_label: Option<String>,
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

    if old.hash_alg != new.hash_alg {
        return Err(CoreError::HashAlgorithmMismatch {
            old: old.hash_alg,
            new: new.hash_alg,
        });
    }

    let mut plan = plan_entries(
        old.hash_alg,
        &old.entries,
        old.total_bytes,
        &old.content_hash,
        &new.entries,
        new.total_bytes,
        &new.content_hash,
        true,
    )?;
    if !plan.stats.is_identical
        && old
            .entries
            .iter()
            .chain(&new.entries)
            .any(ManifestEntry::is_tree)
    {
        plan.trees = Some(Box::new(TreePlan {
            old: old.entries.clone(),
            new: new.entries.clone(),
            draft_nodes: None,
        }));
    }
    Ok(plan)
}

/// **Stage 1 (Zero I/O)**: Plan a two-stage diff between a stored [`Manifest`] and an
/// unpersisted `draft_text` without writing anything to storage.
///
/// `draft_text` is chunked in memory with `chunk_config`; unchanged chunks in `manifest` are
/// skipped immediately and never added to [`DiffPlan::required_hashes`]. Only changed chunks
/// referenced by `manifest` are requested, because `draft_text` is already available in memory.
pub fn plan_diff_against_text(
    manifest: &Manifest,
    draft_text: &str,
    chunk_config: &ChunkConfig,
) -> Result<DiffPlan, CoreError> {
    manifest.validate_structure()?;

    if manifest.hash_alg != chunk_config.hash_alg {
        return Err(CoreError::HashAlgorithmMismatch {
            old: manifest.hash_alg,
            new: chunk_config.hash_alg,
        });
    }

    let draft_chunked = chunk_text(draft_text, chunk_config);

    let mut plan = plan_entries(
        manifest.hash_alg,
        &manifest.entries,
        manifest.total_bytes,
        &manifest.content_hash,
        &draft_chunked.entries,
        draft_chunked.total_bytes,
        &draft_chunked.content_hash,
        false,
    )?;
    if !plan.stats.is_identical
        && manifest
            .entries
            .iter()
            .chain(&draft_chunked.entries)
            .any(ManifestEntry::is_tree)
    {
        let mut nodes = HashMap::new();
        if draft_chunked.entries.iter().any(ManifestEntry::is_tree) {
            let mut bodies: HashMap<_, _> = draft_chunked
                .chunks
                .into_iter()
                .map(|c| (c.hash, c.bytes))
                .collect();
            let mut pending = draft_chunked.entries.clone();
            while let Some(entry) = pending.pop() {
                if let ManifestEntry::Tree { ref hash, .. } = entry {
                    if let Some(bytes) = bodies.remove(hash) {
                        pending.extend(crate::tree::children(manifest.hash_alg, &entry, &bytes)?);
                        nodes.insert(hash.clone(), bytes);
                    }
                }
            }
        }
        plan.trees = Some(Box::new(TreePlan {
            old: manifest.entries.clone(),
            new: draft_chunked.entries,
            draft_nodes: Some(nodes),
        }));
    }
    Ok(plan)
}

#[allow(clippy::too_many_arguments)]
fn plan_entries(
    alg: HashAlg,
    old_entries: &[ManifestEntry],
    old_total_bytes: u64,
    old_content_hash: &ChunkHash,
    new_entries: &[ManifestEntry],
    new_total_bytes: u64,
    new_content_hash: &ChunkHash,
    collect_new_chunks: bool,
) -> Result<DiffPlan, CoreError> {
    // Fast path: identical full-document content_hash skips all chunk I/O.
    if old_content_hash == new_content_hash && old_total_bytes == new_total_bytes {
        let skipped_chunks = old_entries
            .iter()
            .filter(|e| !matches!(e, ManifestEntry::Inline { .. }))
            .count();
        let segments = if old_entries.is_empty() && new_entries.is_empty() {
            Vec::new()
        } else {
            vec![PlanSegment::Unchanged {
                old_entry_range: 0..old_entries.len(),
                new_entry_range: 0..new_entries.len(),
                old_byte_range: 0..old_total_bytes,
                new_byte_range: 0..new_total_bytes,
                skipped_chunks,
            }]
        };
        return Ok(DiffPlan {
            trees: None,
            segments,
            required_hashes: Vec::new(),
            stats: DiffPlanStats {
                is_identical: true,
                unchanged_entries: old_entries.len(),
                skipped_chunks,
                required_unique_chunks: 0,
                changed_segments: 0,
            },
        });
    }

    align_entries(alg, old_entries, new_entries, collect_new_chunks)
}

fn align_entries(
    alg: HashAlg,
    old_entries: &[ManifestEntry],
    new_entries: &[ManifestEntry],
    collect_new_chunks: bool,
) -> Result<DiffPlan, CoreError> {
    let old_offsets = compute_byte_offsets(old_entries);
    let new_offsets = compute_byte_offsets(new_entries);

    // Fast-skip exact identical prefix/suffix entries without computing signatures or running Patience.
    let mut prefix = 0usize;
    let min_len = old_entries.len().min(new_entries.len());
    while prefix < min_len && old_entries[prefix] == new_entries[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < min_len
        && old_entries[old_entries.len() - 1 - suffix]
            == new_entries[new_entries.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid_end = old_entries.len() - suffix;
    let new_mid_end = new_entries.len() - suffix;

    let mut ops = Vec::new();
    if prefix > 0 {
        ops.push(DiffOp::Equal {
            old_index: 0,
            new_index: 0,
            len: prefix,
        });
    }

    if prefix < old_mid_end || prefix < new_mid_end {
        if prefix == old_mid_end {
            ops.push(DiffOp::Insert {
                old_index: prefix,
                new_index: prefix,
                new_len: new_mid_end - prefix,
            });
        } else if prefix == new_mid_end {
            ops.push(DiffOp::Delete {
                old_index: prefix,
                old_len: old_mid_end - prefix,
                new_index: prefix,
            });
        } else {
            let old_sigs: Vec<_> = old_entries[prefix..old_mid_end]
                .iter()
                .map(|e| entry_signature(alg, e))
                .collect();
            let new_sigs: Vec<_> = new_entries[prefix..new_mid_end]
                .iter()
                .map(|e| entry_signature(alg, e))
                .collect();
            for op in capture_diff_slices(Algorithm::Patience, &old_sigs, &new_sigs) {
                let shifted = match op {
                    DiffOp::Equal {
                        old_index,
                        new_index,
                        len,
                    } => DiffOp::Equal {
                        old_index: old_index + prefix,
                        new_index: new_index + prefix,
                        len,
                    },
                    DiffOp::Delete {
                        old_index,
                        old_len,
                        new_index,
                    } => DiffOp::Delete {
                        old_index: old_index + prefix,
                        old_len,
                        new_index: new_index + prefix,
                    },
                    DiffOp::Insert {
                        old_index,
                        new_index,
                        new_len,
                    } => DiffOp::Insert {
                        old_index: old_index + prefix,
                        new_index: new_index + prefix,
                        new_len,
                    },
                    DiffOp::Replace {
                        old_index,
                        old_len,
                        new_index,
                        new_len,
                    } => DiffOp::Replace {
                        old_index: old_index + prefix,
                        old_len,
                        new_index: new_index + prefix,
                        new_len,
                    },
                };
                push_coalesced_op(&mut ops, shifted);
            }
        }
    }

    if suffix > 0 {
        push_coalesced_op(
            &mut ops,
            DiffOp::Equal {
                old_index: old_mid_end,
                new_index: new_mid_end,
                len: suffix,
            },
        );
    }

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
                let chunk_count = old_entries[old_range.clone()]
                    .iter()
                    .filter(|e| !matches!(e, ManifestEntry::Inline { .. }))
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
                collect_chunk_hashes(&old_entries[old_range.clone()], &mut required_set);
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
                if collect_new_chunks {
                    collect_chunk_hashes(&new_entries[new_range.clone()], &mut required_set);
                }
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
                collect_chunk_hashes(&old_entries[old_range.clone()], &mut required_set);
                if collect_new_chunks {
                    collect_chunk_hashes(&new_entries[new_range.clone()], &mut required_set);
                }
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
        trees: None,
        segments,
        required_hashes,
        stats,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TreePlan {
    old: Vec<ManifestEntry>,
    new: Vec<ManifestEntry>,
    draft_nodes: Option<HashMap<ChunkHash, Vec<u8>>>,
}

type Bodies = HashMap<ChunkHash, Vec<u8>>;

// Alignments select occurrences, not addresses. Two identical references
// can be on opposite sides of a change boundary. Deduplicate only for I/O.
fn changed_depth(entries: &[ManifestEntry], ranges: &[Range<usize>]) -> u32 {
    ranges
        .iter()
        .flat_map(|r| &entries[r.clone()])
        .filter_map(|entry| match entry {
            ManifestEntry::Tree { depth, .. } => *depth,
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

fn expand(
    entries: &mut Vec<ManifestEntry>,
    ranges: &[Range<usize>],
    depth: u32,
    bodies: &Bodies,
    alg: HashAlg,
) -> Result<(), CoreError> {
    let mut next = Vec::with_capacity(entries.len());
    let mut changed = ranges.iter().cloned().flatten().peekable();
    for (index, entry) in entries.drain(..).enumerate() {
        if changed.next_if_eq(&index).is_some() {
            if let ManifestEntry::Tree {
                ref hash,
                depth: Some(d),
                ..
            } = entry
            {
                if d == depth {
                    let bytes = bodies
                        .get(hash)
                        .ok_or_else(|| CoreError::MissingChunk { hash: hash.clone() })?;
                    next.extend(crate::tree::children(alg, &entry, bytes)?);
                    continue;
                }
            }
        }
        next.push(entry);
    }
    *entries = next;
    Ok(())
}

impl DiffPlan {
    /// Returns the next batch of missing addresses. Supply cumulative verified
    /// bodies on each call. Draft node bytes are local and never requested.
    pub fn missing_hashes(
        &self,
        alg: HashAlg,
        bodies: &Bodies,
    ) -> Result<Vec<ChunkHash>, CoreError> {
        if let Some(tree) = &self.trees {
            return Ok(tree.resolve(alg, self, bodies)?.missing);
        }
        Ok(self
            .required_hashes
            .iter()
            .filter(|h| !bodies.contains_key(*h))
            .cloned()
            .collect())
    }
}

struct Resolution {
    missing: Vec<ChunkHash>,
    old: Vec<ManifestEntry>,
    new: Vec<ManifestEntry>,
    plan: DiffPlan,
}

impl TreePlan {
    fn resolve(
        &self,
        alg: HashAlg,
        initial: &DiffPlan,
        bodies: &Bodies,
    ) -> Result<Resolution, CoreError> {
        let mut old = self.old.clone();
        let mut new = self.new.clone();
        let mut loaded = BTreeSet::new();
        let mut plan = DiffPlan {
            segments: initial.segments.clone(),
            required_hashes: initial.required_hashes.clone(),
            stats: initial.stats.clone(),
            trees: None,
        };
        for _ in 0..=crate::tree::MAX_TREE_DEPTH {
            let mut left = Vec::new();
            let mut right = Vec::new();
            for segment in &plan.segments {
                if let PlanSegment::Changed {
                    old_entry_range: a,
                    new_entry_range: b,
                    ..
                } = segment
                {
                    validate_entry_range("old", a, old.len())?;
                    validate_entry_range("new", b, new.len())?;
                    left.push(a.clone());
                    right.push(b.clone());
                }
            }
            // Expand only the deepest changed level. This also aligns trees
            // across height changes before visiting their common children.
            let depth = changed_depth(&old, &left).max(changed_depth(&new, &right));
            let mut needed = BTreeSet::new();
            for (entries, ranges) in [(&old, &left), (&new, &right)] {
                for entry in ranges.iter().flat_map(|r| &entries[r.clone()]) {
                    match entry {
                        ManifestEntry::Tree {
                            hash,
                            depth: Some(d),
                            ..
                        } if *d == depth => {
                            needed.insert(hash.clone());
                        }
                        ManifestEntry::Chunk { hash, .. } if depth == 0 => {
                            needed.insert(hash.clone());
                        }
                        _ => {}
                    }
                }
                if self.draft_nodes.is_some() {
                    break;
                }
            }
            let missing: Vec<_> = needed
                .iter()
                .filter(|h| !bodies.contains_key(*h))
                .cloned()
                .collect();
            loaded.extend(needed);
            if depth == 0 || !missing.is_empty() {
                plan.required_hashes = loaded.into_iter().collect();
                plan.stats.required_unique_chunks = plan.required_hashes.len();
                return Ok(Resolution {
                    missing,
                    old,
                    new,
                    plan,
                });
            }
            expand(&mut old, &left, depth, bodies, alg)?;
            expand(
                &mut new,
                &right,
                depth,
                self.draft_nodes.as_ref().unwrap_or(bodies),
                alg,
            )?;
            plan = align_entries(alg, &old, &new, self.draft_nodes.is_none())?;
        }
        Err(CoreError::InvalidTree("too many expansion levels"))
    }
}

// Convert leaf-level hunk indices back to enclosing root manifest entries.
fn project(entries: &[ManifestEntry], result: &mut DiffResult, old: bool) {
    let offsets = compute_byte_offsets(entries);
    for hunk in &mut result.hunks {
        let (bytes, range) = if old {
            (&hunk.old_byte_range, &mut hunk.old_entry_range)
        } else {
            (&hunk.new_byte_range, &mut hunk.new_entry_range)
        };
        let start = offsets
            .partition_point(|&x| x <= bytes.start)
            .saturating_sub(1);
        let end = offsets.partition_point(|&x| x < bytes.end);
        *range = start..end.max(start);
    }
}

/// **Stage 2 (Pure Compute)**: Compute fine-grained line diffs over only the changed spans
/// identified by `plan`, verifying every referenced chunk hash in `chunks`, using default
/// [`DiffOptions`].
pub fn execute_diff(
    old: &Manifest,
    new: &Manifest,
    plan: &DiffPlan,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
) -> Result<DiffResult, CoreError> {
    execute_diff_with_options(old, new, plan, chunks, &DiffOptions::default())
}

/// **Stage 2 (Pure Compute)**: Compute fine-grained line diffs over only the changed spans
/// identified by `plan` with configurable [`DiffOptions`] (context folding and inline word/CJK
/// highlight spans).
///
/// Exact 1-based document line numbers (`old_start_line` / `new_start_line`) are populated
/// whenever all preceding entries have known line counts without loading skipped chunks
/// (for example inline entries, or unchanged chunks already present in `chunks`).
pub fn execute_diff_with_options(
    old: &Manifest,
    new: &Manifest,
    plan: &DiffPlan,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
    options: &DiffOptions,
) -> Result<DiffResult, CoreError> {
    old.validate_structure()?;
    new.validate_structure()?;

    if old.hash_alg != new.hash_alg {
        return Err(CoreError::HashAlgorithmMismatch {
            old: old.hash_alg,
            new: new.hash_alg,
        });
    }

    if let Some(tree) = &plan.trees {
        if tree.old != old.entries || tree.new != new.entries || tree.draft_nodes.is_some() {
            return Err(CoreError::InvalidDiffPlan(
                "tree plan does not match inputs".into(),
            ));
        }
        let resolved = tree.resolve(old.hash_alg, plan, chunks)?;
        if let Some(hash) = resolved.missing.into_iter().next() {
            return Err(CoreError::MissingChunk { hash });
        }
        let mut left = old.clone();
        left.entries = resolved.old;
        let mut right = new.clone();
        right.entries = resolved.new;
        let mut result = execute_diff_with_options(&left, &right, &resolved.plan, chunks, options)?;
        project(&tree.old, &mut result, true);
        project(&tree.new, &mut result, false);
        return Ok(result);
    }

    let source = SegmentSource::Manifests { old, new, chunks };
    let (hunks, added_lines, deleted_lines) = execute_segments(&source, plan, options)?;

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
        new_version: Some(new.version),
        new_label: None,
        hunks,
        stats,
    })
}

/// **Stage 2 (Pure Compute)**: Compute fine-grained diffs between a stored [`Manifest`] and an
/// unpersisted `draft_text` using a `plan` produced by [`plan_diff_against_text`].
///
/// Only chunks referenced in `plan.required_hashes()` (changed chunks from `old`) are verified
/// and read from `chunks`. Because every unchanged segment is byte-identical to its corresponding
/// slice of `draft_text`, exact document-level `old_start_line` and `new_start_line` (and
/// mid-line boundary expansion) are always computed with zero unchanged-chunk I/O.
pub fn execute_diff_against_text(
    old: &Manifest,
    draft_text: &str,
    plan: &DiffPlan,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
    options: &DiffOptions,
) -> Result<DiffResult, CoreError> {
    old.validate_structure()?;

    if let Some(tree) = &plan.trees {
        if tree.old != old.entries
            || tree.draft_nodes.is_none()
            || crate::tree::checked_size(&tree.new)? != draft_text.len() as u64
        {
            return Err(CoreError::InvalidDiffPlan(
                "tree plan does not match inputs".into(),
            ));
        }
        let resolved = tree.resolve(old.hash_alg, plan, chunks)?;
        if let Some(hash) = resolved.missing.into_iter().next() {
            return Err(CoreError::MissingChunk { hash });
        }
        let mut left = old.clone();
        left.entries = resolved.old;
        let mut result =
            execute_diff_against_text(&left, draft_text, &resolved.plan, chunks, options)?;
        project(&tree.old, &mut result, true);
        project(&tree.new, &mut result, false);
        return Ok(result);
    }

    let source = SegmentSource::Draft {
        old,
        draft_text,
        chunks,
    };
    let (hunks, added_lines, deleted_lines) = execute_segments(&source, plan, options)?;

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
        scope_id: old.scope_id.clone(),
        doc_id: old.doc_id.clone(),
        old_version: old.version,
        new_version: None,
        new_label: Some("draft".to_string()),
        hunks,
        stats,
    })
}

/// Format a [`DiffResult`] as human-readable unified diff text.
///
/// Emits standard `@@ -L,C +L,C @@` headers whenever exact document-level line numbers are
/// available (falling back to byte/entry coordinates when preceding unchanged chunks were
/// skipped or a hunk ends on an unresolved mid-line boundary), and renders `[-deleted-]` /
/// `{+inserted+}` inline markers when inline spans are present on changed lines.
pub fn format_unified_diff(result: &DiffResult) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "--- {}/{}@v{}",
        result.scope_id, result.doc_id, result.old_version
    );
    match result.new_version {
        Some(v) => {
            let _ = writeln!(out, "+++ {}/{}@v{}", result.scope_id, result.doc_id, v);
        }
        None => {
            let label = result.new_label.as_deref().unwrap_or("draft");
            let _ = writeln!(out, "+++ {}/{}@{}", result.scope_id, result.doc_id, label);
        }
    }

    if result.stats.is_identical {
        let _ = writeln!(
            out,
            "(no differences; skipped {} unchanged chunk(s), loaded 0 chunks)",
            result.stats.skipped_chunks
        );
        return out;
    }

    for hunk in &result.hunks {
        match (hunk.old_start_line, hunk.new_start_line) {
            (Some(old_start), Some(new_start)) => {
                let _ = writeln!(
                    out,
                    "@@ -{},{} +{},{} @@",
                    old_start, hunk.old_line_count, new_start, hunk.new_line_count
                );
            }
            _ => {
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
            }
        }
        for line in &hunk.lines {
            let prefix = match line.kind {
                DiffLineKind::Equal => ' ',
                DiffLineKind::Delete => '-',
                DiffLineKind::Insert => '+',
            };
            out.push(prefix);
            if line.inline_spans.is_empty() {
                render_plain_line(&line.text, hunk.ends_mid_line, &mut out);
            } else {
                render_inline_marked_line(
                    &line.text,
                    &line.inline_spans,
                    hunk.ends_mid_line,
                    &mut out,
                );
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

enum SegmentSource<'a> {
    Manifests {
        old: &'a Manifest,
        new: &'a Manifest,
        chunks: &'a HashMap<ChunkHash, Vec<u8>>,
    },
    Draft {
        old: &'a Manifest,
        draft_text: &'a str,
        chunks: &'a HashMap<ChunkHash, Vec<u8>>,
    },
}

#[derive(Debug)]
enum TrailingPartialRead {
    AtLineBreak,
    Partial {
        text: String,
        old_entries_start: usize,
        new_entries_start: usize,
    },
    UnloadedChunk,
}

#[derive(Debug)]
enum PrefixLineRead {
    Available {
        text: String,
        hit_line_break: bool,
        old_entries_end: usize,
        new_entries_end: usize,
    },
    UnloadedChunk,
}

impl<'a> SegmentSource<'a> {
    fn validate_segment(&self, seg: &PlanSegment) -> Result<(), CoreError> {
        let (old_entry_range, new_entry_range, new_byte_range) = match seg {
            PlanSegment::Unchanged {
                old_entry_range,
                new_entry_range,
                new_byte_range,
                ..
            }
            | PlanSegment::Changed {
                old_entry_range,
                new_entry_range,
                new_byte_range,
                ..
            } => (old_entry_range, new_entry_range, new_byte_range),
        };
        match self {
            SegmentSource::Manifests { old, new, .. } => {
                validate_entry_range("old", old_entry_range, old.entries.len())?;
                validate_entry_range("new", new_entry_range, new.entries.len())?;
            }
            SegmentSource::Draft {
                old, draft_text, ..
            } => {
                validate_entry_range("old", old_entry_range, old.entries.len())?;
                let _ = slice_draft_text(draft_text, new_byte_range)?;
            }
        }
        Ok(())
    }

    fn assemble_changed(&self, seg: &PlanSegment) -> Result<(String, String), CoreError> {
        let PlanSegment::Changed {
            old_entry_range,
            new_entry_range,
            new_byte_range,
            ..
        } = seg
        else {
            return Err(CoreError::InvalidDiffPlan(
                "expected changed segment".to_string(),
            ));
        };
        match self {
            SegmentSource::Manifests { old, new, chunks } => {
                let old_text = assemble_slice(old, old_entry_range.clone(), chunks)?;
                let new_text = assemble_slice(new, new_entry_range.clone(), chunks)?;
                Ok((old_text, new_text))
            }
            SegmentSource::Draft {
                old,
                draft_text,
                chunks,
            } => {
                let old_text = assemble_slice(old, old_entry_range.clone(), chunks)?;
                let new_text = slice_draft_text(draft_text, new_byte_range)?.to_string();
                Ok((old_text, new_text))
            }
        }
    }

    fn count_unchanged_remaining_breaks(
        &self,
        seg: &PlanSegment,
        skip_bytes: usize,
    ) -> Result<Option<usize>, CoreError> {
        let PlanSegment::Unchanged {
            old_entry_range,
            new_entry_range,
            new_byte_range,
            ..
        } = seg
        else {
            return Ok(Some(0));
        };
        match self {
            SegmentSource::Draft { draft_text, .. } => {
                let slice = slice_draft_text(draft_text, new_byte_range)?;
                if skip_bytes >= slice.len() {
                    return Ok(Some(0));
                }
                Ok(Some(count_line_breaks(&slice[skip_bytes..])))
            }
            SegmentSource::Manifests { old, new, chunks } => count_unchanged_pair_line_breaks(
                old,
                old_entry_range.clone(),
                new,
                new_entry_range.clone(),
                chunks,
                skip_bytes,
            ),
        }
    }

    fn read_unchanged_trailing_partial(
        &self,
        seg: &PlanSegment,
        skip_bytes: usize,
    ) -> Result<TrailingPartialRead, CoreError> {
        let PlanSegment::Unchanged {
            old_entry_range,
            new_entry_range,
            new_byte_range,
            ..
        } = seg
        else {
            return Ok(TrailingPartialRead::AtLineBreak);
        };
        match self {
            SegmentSource::Draft {
                old, draft_text, ..
            } => {
                let slice = slice_draft_text(draft_text, new_byte_range)?;
                if skip_bytes >= slice.len() {
                    return Ok(TrailingPartialRead::AtLineBreak);
                }
                let rem = &slice[skip_bytes..];
                if has_line_ending(rem) {
                    return Ok(TrailingPartialRead::AtLineBreak);
                }
                let partial = trailing_after_last_line_break(rem);
                let partial_start_in_seg = slice.len() - partial.len();
                let old_entries_start = entry_start_for_offset(
                    &old.entries[old_entry_range.clone()],
                    old_entry_range.start,
                    partial_start_in_seg,
                );
                Ok(TrailingPartialRead::Partial {
                    text: partial.to_string(),
                    old_entries_start,
                    new_entries_start: new_entry_range.start,
                })
            }
            SegmentSource::Manifests { old, new, chunks } => read_manifests_trailing_partial(
                old,
                old_entry_range.clone(),
                new,
                new_entry_range.clone(),
                chunks,
                skip_bytes,
            ),
        }
    }

    fn read_unchanged_prefix_line(
        &self,
        seg: &PlanSegment,
        skip_bytes: usize,
    ) -> Result<PrefixLineRead, CoreError> {
        let PlanSegment::Unchanged {
            old_entry_range,
            new_entry_range,
            new_byte_range,
            ..
        } = seg
        else {
            return Ok(PrefixLineRead::Available {
                text: String::new(),
                hit_line_break: false,
                old_entries_end: 0,
                new_entries_end: 0,
            });
        };
        match self {
            SegmentSource::Draft {
                old, draft_text, ..
            } => {
                let slice = slice_draft_text(draft_text, new_byte_range)?;
                if skip_bytes >= slice.len() {
                    return Ok(PrefixLineRead::Available {
                        text: String::new(),
                        hit_line_break: false,
                        old_entries_end: old_entry_range.start,
                        new_entries_end: new_entry_range.start,
                    });
                }
                let rem = &slice[skip_bytes..];
                let (len, hit_line_break) = first_line_len(rem);
                let end_offset = skip_bytes + len;
                let old_entries_end = entry_end_for_offset(
                    &old.entries[old_entry_range.clone()],
                    old_entry_range.start,
                    end_offset,
                );
                Ok(PrefixLineRead::Available {
                    text: rem[..len].to_string(),
                    hit_line_break,
                    old_entries_end,
                    new_entries_end: new_entry_range.end,
                })
            }
            SegmentSource::Manifests { old, new, chunks } => read_manifests_prefix_line(
                old,
                old_entry_range.clone(),
                new,
                new_entry_range.clone(),
                chunks,
                skip_bytes,
            ),
        }
    }
}

fn execute_segments(
    source: &SegmentSource<'_>,
    plan: &DiffPlan,
    options: &DiffOptions,
) -> Result<(Vec<DiffHunk>, usize, usize), CoreError> {
    let mut hunks = Vec::new();
    let mut added_lines = 0usize;
    let mut deleted_lines = 0usize;
    let mut base_old_breaks: Option<usize> = Some(0);
    let mut base_new_breaks: Option<usize> = Some(0);

    let mut unchanged_consumed_bytes: usize = 0;
    let mut prev_unchanged: Option<(usize, usize)> = None;

    let mut seg_idx = 0usize;
    while seg_idx < plan.segments.len() {
        let seg = &plan.segments[seg_idx];
        source.validate_segment(seg)?;

        match seg {
            PlanSegment::Unchanged { .. } => {
                let skip = unchanged_consumed_bytes;
                unchanged_consumed_bytes = 0;

                if base_old_breaks.is_some() || base_new_breaks.is_some() {
                    match source.count_unchanged_remaining_breaks(seg, skip)? {
                        Some(n) => {
                            if let Some(ref mut v) = base_old_breaks {
                                *v += n;
                            }
                            if let Some(ref mut v) = base_new_breaks {
                                *v += n;
                            }
                        }
                        None => {
                            base_old_breaks = None;
                            base_new_breaks = None;
                        }
                    }
                }
                prev_unchanged = Some((seg_idx, skip));
                seg_idx += 1;
            }
            PlanSegment::Changed {
                old_entry_range,
                new_entry_range,
                old_byte_range,
                new_byte_range,
            } => {
                let (mut old_text, mut new_text) = source.assemble_changed(seg)?;
                let mut old_er = old_entry_range.clone();
                let mut new_er = new_entry_range.clone();
                let mut old_br = old_byte_range.clone();
                let mut new_br = new_byte_range.clone();

                // 1. Resolve leading mid-line boundary from immediately preceding unchanged segment.
                if let Some((prev_idx, prev_skip)) = prev_unchanged.take() {
                    match source
                        .read_unchanged_trailing_partial(&plan.segments[prev_idx], prev_skip)?
                    {
                        TrailingPartialRead::AtLineBreak => {}
                        TrailingPartialRead::Partial {
                            text: prefix,
                            old_entries_start,
                            new_entries_start,
                        } => {
                            if !prefix.is_empty() {
                                let plen = prefix.len() as u64;
                                old_text.insert_str(0, &prefix);
                                new_text.insert_str(0, &prefix);
                                old_br.start = old_br.start.saturating_sub(plen);
                                new_br.start = new_br.start.saturating_sub(plen);
                                old_er.start = old_er.start.min(old_entries_start);
                                new_er.start = new_er.start.min(new_entries_start);
                            }
                        }
                        TrailingPartialRead::UnloadedChunk => {
                            base_old_breaks = None;
                            base_new_breaks = None;
                        }
                    }
                }

                // 2. Resolve trailing mid-line boundary from following unchanged segment(s)
                //    without loading any unloaded unchanged chunks.
                let mut unresolved_end_mid_line = false;
                while segment_ends_mid_line(&old_text, &new_text)
                    && seg_idx + 1 < plan.segments.len()
                {
                    let next_seg = &plan.segments[seg_idx + 1];
                    source.validate_segment(next_seg)?;

                    match next_seg {
                        PlanSegment::Unchanged { .. } => {
                            match source.read_unchanged_prefix_line(next_seg, 0)? {
                                PrefixLineRead::Available {
                                    text: suffix,
                                    hit_line_break,
                                    old_entries_end,
                                    new_entries_end,
                                } => {
                                    let slen = suffix.len() as u64;
                                    old_text.push_str(&suffix);
                                    new_text.push_str(&suffix);
                                    old_br.end += slen;
                                    new_br.end += slen;
                                    old_er.end = old_er.end.max(old_entries_end);
                                    new_er.end = new_er.end.max(new_entries_end);

                                    if hit_line_break || seg_idx + 2 >= plan.segments.len() {
                                        unchanged_consumed_bytes = suffix.len();
                                        break;
                                    }

                                    // Entire unchanged segment had no line break and another segment
                                    // follows on the same line: coalesce with the next changed segment.
                                    let after_seg = &plan.segments[seg_idx + 2];
                                    source.validate_segment(after_seg)?;
                                    if let PlanSegment::Changed {
                                        old_entry_range: a_oer,
                                        new_entry_range: a_ner,
                                        old_byte_range: a_obr,
                                        new_byte_range: a_nbr,
                                    } = after_seg
                                    {
                                        let (a_old, a_new) = source.assemble_changed(after_seg)?;
                                        old_text.push_str(&a_old);
                                        new_text.push_str(&a_new);
                                        old_br.end = a_obr.end;
                                        new_br.end = a_nbr.end;
                                        old_er.end = a_oer.end;
                                        new_er.end = a_ner.end;
                                        seg_idx += 2;
                                    } else {
                                        unchanged_consumed_bytes = suffix.len();
                                        break;
                                    }
                                }
                                PrefixLineRead::UnloadedChunk => {
                                    unresolved_end_mid_line = true;
                                    break;
                                }
                            }
                        }
                        PlanSegment::Changed {
                            old_entry_range: a_oer,
                            new_entry_range: a_ner,
                            old_byte_range: a_obr,
                            new_byte_range: a_nbr,
                        } => {
                            let (a_old, a_new) = source.assemble_changed(next_seg)?;
                            old_text.push_str(&a_old);
                            new_text.push_str(&a_new);
                            old_br.end = a_obr.end;
                            new_br.end = a_nbr.end;
                            old_er.end = a_oer.end;
                            new_er.end = a_ner.end;
                            seg_idx += 1;
                        }
                    }
                }

                diff_changed_segment(
                    &old_text,
                    &new_text,
                    old_er,
                    new_er,
                    old_br,
                    new_br,
                    base_old_breaks,
                    base_new_breaks,
                    unresolved_end_mid_line,
                    options,
                    &mut hunks,
                    &mut added_lines,
                    &mut deleted_lines,
                );

                if let Some(ref mut v) = base_old_breaks {
                    *v += count_line_breaks(&old_text);
                }
                if let Some(ref mut v) = base_new_breaks {
                    *v += count_line_breaks(&new_text);
                }

                seg_idx += 1;
            }
        }
    }

    Ok((hunks, added_lines, deleted_lines))
}

fn segment_ends_mid_line(old_text: &str, new_text: &str) -> bool {
    let old_mid = !old_text.is_empty() && !has_line_ending(old_text);
    let new_mid = !new_text.is_empty() && !has_line_ending(new_text);
    old_mid || new_mid
}

#[allow(clippy::too_many_arguments)]
fn diff_changed_segment(
    old_text: &str,
    new_text: &str,
    old_entry_range: Range<usize>,
    new_entry_range: Range<usize>,
    old_byte_range: Range<u64>,
    new_byte_range: Range<u64>,
    base_old_breaks: Option<usize>,
    base_new_breaks: Option<usize>,
    unresolved_end_mid_line: bool,
    options: &DiffOptions,
    hunks: &mut Vec<DiffHunk>,
    added_lines: &mut usize,
    deleted_lines: &mut usize,
) {
    let old_slices = split_lines_preserving_endings(old_text);
    let new_slices = split_lines_preserving_endings(new_text);
    let old_slice_count = old_slices.len();
    let new_slice_count = new_slices.len();

    let mut line_scratch = DiffScratch::default();
    let ops = diff_str_slices(&old_slices, &new_slices, &mut line_scratch, true);

    let old_line_offsets = compute_line_byte_offsets(old_byte_range.start, &old_slices);
    let new_line_offsets = compute_line_byte_offsets(new_byte_range.start, &new_slices);

    // Clamp context radius so `similar::group_diff_ops` can never overflow `radius * 2`.
    let max_effective_radius = old_slice_count.max(new_slice_count).min(usize::MAX / 4);
    let groups: Vec<Vec<DiffOp>> = match options.context_lines {
        Some(radius) => group_diff_ops(ops, radius.min(max_effective_radius)),
        None => {
            if ops.is_empty() {
                Vec::new()
            } else {
                vec![ops]
            }
        }
    };

    let old_ends_mid = !old_text.is_empty() && !has_line_ending(old_text);
    let new_ends_mid = !new_text.is_empty() && !has_line_ending(new_text);

    for group in groups {
        let Some(first) = group.first() else {
            continue;
        };
        let Some(last) = group.last() else {
            continue;
        };

        let old_line_start_idx = first.old_range().start;
        let old_line_end_idx = last.old_range().end;
        let new_line_start_idx = first.new_range().start;
        let new_line_end_idx = last.new_range().end;

        let cap = (old_line_end_idx - old_line_start_idx) + (new_line_end_idx - new_line_start_idx);
        let mut lines = Vec::with_capacity(cap);
        let mut group_added = 0usize;
        let mut group_deleted = 0usize;

        for op in &group {
            match *op {
                DiffOp::Equal { old_index, len, .. } => {
                    for &s in &old_slices[old_index..old_index + len] {
                        lines.push(DiffLine {
                            kind: DiffLineKind::Equal,
                            text: s.to_string(),
                            inline_spans: Vec::new(),
                        });
                    }
                }
                DiffOp::Delete {
                    old_index, old_len, ..
                } => {
                    group_deleted += old_len;
                    for &s in &old_slices[old_index..old_index + old_len] {
                        lines.push(DiffLine {
                            kind: DiffLineKind::Delete,
                            text: s.to_string(),
                            inline_spans: Vec::new(),
                        });
                    }
                }
                DiffOp::Insert {
                    new_index, new_len, ..
                } => {
                    group_added += new_len;
                    for &s in &new_slices[new_index..new_index + new_len] {
                        lines.push(DiffLine {
                            kind: DiffLineKind::Insert,
                            text: s.to_string(),
                            inline_spans: Vec::new(),
                        });
                    }
                }
                DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    group_deleted += old_len;
                    group_added += new_len;
                    for &s in &old_slices[old_index..old_index + old_len] {
                        lines.push(DiffLine {
                            kind: DiffLineKind::Delete,
                            text: s.to_string(),
                            inline_spans: Vec::new(),
                        });
                    }
                    for &s in &new_slices[new_index..new_index + new_len] {
                        lines.push(DiffLine {
                            kind: DiffLineKind::Insert,
                            text: s.to_string(),
                            inline_spans: Vec::new(),
                        });
                    }
                }
            }
        }

        if group_added == 0 && group_deleted == 0 {
            continue;
        }

        if options.inline_diff {
            annotate_inline_spans(&mut lines);
        }

        *added_lines += group_added;
        *deleted_lines += group_deleted;

        let old_line_count = old_line_end_idx - old_line_start_idx;
        let new_line_count = new_line_end_idx - new_line_start_idx;

        let hunk_ends_mid_line = unresolved_end_mid_line
            && ((old_ends_mid && old_line_end_idx == old_slice_count)
                || (new_ends_mid && new_line_end_idx == new_slice_count));

        // When a hunk ends on an unresolved mid-line boundary before a skipped chunk, fall back
        // to exact byte coordinates instead of emitting misleading line-based @@ -L,0 +L,1 @@.
        let (old_start_line, new_start_line) = if hunk_ends_mid_line {
            (None, None)
        } else {
            let old_start = base_old_breaks.map(|base| {
                if old_line_count == 0 {
                    base + old_line_start_idx
                } else {
                    base + old_line_start_idx + 1
                }
            });
            let new_start = base_new_breaks.map(|base| {
                if new_line_count == 0 {
                    base + new_line_start_idx
                } else {
                    base + new_line_start_idx + 1
                }
            });
            (old_start, new_start)
        };

        hunks.push(DiffHunk {
            old_entry_range: old_entry_range.clone(),
            new_entry_range: new_entry_range.clone(),
            old_byte_range: old_line_offsets[old_line_start_idx]
                ..old_line_offsets[old_line_end_idx],
            new_byte_range: new_line_offsets[new_line_start_idx]
                ..new_line_offsets[new_line_end_idx],
            old_start_line,
            old_line_count,
            new_start_line,
            new_line_count,
            ends_mid_line: hunk_ends_mid_line,
            lines,
        });
    }
}

/// Split `text` into lines retaining their trailing line endings (`\r\n`, `\n`, or standalone `\r`),
/// matching `similar::TextDiff::from_lines` semantics using raw byte scanning.
fn split_lines_preserving_endings(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut last = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    lines.push(&text[last..i + 2]);
                    i += 2;
                    last = i;
                } else {
                    lines.push(&text[last..i + 1]);
                    i += 1;
                    last = i;
                }
            }
            b'\n' => {
                lines.push(&text[last..i + 1]);
                i += 1;
                last = i;
            }
            _ => i += 1,
        }
    }
    if last < bytes.len() {
        lines.push(&text[last..]);
    }
    lines
}

#[derive(Default)]
struct DiffScratch<'a> {
    map: HashMap<&'a str, u32>,
    old_ids: Vec<u32>,
    new_ids: Vec<u32>,
    new_freq: Vec<u32>,
    filt_old_ids: Vec<u32>,
    filt_old_pos: Vec<usize>,
    filt_new_ids: Vec<u32>,
    filt_new_pos: Vec<usize>,
}

const EXACT_MYERS_AREA_LIMIT: usize = 262_144;
const HISTOGRAM_MAX_OCCURRENCES: usize = 64;

fn push_coalesced_op(ops: &mut Vec<DiffOp>, op: DiffOp) {
    match op {
        DiffOp::Equal { len: 0, .. }
        | DiffOp::Delete { old_len: 0, .. }
        | DiffOp::Insert { new_len: 0, .. } => return,
        DiffOp::Replace {
            old_len: 0,
            new_len: 0,
            ..
        } => return,
        _ => {}
    }
    if let (
        Some(DiffOp::Equal {
            old_index: p_old,
            new_index: p_new,
            len: p_len,
        }),
        DiffOp::Equal {
            old_index,
            new_index,
            len,
        },
    ) = (ops.last_mut(), op)
    {
        if *p_old + *p_len == old_index && *p_new + *p_len == new_index {
            *p_len += len;
            return;
        }
    }
    ops.push(op);
}

fn push_gap_op(
    ops: &mut Vec<DiffOp>,
    old_start: usize,
    old_end: usize,
    new_start: usize,
    new_end: usize,
) {
    let old_len = old_end - old_start;
    let new_len = new_end - new_start;
    match (old_len > 0, new_len > 0) {
        (true, true) => ops.push(DiffOp::Replace {
            old_index: old_start,
            old_len,
            new_index: new_start,
            new_len,
        }),
        (true, false) => ops.push(DiffOp::Delete {
            old_index: old_start,
            old_len,
            new_index: new_start,
        }),
        (false, true) => ops.push(DiffOp::Insert {
            old_index: old_start,
            new_index: new_start,
            new_len,
        }),
        (false, false) => {}
    }
}

/// Deterministic, exact-reduction sequence diff for lines and inline tokens.
///
/// 1. Strips exact common prefix and suffix in `O(min(N, M))`.
/// 2. Eliminates elements that do not occur on the opposite side (Hunt-Szymanski / GNU diff exact
///    reduction: such elements cannot belong to any common subsequence).
/// 3. Runs exact Myers on the reduced `u32` ID slices when the reduced area is within
///    `EXACT_MYERS_AREA_LIMIT`, or deterministic lowest-frequency histogram anchoring (falling
///    back to exact Myers on sub-ranges) for very large common-heavy spans.
fn diff_str_slices<'a>(
    old: &[&'a str],
    new: &[&'a str],
    scratch: &mut DiffScratch<'a>,
    allow_histogram_anchor: bool,
) -> Vec<DiffOp> {
    let min_len = old.len().min(new.len());
    let mut pfx = 0usize;
    while pfx < min_len && old[pfx] == new[pfx] {
        pfx += 1;
    }
    let mut sfx = 0usize;
    while sfx + pfx < min_len && old[old.len() - 1 - sfx] == new[new.len() - 1 - sfx] {
        sfx += 1;
    }

    let mut ops = Vec::new();
    if pfx > 0 {
        ops.push(DiffOp::Equal {
            old_index: 0,
            new_index: 0,
            len: pfx,
        });
    }

    let mid_old = &old[pfx..old.len() - sfx];
    let mid_new = &new[pfx..new.len() - sfx];

    if mid_old.is_empty() || mid_new.is_empty() {
        push_gap_op(
            &mut ops,
            pfx,
            pfx + mid_old.len(),
            pfx,
            pfx + mid_new.len(),
        );
    } else if mid_old.len() <= 8 && mid_new.len() <= 8 {
        // Tiny middle slices skip hash map construction altogether.
        for op in capture_diff_slices(Algorithm::Myers, mid_old, mid_new) {
            let shifted = match op {
                DiffOp::Equal {
                    old_index,
                    new_index,
                    len,
                } => DiffOp::Equal {
                    old_index: old_index + pfx,
                    new_index: new_index + pfx,
                    len,
                },
                DiffOp::Delete {
                    old_index,
                    old_len,
                    new_index,
                } => DiffOp::Delete {
                    old_index: old_index + pfx,
                    old_len,
                    new_index: new_index + pfx,
                },
                DiffOp::Insert {
                    old_index,
                    new_index,
                    new_len,
                } => DiffOp::Insert {
                    old_index: old_index + pfx,
                    new_index: new_index + pfx,
                    new_len,
                },
                DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => DiffOp::Replace {
                    old_index: old_index + pfx,
                    old_len,
                    new_index: new_index + pfx,
                    new_len,
                },
            };
            push_coalesced_op(&mut ops, shifted);
        }
    } else {
        scratch.map.clear();
        scratch.old_ids.clear();
        scratch.new_ids.clear();
        scratch.new_freq.clear();
        scratch.filt_old_ids.clear();
        scratch.filt_old_pos.clear();
        scratch.filt_new_ids.clear();
        scratch.filt_new_pos.clear();

        if scratch.map.capacity() < mid_old.len() {
            scratch.map.reserve(mid_old.len() - scratch.map.capacity());
        }
        scratch.old_ids.reserve(mid_old.len());
        scratch.new_ids.reserve(mid_new.len());

        let mut next_id = 0u32;
        for &s in mid_old {
            let id = *scratch.map.entry(s).or_insert_with(|| {
                let id = next_id;
                next_id += 1;
                id
            });
            scratch.old_ids.push(id);
        }
        scratch.new_freq.resize(next_id as usize, 0);

        for (j, &s) in mid_new.iter().enumerate() {
            if let Some(&id) = scratch.map.get(s) {
                scratch.new_freq[id as usize] += 1;
                scratch.new_ids.push(id);
                scratch.filt_new_ids.push(id);
                scratch.filt_new_pos.push(j);
            } else {
                scratch.new_ids.push(u32::MAX);
            }
        }

        if !scratch.filt_new_ids.is_empty() {
            for (i, &id) in scratch.old_ids.iter().enumerate() {
                if scratch.new_freq[id as usize] > 0 {
                    scratch.filt_old_ids.push(id);
                    scratch.filt_old_pos.push(i);
                }
            }
        }

        if scratch.filt_old_ids.is_empty() || scratch.filt_new_ids.is_empty() {
            push_gap_op(
                &mut ops,
                pfx,
                pfx + mid_old.len(),
                pfx,
                pfx + mid_new.len(),
            );
        } else {
            let filt_ops = if allow_histogram_anchor
                && scratch
                    .filt_old_ids
                    .len()
                    .saturating_mul(scratch.filt_new_ids.len())
                    > EXACT_MYERS_AREA_LIMIT
            {
                diff_ids_histogram(&scratch.filt_old_ids, &scratch.filt_new_ids, next_id as usize)
            } else {
                capture_diff_slices(
                    Algorithm::Myers,
                    &scratch.filt_old_ids,
                    &scratch.filt_new_ids,
                )
            };

            let mut cur_old = 0usize;
            let mut cur_new = 0usize;
            for fop in filt_ops {
                if let DiffOp::Equal {
                    old_index,
                    new_index,
                    len,
                } = fop
                {
                    for t in 0..len {
                        let old_pos = scratch.filt_old_pos[old_index + t];
                        let new_pos = scratch.filt_new_pos[new_index + t];
                        push_gap_op(
                            &mut ops,
                            pfx + cur_old,
                            pfx + old_pos,
                            pfx + cur_new,
                            pfx + new_pos,
                        );
                        push_coalesced_op(
                            &mut ops,
                            DiffOp::Equal {
                                old_index: pfx + old_pos,
                                new_index: pfx + new_pos,
                                len: 1,
                            },
                        );
                        cur_old = old_pos + 1;
                        cur_new = new_pos + 1;
                    }
                }
            }
            push_gap_op(
                &mut ops,
                pfx + cur_old,
                pfx + mid_old.len(),
                pfx + cur_new,
                pfx + mid_new.len(),
            );
        }
    }

    if sfx > 0 {
        push_coalesced_op(
            &mut ops,
            DiffOp::Equal {
                old_index: old.len() - sfx,
                new_index: new.len() - sfx,
                len: sfx,
            },
        );
    }
    ops
}

/// Deterministic histogram-anchored divide-and-conquer for very large common-heavy ID slices.
/// Repeatedly splits around the longest common run seeded by the lowest-frequency shared ID,
/// then falls back to exact Myers once sub-ranges fit within `EXACT_MYERS_AREA_LIMIT`.
fn diff_ids_histogram(old: &[u32], new: &[u32], alphabet_size: usize) -> Vec<DiffOp> {
    let mut ops = Vec::new();
    let mut stack: Vec<(usize, usize, usize, usize)> = vec![(0, old.len(), 0, new.len())];
    let mut old_counts = vec![0u32; alphabet_size];
    let mut new_counts = vec![0u32; alphabet_size];
    let mut touched = Vec::new();

    while let Some((mut os, mut oe, mut ns, mut ne)) = stack.pop() {
        let mut pfx = 0usize;
        while os + pfx < oe && ns + pfx < ne && old[os + pfx] == new[ns + pfx] {
            pfx += 1;
        }
        if pfx > 0 {
            push_coalesced_op(
                &mut ops,
                DiffOp::Equal {
                    old_index: os,
                    new_index: ns,
                    len: pfx,
                },
            );
            os += pfx;
            ns += pfx;
        }

        let mut sfx = 0usize;
        while oe - sfx > os && ne - sfx > ns && old[oe - 1 - sfx] == new[ne - 1 - sfx] {
            sfx += 1;
        }
        let mid_oe = oe - sfx;
        let mid_ne = ne - sfx;

        if sfx > 0 {
            // Defer suffix equal until after middle is emitted by pushing suffix frame first.
            stack.push((mid_oe, oe, mid_ne, ne));
            oe = mid_oe;
            ne = mid_ne;
        }

        let n = oe - os;
        let m = ne - ns;
        if n == 0 || m == 0 {
            push_gap_op(&mut ops, os, oe, ns, ne);
            continue;
        }

        if n.saturating_mul(m) <= EXACT_MYERS_AREA_LIMIT {
            for op in capture_diff_slices(Algorithm::Myers, &old[os..oe], &new[ns..ne]) {
                let shifted = match op {
                    DiffOp::Equal {
                        old_index,
                        new_index,
                        len,
                    } => DiffOp::Equal {
                        old_index: os + old_index,
                        new_index: ns + new_index,
                        len,
                    },
                    DiffOp::Delete {
                        old_index,
                        old_len,
                        new_index,
                    } => DiffOp::Delete {
                        old_index: os + old_index,
                        old_len,
                        new_index: ns + new_index,
                    },
                    DiffOp::Insert {
                        old_index,
                        new_index,
                        new_len,
                    } => DiffOp::Insert {
                        old_index: os + old_index,
                        new_index: ns + new_index,
                        new_len,
                    },
                    DiffOp::Replace {
                        old_index,
                        old_len,
                        new_index,
                        new_len,
                    } => DiffOp::Replace {
                        old_index: os + old_index,
                        old_len,
                        new_index: ns + new_index,
                        new_len,
                    },
                };
                push_coalesced_op(&mut ops, shifted);
            }
            continue;
        }

        touched.clear();
        for &id in &old[os..oe] {
            let idx = id as usize;
            if old_counts[idx] == 0 {
                touched.push(idx);
            }
            old_counts[idx] += 1;
        }
        for &id in &new[ns..ne] {
            let idx = id as usize;
            if old_counts[idx] > 0 {
                new_counts[idx] += 1;
            }
        }

        let mut best_id: Option<u32> = None;
        let mut best_score = usize::MAX;
        for &idx in &touched {
            let oc = old_counts[idx] as usize;
            let nc = new_counts[idx] as usize;
            if nc > 0 && oc <= HISTOGRAM_MAX_OCCURRENCES && nc <= HISTOGRAM_MAX_OCCURRENCES {
                let score = oc.max(nc);
                if score < best_score {
                    best_score = score;
                    best_id = Some(idx as u32);
                    if score == 1 {
                        break;
                    }
                }
            }
        }

        for &idx in &touched {
            old_counts[idx] = 0;
            new_counts[idx] = 0;
        }

        let Some(anchor_id) = best_id else {
            // No low-frequency shared anchor; fall back to exact Myers on this sub-span.
            for op in capture_diff_slices(Algorithm::Myers, &old[os..oe], &new[ns..ne]) {
                let shifted = match op {
                    DiffOp::Equal {
                        old_index,
                        new_index,
                        len,
                    } => DiffOp::Equal {
                        old_index: os + old_index,
                        new_index: ns + new_index,
                        len,
                    },
                    DiffOp::Delete {
                        old_index,
                        old_len,
                        new_index,
                    } => DiffOp::Delete {
                        old_index: os + old_index,
                        old_len,
                        new_index: ns + new_index,
                    },
                    DiffOp::Insert {
                        old_index,
                        new_index,
                        new_len,
                    } => DiffOp::Insert {
                        old_index: os + old_index,
                        new_index: ns + new_index,
                        new_len,
                    },
                    DiffOp::Replace {
                        old_index,
                        old_len,
                        new_index,
                        new_len,
                    } => DiffOp::Replace {
                        old_index: os + old_index,
                        old_len,
                        new_index: ns + new_index,
                        new_len,
                    },
                };
                push_coalesced_op(&mut ops, shifted);
            }
            continue;
        };

        // Find the longest contiguous matching run passing through any pair of `anchor_id`.
        let old_occ: Vec<usize> = (os..oe).filter(|&i| old[i] == anchor_id).collect();
        let new_occ: Vec<usize> = (ns..ne).filter(|&j| new[j] == anchor_id).collect();
        let mut best_run = (old_occ[0], new_occ[0], 1usize);
        for &oi in &old_occ {
            for &nj in &new_occ {
                let mut a = oi;
                let mut b = nj;
                while a > os && b > ns && old[a - 1] == new[b - 1] {
                    a -= 1;
                    b -= 1;
                }
                let mut a_end = oi + 1;
                let mut b_end = nj + 1;
                while a_end < oe && b_end < ne && old[a_end] == new[b_end] {
                    a_end += 1;
                    b_end += 1;
                }
                let run_len = a_end - a;
                if run_len > best_run.2 {
                    best_run = (a, b, run_len);
                }
            }
        }

        let (ao, an, alen) = best_run;
        // LIFO stack: push right sub-problem, then anchor equal, then left sub-problem.
        if ao + alen < oe || an + alen < ne {
            stack.push((ao + alen, oe, an + alen, ne));
        }
        stack.push((ao, ao + alen, an, an + alen));
        if os < ao || ns < an {
            stack.push((os, ao, ns, an));
        }
    }

    ops
}

fn annotate_inline_spans(lines: &mut [DiffLine]) {
    let mut old_tokens: Vec<InlineToken<'_>> = Vec::new();
    let mut new_tokens: Vec<InlineToken<'_>> = Vec::new();
    let mut old_slices: Vec<&str> = Vec::new();
    let mut new_slices: Vec<&str> = Vec::new();
    let mut scratch = DiffScratch::default();

    let mut i = 0usize;
    while i < lines.len() {
        if lines[i].kind != DiffLineKind::Delete {
            i += 1;
            continue;
        }
        let del_start = i;
        while i < lines.len() && lines[i].kind == DiffLineKind::Delete {
            i += 1;
        }
        let del_end = i;

        let ins_start = i;
        while i < lines.len() && lines[i].kind == DiffLineKind::Insert {
            i += 1;
        }
        let ins_end = i;

        let pair_count = (del_end - del_start).min(ins_end - ins_start);
        for k in 0..pair_count {
            let del_idx = del_start + k;
            let ins_idx = ins_start + k;
            let (old_spans, new_spans) = compute_inline_spans_with_scratch(
                &lines[del_idx].text,
                &lines[ins_idx].text,
                &mut old_tokens,
                &mut new_tokens,
                &mut old_slices,
                &mut new_slices,
                &mut scratch,
            );
            lines[del_idx].inline_spans = old_spans;
            lines[ins_idx].inline_spans = new_spans;
        }
    }
}

/// Compute UTF-8 byte-range inline spans for a pair of deleted and inserted lines using hybrid
/// tokenization (ASCII/non-CJK words grouped, CJK characters per-char, whitespace/punctuation
/// preserved losslessly).
fn compute_inline_spans_with_scratch<'a>(
    old_line: &'a str,
    new_line: &'a str,
    old_tokens: &mut Vec<InlineToken<'a>>,
    new_tokens: &mut Vec<InlineToken<'a>>,
    old_slices: &mut Vec<&'a str>,
    new_slices: &mut Vec<&'a str>,
    scratch: &mut DiffScratch<'a>,
) -> (Vec<InlineSpan>, Vec<InlineSpan>) {
    let (old_body, old_nl) = split_line_ending(old_line);
    let (new_body, new_nl) = split_line_ending(new_line);

    old_tokens.clear();
    new_tokens.clear();
    tokenize_inline_into(old_body, old_tokens);
    tokenize_inline_into(new_body, new_tokens);

    old_slices.clear();
    old_slices.extend(old_tokens.iter().map(|t| t.text));
    new_slices.clear();
    new_slices.extend(new_tokens.iter().map(|t| t.text));

    let ops = diff_str_slices(old_slices, new_slices, scratch, false);

    let mut old_spans: Vec<InlineSpan> = Vec::new();
    let mut new_spans: Vec<InlineSpan> = Vec::new();

    for op in ops {
        match op {
            DiffOp::Equal {
                old_index,
                new_index,
                len,
            } => {
                if len > 0 {
                    let old_range = old_tokens[old_index].range.start
                        ..old_tokens[old_index + len - 1].range.end;
                    let new_range = new_tokens[new_index].range.start
                        ..new_tokens[new_index + len - 1].range.end;
                    push_merged_span(&mut old_spans, InlineSpanKind::Equal, old_range);
                    push_merged_span(&mut new_spans, InlineSpanKind::Equal, new_range);
                }
            }
            DiffOp::Delete {
                old_index, old_len, ..
            } => {
                if old_len > 0 {
                    let old_range = old_tokens[old_index].range.start
                        ..old_tokens[old_index + old_len - 1].range.end;
                    push_merged_span(&mut old_spans, InlineSpanKind::Delete, old_range);
                }
            }
            DiffOp::Insert {
                new_index, new_len, ..
            } => {
                if new_len > 0 {
                    let new_range = new_tokens[new_index].range.start
                        ..new_tokens[new_index + new_len - 1].range.end;
                    push_merged_span(&mut new_spans, InlineSpanKind::Insert, new_range);
                }
            }
            DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => {
                if old_len > 0 {
                    let old_range = old_tokens[old_index].range.start
                        ..old_tokens[old_index + old_len - 1].range.end;
                    push_merged_span(&mut old_spans, InlineSpanKind::Delete, old_range);
                }
                if new_len > 0 {
                    let new_range = new_tokens[new_index].range.start
                        ..new_tokens[new_index + new_len - 1].range.end;
                    push_merged_span(&mut new_spans, InlineSpanKind::Insert, new_range);
                }
            }
        }
    }

    // Account for trailing line endings so spans cleanly cover `0..line.len()`.
    if old_nl == new_nl {
        if !old_nl.is_empty() {
            push_merged_span(
                &mut old_spans,
                InlineSpanKind::Equal,
                old_body.len()..old_line.len(),
            );
            push_merged_span(
                &mut new_spans,
                InlineSpanKind::Equal,
                new_body.len()..new_line.len(),
            );
        }
    } else {
        if !old_nl.is_empty() {
            push_merged_span(
                &mut old_spans,
                InlineSpanKind::Delete,
                old_body.len()..old_line.len(),
            );
        }
        if !new_nl.is_empty() {
            push_merged_span(
                &mut new_spans,
                InlineSpanKind::Insert,
                new_body.len()..new_line.len(),
            );
        }
    }

    (old_spans, new_spans)
}

fn push_merged_span(spans: &mut Vec<InlineSpan>, kind: InlineSpanKind, range: Range<usize>) {
    if range.start >= range.end {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.kind == kind && last.byte_range.end == range.start {
            last.byte_range.end = range.end;
            return;
        }
    }
    spans.push(InlineSpan {
        kind,
        byte_range: range,
    });
}

#[derive(Debug, Clone)]
struct InlineToken<'a> {
    text: &'a str,
    range: Range<usize>,
}

/// Hybrid word/CJK tokenizer:
/// - Consecutive non-CJK alphanumeric / `_` characters form one word token (e.g. `TextCAS`, `v2`).
/// - Consecutive horizontal spaces/tabs form one whitespace token.
/// - Each CJK ideograph / Kana / Hangul character is its own token for fine-grained CJK diffs.
/// - Punctuation, symbols, and emoji are individual tokens.
fn tokenize_inline_into<'a>(s: &'a str, tokens: &mut Vec<InlineToken<'a>>) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b < 0x80 {
            if b.is_ascii_alphanumeric() || b == b'_' {
                let start = i;
                i += 1;
                while i < len {
                    let nb = bytes[i];
                    if nb < 0x80 {
                        if nb.is_ascii_alphanumeric() || nb == b'_' {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        let ch = s[i..].chars().next().unwrap();
                        if is_word_char(ch) {
                            i += ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                }
                tokens.push(InlineToken {
                    text: &s[start..i],
                    range: start..i,
                });
            } else if b == b' ' || b == b'\t' {
                let start = i;
                i += 1;
                while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
                    i += 1;
                }
                tokens.push(InlineToken {
                    text: &s[start..i],
                    range: start..i,
                });
            } else {
                let start = i;
                i += 1;
                tokens.push(InlineToken {
                    text: &s[start..i],
                    range: start..i,
                });
            }
        } else {
            let start = i;
            let ch = s[i..].chars().next().unwrap();
            i += ch.len_utf8();
            if is_word_char(ch) {
                while i < len {
                    let nb = bytes[i];
                    if nb < 0x80 {
                        if nb.is_ascii_alphanumeric() || nb == b'_' {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        let next_ch = s[i..].chars().next().unwrap();
                        if is_word_char(next_ch) {
                            i += next_ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                }
            }
            tokens.push(InlineToken {
                text: &s[start..i],
                range: start..i,
            });
        }
    }
}

fn is_word_char(c: char) -> bool {
    (c.is_alphanumeric() || c == '_') && !is_cjk_char(c)
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF   // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x3040..=0x30FF // Hiragana & Katakana
        | 0x31F0..=0x31FF // Katakana Phonetic Extensions
        | 0x1100..=0x11FF // Hangul Jamo
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0x20000..=0x323AF // CJK Unified Ideographs Extensions B-G
    )
}

/// Split a single line into `(body, line_ending)` consistently with `similar::TextDiff::from_lines`,
/// which recognizes CRLF (`\r\n`), LF (`\n`), and standalone CR (`\r`).
fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(body) = line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, "\n")
    } else if let Some(body) = line.strip_suffix('\r') {
        (body, "\r")
    } else {
        (line, "")
    }
}

fn has_line_ending(text: &str) -> bool {
    text.ends_with('\n') || text.ends_with('\r')
}

/// Count line breaks (`\r\n`, `\n`, or standalone `\r`) matching `similar::TextDiff::from_lines`.
fn count_line_breaks(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut count = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                count += 1;
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'\n' => {
                count += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    count
}

/// Return `(byte_len, hit_line_break)` for the first line in `text` (including its line ending).
fn first_line_len(text: &str) -> (usize, bool) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    return (i + 2, true);
                }
                return (i + 1, true);
            }
            b'\n' => return (i + 1, true),
            _ => i += 1,
        }
    }
    (bytes.len(), false)
}

/// Return the trailing slice after the last `\n` or `\r` in `text`.
fn trailing_after_last_line_break(text: &str) -> &str {
    match text.rfind(|c| c == '\n' || c == '\r') {
        Some(idx) => &text[idx + 1..],
        None => text,
    }
}

fn render_plain_line(line: &str, suppress_no_newline: bool, out: &mut String) {
    let (body, nl) = split_line_ending(line);
    out.push_str(body);
    render_line_ending(nl, suppress_no_newline, out);
}

fn render_inline_marked_line(
    line: &str,
    spans: &[InlineSpan],
    suppress_no_newline: bool,
    out: &mut String,
) {
    let (body, nl) = split_line_ending(line);
    let body_len = body.len();

    for span in spans {
        let start = span.byte_range.start.min(body_len);
        let end = span.byte_range.end.min(body_len);
        if start >= end || !body.is_char_boundary(start) || !body.is_char_boundary(end) {
            continue;
        }
        let slice = &body[start..end];
        match span.kind {
            InlineSpanKind::Equal => out.push_str(slice),
            InlineSpanKind::Delete => {
                out.push_str("[-");
                out.push_str(slice);
                out.push_str("-]");
            }
            InlineSpanKind::Insert => {
                out.push_str("{+");
                out.push_str(slice);
                out.push_str("+}");
            }
        }
    }

    render_line_ending(nl, suppress_no_newline, out);
}

fn render_line_ending(nl: &str, suppress_no_newline: bool, out: &mut String) {
    match nl {
        "\n" => out.push('\n'),
        "\r\n" => out.push_str("\r\n"),
        "\r" => {
            // Preserve CR while keeping unified diff lines newline-terminated, and do not
            // emit a spurious "No newline at end of file" marker.
            out.push_str("\r\n");
        }
        _ => {
            out.push('\n');
            if !suppress_no_newline {
                out.push_str("\\ No newline at end of file\n");
            }
        }
    }
}

fn resolve_pair_entry_text<'a>(
    alg: HashAlg,
    old_entry: &'a ManifestEntry,
    new_entry: &'a ManifestEntry,
    chunks: &'a HashMap<ChunkHash, Vec<u8>>,
) -> Result<Option<&'a str>, CoreError> {
    match (old_entry, new_entry) {
        (ManifestEntry::Inline { text }, _) | (_, ManifestEntry::Inline { text }) => {
            Ok(Some(text.as_str()))
        }
        (ManifestEntry::Chunk { hash, size }, _) => {
            if let Some(bytes) = chunks.get(hash) {
                Ok(Some(verify_chunk(alg, hash, *size, bytes)?))
            } else {
                Ok(None)
            }
        }
        (ManifestEntry::Tree { .. }, _) => Ok(None),
    }
}

fn resolve_single_entry_text<'a>(
    alg: HashAlg,
    entry: &'a ManifestEntry,
    chunks: &'a HashMap<ChunkHash, Vec<u8>>,
) -> Result<Option<&'a str>, CoreError> {
    match entry {
        ManifestEntry::Inline { text } => Ok(Some(text.as_str())),
        ManifestEntry::Chunk { hash, size } => {
            if let Some(bytes) = chunks.get(hash) {
                Ok(Some(verify_chunk(alg, hash, *size, bytes)?))
            } else {
                Ok(None)
            }
        }
        ManifestEntry::Tree { .. } => Ok(None),
    }
}

fn count_unchanged_pair_line_breaks(
    old: &Manifest,
    old_range: Range<usize>,
    new: &Manifest,
    new_range: Range<usize>,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
    skip_bytes: usize,
) -> Result<Option<usize>, CoreError> {
    if old_range.len() == new_range.len() {
        let mut total = 0usize;
        let mut remaining_skip = skip_bytes;
        let mut prev_ended_cr = false;
        for (old_entry, new_entry) in old.entries[old_range]
            .iter()
            .zip(new.entries[new_range].iter())
        {
            let elen = old_entry.byte_len() as usize;
            if remaining_skip >= elen {
                remaining_skip -= elen;
                continue;
            }
            let Some(text) = resolve_pair_entry_text(old.hash_alg, old_entry, new_entry, chunks)?
            else {
                return Ok(None);
            };
            let slice = &text[remaining_skip..];
            remaining_skip = 0;
            if prev_ended_cr && slice.starts_with('\n') {
                total += count_line_breaks(&slice[1..]);
            } else {
                total += count_line_breaks(slice);
            }
            prev_ended_cr = slice.ends_with('\r');
        }
        Ok(Some(total))
    } else {
        if let Some(n) = try_count_entries_line_breaks(old, old_range, chunks, skip_bytes)? {
            return Ok(Some(n));
        }
        try_count_entries_line_breaks(new, new_range, chunks, skip_bytes)
    }
}

fn try_count_entries_line_breaks(
    manifest: &Manifest,
    range: Range<usize>,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
    skip_bytes: usize,
) -> Result<Option<usize>, CoreError> {
    let mut total = 0usize;
    let mut remaining_skip = skip_bytes;
    let mut prev_ended_cr = false;
    for entry in &manifest.entries[range] {
        let elen = entry.byte_len() as usize;
        if remaining_skip >= elen {
            remaining_skip -= elen;
            continue;
        }
        let Some(text) = resolve_single_entry_text(manifest.hash_alg, entry, chunks)? else {
            return Ok(None);
        };
        let slice = &text[remaining_skip..];
        remaining_skip = 0;
        if prev_ended_cr && slice.starts_with('\n') {
            total += count_line_breaks(&slice[1..]);
        } else {
            total += count_line_breaks(slice);
        }
        prev_ended_cr = slice.ends_with('\r');
    }
    Ok(Some(total))
}

fn read_manifests_trailing_partial(
    old: &Manifest,
    old_range: Range<usize>,
    new: &Manifest,
    new_range: Range<usize>,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
    skip_bytes: usize,
) -> Result<TrailingPartialRead, CoreError> {
    if old_range.len() == new_range.len() {
        let seg_total: usize = old.entries[old_range.clone()]
            .iter()
            .map(|e| e.byte_len() as usize)
            .sum();
        if skip_bytes >= seg_total {
            return Ok(TrailingPartialRead::AtLineBreak);
        }

        let mut parts: Vec<&str> = Vec::new();
        let mut cur_end = seg_total;
        let mut start_offset = old_range.len();

        for idx in (0..old_range.len()).rev() {
            let old_e = &old.entries[old_range.start + idx];
            let new_e = &new.entries[new_range.start + idx];
            let elen = old_e.byte_len() as usize;
            let entry_start = cur_end - elen;

            let Some(text) = resolve_pair_entry_text(old.hash_alg, old_e, new_e, chunks)? else {
                return Ok(TrailingPartialRead::UnloadedChunk);
            };
            let local_start = skip_bytes.saturating_sub(entry_start);
            let slice = &text[local_start..];
            if slice.is_empty() {
                cur_end = entry_start;
                if cur_end <= skip_bytes {
                    break;
                }
                continue;
            }
            if parts.is_empty() && has_line_ending(slice) {
                return Ok(TrailingPartialRead::AtLineBreak);
            }
            start_offset = idx;
            if let Some(pos) = slice.rfind(|c| c == '\n' || c == '\r') {
                parts.push(&slice[pos + 1..]);
                break;
            }
            parts.push(slice);
            cur_end = entry_start;
            if cur_end <= skip_bytes {
                break;
            }
        }

        if parts.is_empty() {
            return Ok(TrailingPartialRead::AtLineBreak);
        }
        parts.reverse();
        let text: String = parts.concat();
        if text.is_empty() {
            return Ok(TrailingPartialRead::AtLineBreak);
        }
        Ok(TrailingPartialRead::Partial {
            text,
            old_entries_start: old_range.start + start_offset,
            new_entries_start: new_range.start + start_offset,
        })
    } else {
        // Different entry counts (identical full-doc fast path) — only reached when no changes follow.
        Ok(TrailingPartialRead::AtLineBreak)
    }
}

fn read_manifests_prefix_line(
    old: &Manifest,
    old_range: Range<usize>,
    new: &Manifest,
    new_range: Range<usize>,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
    skip_bytes: usize,
) -> Result<PrefixLineRead, CoreError> {
    if old_range.len() == new_range.len() {
        let mut out = String::new();
        let mut remaining_skip = skip_bytes;
        let mut last_touched_idx: Option<usize> = None;

        for idx in 0..old_range.len() {
            let old_e = &old.entries[old_range.start + idx];
            let new_e = &new.entries[new_range.start + idx];
            let elen = old_e.byte_len() as usize;
            if remaining_skip >= elen {
                remaining_skip -= elen;
                continue;
            }
            let Some(text) = resolve_pair_entry_text(old.hash_alg, old_e, new_e, chunks)? else {
                return Ok(PrefixLineRead::UnloadedChunk);
            };
            let slice = &text[remaining_skip..];
            remaining_skip = 0;
            last_touched_idx = Some(idx);

            let (len, hit_break) = first_line_len(slice);
            out.push_str(&slice[..len]);
            if hit_break {
                // If line break was a standalone CR at the very end of this entry, peek next
                // entry so a split CRLF is kept intact.
                if out.ends_with('\r') && len == slice.len() && idx + 1 < old_range.len() {
                    let next_old = &old.entries[old_range.start + idx + 1];
                    let next_new = &new.entries[new_range.start + idx + 1];
                    if let Some(next_text) =
                        resolve_pair_entry_text(old.hash_alg, next_old, next_new, chunks)?
                    {
                        if next_text.starts_with('\n') {
                            out.push('\n');
                            last_touched_idx = Some(idx + 1);
                        }
                    }
                }
                let end_idx = last_touched_idx.map(|i| i + 1).unwrap_or(0);
                return Ok(PrefixLineRead::Available {
                    text: out,
                    hit_line_break: true,
                    old_entries_end: old_range.start + end_idx,
                    new_entries_end: new_range.start + end_idx,
                });
            }
        }

        let end_idx = last_touched_idx.map(|i| i + 1).unwrap_or(0);
        Ok(PrefixLineRead::Available {
            text: out,
            hit_line_break: false,
            old_entries_end: old_range.start + end_idx,
            new_entries_end: new_range.start + end_idx,
        })
    } else {
        Ok(PrefixLineRead::UnloadedChunk)
    }
}

fn entry_start_for_offset(entries: &[ManifestEntry], base_index: usize, offset: usize) -> usize {
    let mut acc = 0usize;
    for (idx, entry) in entries.iter().enumerate() {
        let next = acc + entry.byte_len() as usize;
        if offset < next {
            return base_index + idx;
        }
        acc = next;
    }
    base_index + entries.len()
}

fn entry_end_for_offset(entries: &[ManifestEntry], base_index: usize, end_offset: usize) -> usize {
    if end_offset == 0 {
        return base_index;
    }
    let mut acc = 0usize;
    for (idx, entry) in entries.iter().enumerate() {
        acc += entry.byte_len() as usize;
        if acc >= end_offset {
            return base_index + idx + 1;
        }
    }
    base_index + entries.len()
}

fn validate_entry_range(
    side: &'static str,
    range: &Range<usize>,
    len: usize,
) -> Result<(), CoreError> {
    if range.start > range.end || range.end > len {
        return Err(CoreError::InvalidDiffPlan(format!(
            "{} entry range {}..{} out of bounds (len={})",
            side, range.start, range.end, len
        )));
    }
    Ok(())
}

fn slice_draft_text<'a>(
    draft_text: &'a str,
    byte_range: &Range<u64>,
) -> Result<&'a str, CoreError> {
    let start = usize::try_from(byte_range.start).map_err(|_| {
        CoreError::InvalidDiffPlan(format!("byte offset overflow: {}", byte_range.start))
    })?;
    let end = usize::try_from(byte_range.end).map_err(|_| {
        CoreError::InvalidDiffPlan(format!("byte offset overflow: {}", byte_range.end))
    })?;
    if start > end
        || end > draft_text.len()
        || !draft_text.is_char_boundary(start)
        || !draft_text.is_char_boundary(end)
    {
        return Err(CoreError::InvalidDiffPlan(format!(
            "draft byte range {}..{} invalid for draft length {}",
            start,
            end,
            draft_text.len()
        )));
    }
    Ok(&draft_text[start..end])
}

fn compute_line_byte_offsets(base_offset: u64, slices: &[&str]) -> Vec<u64> {
    let mut offsets = Vec::with_capacity(slices.len() + 1);
    let mut acc = base_offset;
    offsets.push(acc);
    for s in slices {
        acc += s.len() as u64;
        offsets.push(acc);
    }
    offsets
}

// A node can also occur verbatim as user input. Keep tree and text
// signatures distinct even if the stored bytes have the same address.
fn entry_signature(alg: HashAlg, entry: &ManifestEntry) -> (Option<u32>, Cow<'_, str>, u64) {
    let (depth, hash) = match entry {
        ManifestEntry::Inline { text } => (None, Cow::Owned(hash_str(alg, text).into_inner())),
        ManifestEntry::Chunk { hash, .. } => (None, Cow::Borrowed(hash.as_str())),
        ManifestEntry::Tree { hash, depth, .. } => (*depth, Cow::Borrowed(hash.as_str())),
    };
    (depth, hash, entry.byte_len())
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
        if let ManifestEntry::Chunk { hash, .. } | ManifestEntry::Tree { hash, .. } = entry {
            out.insert(hash.clone());
        }
    }
}

fn assemble_slice(
    manifest: &Manifest,
    range: Range<usize>,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
) -> Result<String, CoreError> {
    let slice = &manifest.entries[range];
    let expected_cap: usize = slice
        .iter()
        .map(|e| e.byte_len().min(16 * 1024 * 1024) as usize)
        .fold(0usize, |acc, n| acc.saturating_add(n))
        .min(16 * 1024 * 1024);
    let mut buf = String::with_capacity(expected_cap);
    for entry in slice {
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
                return Err(CoreError::InvalidDiffPlan("unresolved tree".into()));
            }
        }
    }
    Ok(buf)
}
