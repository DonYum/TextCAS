//! Canonical, bounded sub-manifests in the same content-addressed space as leaves.
use crate::hash::{digest_to_chunk_hash, hash_bytes_raw};
use crate::{verify_chunk, ChunkHash, CoreError, HashAlg, ManifestEntry as Entry};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const MAX_TREE_DEPTH: u32 = 12;
pub const FANOUT: usize = 64;

#[derive(Serialize, Deserialize)]
struct Node {
    depth: u32,
    entries: Vec<Entry>,
}

#[derive(Serialize)]
struct NodeRef<'a> {
    depth: u32,
    entries: &'a [Entry],
}

pub(crate) fn checked_size(entries: &[Entry]) -> Result<u64, CoreError> {
    entries.iter().try_fold(0u64, |total, entry| {
        if let Entry::Tree { depth, size, .. } = entry {
            if *size == 0 || !matches!(depth, Some(1..=MAX_TREE_DEPTH)) {
                return Err(CoreError::InvalidTree("invalid depth or empty subtree"));
            }
        }
        total
            .checked_add(entry.byte_len())
            .ok_or(CoreError::InvalidTree("size overflow"))
    })
}

/// Verify one level before requesting any of its children. Strictly decreasing
/// depth rules out back edges without rejecting shared DAG nodes.
pub fn children(alg: HashAlg, entry: &Entry, bytes: &[u8]) -> Result<Vec<Entry>, CoreError> {
    let Entry::Tree {
        hash,
        size,
        depth: Some(depth),
    } = entry
    else {
        return Err(CoreError::InvalidTree("missing tree depth"));
    };
    if !(1..=MAX_TREE_DEPTH).contains(depth) || bytes.len() > 16384 {
        return Err(CoreError::InvalidTree("node exceeds limits"));
    }
    verify_chunk(alg, hash, bytes.len() as u64, bytes)?;
    let node: Node =
        serde_json::from_slice(bytes).map_err(|_| CoreError::InvalidTree("invalid node JSON"))?;
    if node.depth != *depth
        || !(1..=FANOUT).contains(&node.entries.len())
        || serde_json::to_vec(&node).map_err(|_| CoreError::InvalidTree("invalid encoding"))?
            != bytes
    {
        return Err(CoreError::InvalidTree("noncanonical node, depth or fanout"));
    }
    for child in &node.entries {
        match child {
            Entry::Chunk { size, .. } if *depth == 1 && *size > 0 => {}
            Entry::Tree {
                depth: Some(d),
                hash: h,
                ..
            } if *depth > 1 && *d == depth - 1 && h != hash => {}
            _ => return Err(CoreError::InvalidTree("invalid child type, size or depth")),
        }
    }
    let actual = checked_size(&node.entries)?;
    if actual != *size {
        return Err(CoreError::SizeMismatch {
            hash: hash.clone(),
            expected: *size,
            actual,
        });
    }
    Ok(node.entries)
}

pub(crate) fn build(
    mut text: &str,
    limit: usize,
    alg: HashAlg,
    store: &mut HashMap<[u8; 32], (ChunkHash, Vec<u8>)>,
) -> Entry {
    use fastcdc::v2020::{FastCDC, MAXIMUM_MAX, MAXIMUM_MIN};
    let max = limit.min(MAXIMUM_MAX as usize) as u32;
    let mut entries = Vec::new();
    while !text.is_empty() {
        let mut end = if max < MAXIMUM_MIN {
            text.len().min(limit)
        } else {
            let avg = (max / 2).min(4_194_304);
            FastCDC::new(text.as_bytes(), (avg / 4).min(1_048_576), avg, max)
                .next()
                .unwrap()
                .length
        };
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let bytes = &text.as_bytes()[..end];
        let digest = hash_bytes_raw(alg, bytes);
        let hash = if let Some((existing_hash, _)) = store.get(&digest) {
            existing_hash.clone()
        } else {
            let hash = digest_to_chunk_hash(&digest);
            store.insert(digest, (hash.clone(), bytes.to_vec()));
            hash
        };
        entries.push(Entry::Chunk {
            hash,
            size: end as u64,
        });
        text = &text[end..];
    }
    let mut node_buf = Vec::with_capacity(512);
    // A 64-way tree covers every addressable Rust string within 12 levels.
    for depth in 1..=MAX_TREE_DEPTH {
        entries = entries
            .chunks(FANOUT)
            .map(|group| {
                let size = group.iter().map(Entry::byte_len).sum();
                node_buf.clear();
                serde_json::to_writer(
                    &mut node_buf,
                    &NodeRef {
                        depth,
                        entries: group,
                    },
                )
                .expect("scalar JSON fields");
                let digest = hash_bytes_raw(alg, &node_buf);
                let hash = if let Some((existing_hash, _)) = store.get(&digest) {
                    existing_hash.clone()
                } else {
                    let hash = digest_to_chunk_hash(&digest);
                    store.insert(digest, (hash.clone(), node_buf.clone()));
                    hash
                };
                Entry::Tree {
                    hash,
                    size,
                    depth: Some(depth),
                }
            })
            .collect();
        if entries.len() == 1 {
            return entries.pop().unwrap();
        }
    }
    unreachable!("tree exceeds address space")
}

/// Resolve batches from the outside in. Only distinct references need
/// fetching. Reconstruction independently verifies every occurrence.
pub fn missing_chunks(
    manifest: &crate::Manifest,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
) -> Result<Vec<ChunkHash>, CoreError> {
    use std::collections::{BTreeSet, HashSet};
    manifest.validate_structure()?;
    let mut seen = HashSet::new();
    let mut missing = BTreeSet::new();
    let mut pending = manifest.entries.clone();
    while let Some(entry) = pending.pop() {
        match &entry {
            Entry::Inline { .. } => {}
            Entry::Tree { hash, .. } | Entry::Chunk { hash, .. } => {
                if let Some(bytes) = chunks.get(hash) {
                    if entry.is_tree() && seen.insert(hash.clone()) {
                        pending.extend(children(manifest.hash_alg, &entry, bytes)?);
                    }
                } else {
                    missing.insert(hash.clone());
                }
            }
        }
    }
    Ok(missing.into_iter().collect())
}
