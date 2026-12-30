use std::borrow::Cow;
use std::collections::HashMap;

use pulldown_cmark::{Event, Options, Parser};

use crate::hash::{digest_to_chunk_hash, hash_bytes_raw, ChunkHash, HashAlg, StreamHasher};
use crate::manifest::ManifestEntry;

/// Default short-segment inline threshold in UTF-8 bytes (256 bytes).
pub const DEFAULT_INLINE_THRESHOLD: usize = 256;

/// Write-side segmentation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChunkStrategy {
    /// Split along top-level CommonMark/GFM block boundaries using zero-copy byte offsets.
    #[default]
    MarkdownSemantic,
    /// Split on blank-line paragraph boundaries (`\n\n` or `\r\n\r\n`).
    BlankLineParagraph,
}

/// Configuration for [`chunk_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkConfig {
    /// Segments strictly shorter than this byte count are stored `inline`.
    pub inline_threshold: usize,
    /// Opt into FastCDC trees for oversized segments. Values below four
    /// are raised to four so any UTF-8 scalar fits in one leaf.
    pub max_chunk_bytes: Option<usize>,
    pub strategy: ChunkStrategy,
    pub hash_alg: HashAlg,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        Self {
            inline_threshold: DEFAULT_INLINE_THRESHOLD,
            max_chunk_bytes: None,
            strategy: ChunkStrategy::MarkdownSemantic,
            hash_alg: HashAlg::Sha256,
        }
    }
}

/// Content-addressed chunk payload emitted by [`chunk_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkPayload {
    pub hash: ChunkHash,
    pub bytes: Vec<u8>,
}

/// Result of chunking a UTF-8 document without performing any I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkedDocument {
    pub entries: Vec<ManifestEntry>,
    /// Deduplicated chunks referenced by `entries`, sorted by hash.
    pub chunks: Vec<ChunkPayload>,
    pub total_bytes: u64,
    pub content_hash: ChunkHash,
}

// Leaves and serialized nodes share one address space, even within a single document.
#[derive(Default)]
pub(crate) struct Payloads<'a> {
    unique: HashMap<[u8; 32], (ChunkHash, Cow<'a, [u8]>)>,
    conflict: bool,
}

impl<'a> Payloads<'a> {
    pub(crate) fn intern(&mut self, digest: [u8; 32], bytes: &'a [u8]) -> ChunkHash {
        if let Some((hash, previous)) = self.unique.get(&digest) {
            self.conflict |= previous.as_ref() != bytes;
            return hash.clone();
        }
        let hash = digest_to_chunk_hash(&digest);
        self.unique
            .insert(digest, (hash.clone(), Cow::Borrowed(bytes)));
        hash
    }

    // The encoder reuses its buffer. Keep a node even when the same bytes
    // first appeared as a leaf, so draft plans can expand it after chunking.
    pub(crate) fn intern_node(&mut self, digest: [u8; 32], bytes: &[u8]) -> ChunkHash {
        if let Some((hash, previous)) = self.unique.get_mut(&digest) {
            self.conflict |= previous.as_ref() != bytes;
            previous.to_mut();
            return hash.clone();
        }
        let hash = digest_to_chunk_hash(&digest);
        self.unique
            .insert(digest, (hash.clone(), Cow::Owned(bytes.to_vec())));
        hash
    }
}

/// Split `text` losslessly into inline entries and content-addressed chunks.
///
/// Concatenating the text of every entry in `ChunkedDocument::entries` is guaranteed
/// to reproduce `text` byte-for-byte.
pub fn chunk_text(text: &str, config: &ChunkConfig) -> ChunkedDocument {
    let (mut doc, payloads) = split(text, config);
    // Raw SHA-256 byte ordering is strictly identical to lowercase hex string ordering.
    let mut sorted_chunks: Vec<([u8; 32], ChunkPayload)> = payloads
        .unique
        .into_iter()
        .map(|(digest, (hash, bytes))| {
            (
                digest,
                ChunkPayload {
                    hash,
                    bytes: bytes.into_owned(),
                },
            )
        })
        .collect();
    sorted_chunks.sort_unstable_by_key(|a| a.0);
    let chunks = sorted_chunks.into_iter().map(|(_, p)| p).collect();

    doc.chunks = chunks;
    doc
}

// Draft execution slices the original text. Only tree nodes must outlive planning.
pub(crate) fn chunk_draft(
    text: &str,
    config: &ChunkConfig,
) -> (ChunkedDocument, HashMap<ChunkHash, Vec<u8>>) {
    let (doc, payloads) = split(text, config);
    let nodes = payloads
        .unique
        .into_values()
        .filter_map(|(hash, bytes)| match bytes {
            Cow::Owned(node) => Some((hash, node)),
            Cow::Borrowed(_) => None,
        })
        .collect();
    (doc, nodes)
}

fn split<'a>(text: &'a str, config: &ChunkConfig) -> (ChunkedDocument, Payloads<'a>) {
    let total_bytes = text.len() as u64;
    let max_chunk_limit = config.max_chunk_bytes.map(|n| n.max(4));
    let mut payloads = Payloads::default();
    let mut doc_hasher = StreamHasher::new(config.hash_alg);
    let mut entries = Vec::new();
    let mut single_chunk_digest: Option<[u8; 32]> = None;

    let mut emit_segment =
        |entries: &mut Vec<ManifestEntry>, segment: &'a str, is_whole_doc: bool| {
            let bytes = segment.as_bytes();
            if let Some(limit) = max_chunk_limit.filter(|&n| segment.len() > n) {
                doc_hasher.update(bytes);
                entries.push(crate::tree::build(
                    segment,
                    limit,
                    config.hash_alg,
                    &mut payloads,
                ));
            } else if segment.len() < config.inline_threshold {
                doc_hasher.update(bytes);
                entries.push(ManifestEntry::Inline {
                    text: segment.to_string(),
                });
            } else {
                let digest = hash_bytes_raw(config.hash_alg, bytes);
                if is_whole_doc {
                    single_chunk_digest = Some(digest);
                } else {
                    doc_hasher.update(bytes);
                }
                let size = bytes.len() as u64;
                let hash = payloads.intern(digest, bytes);
                entries.push(ManifestEntry::Chunk { hash, size });
            }
        };

    match config.strategy {
        ChunkStrategy::BlankLineParagraph => {
            let bytes = text.as_bytes();
            let mut start = 0usize;
            while start < bytes.len() {
                let end = next_blank_line_cut(bytes, start);
                let is_whole = start == 0 && end == bytes.len();
                emit_segment(&mut entries, &text[start..end], is_whole);
                start = end;
            }
        }
        ChunkStrategy::MarkdownSemantic => {
            let cuts = markdown_block_boundaries(text);
            entries.reserve(cuts.len() + 1);
            let mut start = 0usize;
            for end in cuts.into_iter().chain(std::iter::once(text.len())) {
                if end <= start || end > text.len() || !text.is_char_boundary(end) {
                    continue;
                }
                let is_whole = start == 0 && end == text.len();
                emit_segment(&mut entries, &text[start..end], is_whole);
                start = end;
            }
        }
    }

    let content_hash = match single_chunk_digest {
        Some(digest) => digest_to_chunk_hash(&digest),
        None => doc_hasher.finalize(),
    };

    // The public chunker is infallible. Never publish ambiguous references:
    // inline the original text losslessly if this document has conflicting payloads.
    if payloads.conflict {
        return (
            ChunkedDocument {
                entries: vec![ManifestEntry::Inline {
                    text: text.to_owned(),
                }],
                chunks: Vec::new(),
                total_bytes,
                content_hash,
            },
            Payloads::default(),
        );
    }

    (
        ChunkedDocument {
            entries,
            chunks: Vec::new(),
            total_bytes,
            content_hash,
        },
        payloads,
    )
}

fn markdown_block_boundaries(text: &str) -> Vec<usize> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_FOOTNOTES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);

    let mut boundaries = Vec::new();
    let mut depth: usize = 0;
    let mut last_cut: usize = 0;

    for (event, range) in Parser::new_ext(text, opts).into_offset_iter() {
        match event {
            Event::Start(_) => {
                if depth == 0 && range.start > last_cut && text.is_char_boundary(range.start) {
                    boundaries.push(range.start);
                    last_cut = range.start;
                }
                depth += 1;
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
            }
            Event::Rule | Event::Html(_)
                if depth == 0 && range.start > last_cut && text.is_char_boundary(range.start) =>
            {
                boundaries.push(range.start);
                last_cut = range.start;
            }
            _ => {}
        }
    }

    boundaries
}

/// Find the end offset of the next blank-line-delimited segment starting at `start`.
/// Matches `\n\n+` and `\n(\r\n)+`, returning `bytes.len()` for the final segment.
#[inline]
fn next_blank_line_cut(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start;
    while i < len {
        let Some(rel) = memchr::memchr(b'\n', &bytes[i..]) else {
            return len;
        };
        let next = i + rel + 1;
        if next < len && bytes[next] == b'\n' {
            let mut end = next + 1;
            while end < len && bytes[end] == b'\n' {
                end += 1;
            }
            return end;
        }
        if next + 1 < len && bytes[next] == b'\r' && bytes[next + 1] == b'\n' {
            let mut end = next + 2;
            while end + 1 < len && bytes[end] == b'\r' && bytes[end + 1] == b'\n' {
                end += 2;
            }
            return end;
        }
        i = next;
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_key_distinguishes_identical_and_conflicting_payloads() {
        let mut table = Payloads::default();
        let key = [7; 32];
        table.intern(key, b"left");
        table.intern(key, b"left");
        assert!(!table.conflict);
        table.intern(key, b"east");
        assert!(table.conflict);
    }

    #[test]
    fn draft_preserves_boundaries_but_keeps_only_tree_nodes() {
        let text = "a中🙂b".repeat(100);
        for layout in [None, Some(8)] {
            let config = ChunkConfig {
                max_chunk_bytes: layout,
                inline_threshold: 0,
                ..Default::default()
            };
            let saved = chunk_text(&text, &config);
            let (draft, nodes) = chunk_draft(&text, &config);
            assert_eq!(draft.entries, saved.entries);
            assert_eq!(draft.content_hash, saved.content_hash);
            assert_eq!(draft.total_bytes, saved.total_bytes);
            assert!(draft.chunks.is_empty());
            assert_eq!(nodes.is_empty(), layout.is_none());
            assert!(nodes.len() < saved.chunks.len());
            for (hash, node) in nodes {
                assert_eq!(
                    saved.chunks.iter().find(|c| c.hash == hash).unwrap().bytes,
                    node
                );
            }
        }
    }

    #[test]
    fn draft_keeps_shared_leaf_and_node_payload() {
        let mut table = Payloads::default();
        let key = [9; 32];
        let leaf = table.intern(key, b"shared");
        assert_eq!(leaf, table.intern_node(key, b"shared"));
        assert!(matches!(table.unique[&key].1, Cow::Owned(_)));
        assert!(!table.conflict);
        table.intern_node(key, b"changed");
        assert!(table.conflict);
    }
}
