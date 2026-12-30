use std::collections::BTreeMap;

use pulldown_cmark::{Event, Options, Parser};

use crate::hash::{hash_bytes, ChunkHash, HashAlg};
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
    pub strategy: ChunkStrategy,
    pub hash_alg: HashAlg,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        Self {
            inline_threshold: DEFAULT_INLINE_THRESHOLD,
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

/// Split `text` losslessly into inline entries and content-addressed chunks.
///
/// Concatenating the text of every entry in `ChunkedDocument::entries` is guaranteed
/// to reproduce `text` byte-for-byte.
pub fn chunk_text(text: &str, config: &ChunkConfig) -> ChunkedDocument {
    let content_hash = hash_bytes(config.hash_alg, text.as_bytes());
    let total_bytes = text.len() as u64;

    if text.is_empty() {
        return ChunkedDocument {
            entries: Vec::new(),
            chunks: Vec::new(),
            total_bytes: 0,
            content_hash,
        };
    }

    let cuts = match config.strategy {
        ChunkStrategy::MarkdownSemantic => markdown_block_boundaries(text),
        ChunkStrategy::BlankLineParagraph => blank_line_boundaries(text),
    };

    let mut entries = Vec::with_capacity(cuts.len() + 1);
    let mut unique_chunks: BTreeMap<ChunkHash, Vec<u8>> = BTreeMap::new();

    let mut start = 0usize;
    for end in cuts.into_iter().chain(std::iter::once(text.len())) {
        if end <= start || end > text.len() || !text.is_char_boundary(end) {
            continue;
        }
        let segment = &text[start..end];
        if segment.len() < config.inline_threshold {
            entries.push(ManifestEntry::Inline {
                text: segment.to_string(),
            });
        } else {
            let bytes = segment.as_bytes();
            let hash = hash_bytes(config.hash_alg, bytes);
            let size = bytes.len() as u64;
            unique_chunks
                .entry(hash.clone())
                .or_insert_with(|| bytes.to_vec());
            entries.push(ManifestEntry::Chunk { hash, size });
        }
        start = end;
    }

    // Defensive tail flush (cannot be reached if `text.len()` was visited, guarantees losslessness).
    if start < text.len() {
        let segment = &text[start..];
        if segment.len() < config.inline_threshold {
            entries.push(ManifestEntry::Inline {
                text: segment.to_string(),
            });
        } else {
            let bytes = segment.as_bytes();
            let hash = hash_bytes(config.hash_alg, bytes);
            let size = bytes.len() as u64;
            unique_chunks
                .entry(hash.clone())
                .or_insert_with(|| bytes.to_vec());
            entries.push(ManifestEntry::Chunk { hash, size });
        }
    }

    let chunks = unique_chunks
        .into_iter()
        .map(|(hash, bytes)| ChunkPayload { hash, bytes })
        .collect();

    ChunkedDocument {
        entries,
        chunks,
        total_bytes,
        content_hash,
    }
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
            Event::Rule | Event::Html(_) => {
                if depth == 0 && range.start > last_cut && text.is_char_boundary(range.start) {
                    boundaries.push(range.start);
                    last_cut = range.start;
                }
            }
            _ => {}
        }
    }

    boundaries
}

fn blank_line_boundaries(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut boundaries = Vec::new();
    let mut i = 0usize;
    let mut last_cut = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\n' {
            // Check for LF-LF or LF-CRLF
            let next = i + 1;
            if next < bytes.len() && bytes[next] == b'\n' {
                let mut end = next + 1;
                while end < bytes.len() && bytes[end] == b'\n' {
                    end += 1;
                }
                if end < bytes.len() && end > last_cut && text.is_char_boundary(end) {
                    boundaries.push(end);
                    last_cut = end;
                }
                i = end;
                continue;
            } else if next + 1 < bytes.len() && bytes[next] == b'\r' && bytes[next + 1] == b'\n' {
                let mut end = next + 2;
                while end + 1 < bytes.len() && bytes[end] == b'\r' && bytes[end + 1] == b'\n' {
                    end += 2;
                }
                if end < bytes.len() && end > last_cut && text.is_char_boundary(end) {
                    boundaries.push(end);
                    last_cut = end;
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }

    boundaries
}
