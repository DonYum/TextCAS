use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::hash::{digest_matches_chunk_hash, digest_to_chunk_hash, hash_bytes, hash_bytes_raw, ChunkHash, HashAlg};
use crate::manifest::{Manifest, ManifestEntry};

/// Report produced by [`verify_manifest_integrity`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub scope_id: String,
    pub doc_id: String,
    pub version: u64,
    pub total_bytes: u64,
    pub content_hash: ChunkHash,
    pub inline_entries: usize,
    pub chunk_entries: usize,
    pub unique_chunks_verified: usize,
}

/// Collect the deduplicated, sorted list of chunk hashes directly referenced by `manifest`.
pub fn required_chunk_hashes(manifest: &Manifest) -> Result<Vec<ChunkHash>, CoreError> {
    manifest.validate_structure()?;

    let mut set = BTreeSet::new();
    for entry in &manifest.entries {
        if let ManifestEntry::Chunk { hash, .. } | ManifestEntry::Tree { hash, .. } = entry {
            set.insert(hash.clone());
        }
    }
    Ok(set.into_iter().collect())
}

/// Verify a single chunk's size, hash digest, and UTF-8 validity.
pub fn verify_chunk<'a>(
    alg: HashAlg,
    expected_hash: &ChunkHash,
    expected_size: u64,
    bytes: &'a [u8],
) -> Result<&'a str, CoreError> {
    let actual_size = bytes.len() as u64;
    if actual_size != expected_size {
        return Err(CoreError::SizeMismatch {
            hash: expected_hash.clone(),
            expected: expected_size,
            actual: actual_size,
        });
    }
    let actual_digest = hash_bytes_raw(alg, bytes);
    if !digest_matches_chunk_hash(&actual_digest, expected_hash) {
        return Err(CoreError::HashMismatch {
            expected: expected_hash.clone(),
            actual: digest_to_chunk_hash(&actual_digest),
        });
    }
    std::str::from_utf8(bytes).map_err(|_| CoreError::InvalidUtf8 {
        hash: expected_hash.clone(),
    })
}

/// Reconstruct the complete UTF-8 text from `manifest` and its resolved chunks,
/// verifying every chunk hash, byte length, UTF-8 validity, and overall `content_hash`.
pub fn reconstruct_text(
    manifest: &Manifest,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
) -> Result<String, CoreError> {
    Ok(reconstruct(manifest, chunks)?.0)
}

#[derive(Default)]
struct Counts {
    inline: usize,
    leaves: usize,
    unique: BTreeSet<ChunkHash>,
}

fn append(
    alg: HashAlg,
    entries: &[ManifestEntry],
    chunks: &HashMap<ChunkHash, Vec<u8>>,
    output: &mut String,
    counts: &mut Counts,
) -> Result<(), CoreError> {
    for entry in entries {
        match entry {
            ManifestEntry::Inline { text } => {
                counts.inline += 1;
                output.push_str(text);
            }
            ManifestEntry::Chunk { hash, .. } | ManifestEntry::Tree { hash, .. } => {
                let bytes = chunks
                    .get(hash)
                    .ok_or_else(|| CoreError::MissingChunk { hash: hash.clone() })?;
                counts.unique.insert(hash.clone());
                if entry.is_tree() {
                    append(
                        alg,
                        &crate::tree::children(alg, entry, bytes)?,
                        chunks,
                        output,
                        counts,
                    )?;
                } else {
                    counts.leaves += 1;
                    output.push_str(verify_chunk(alg, hash, entry.byte_len(), bytes)?);
                }
            }
        }
    }
    Ok(())
}

fn reconstruct(
    manifest: &Manifest,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
) -> Result<(String, Counts), CoreError> {
    manifest.validate_structure()?;
    let mut output = String::new();
    let mut counts = Counts::default();
    append(
        manifest.hash_alg,
        &manifest.entries,
        chunks,
        &mut output,
        &mut counts,
    )?;

    if output.len() as u64 != manifest.total_bytes {
        return Err(CoreError::TotalBytesMismatch {
            expected: manifest.total_bytes,
            actual: output.len() as u64,
        });
    }

    let actual_content_hash = hash_bytes(manifest.hash_alg, output.as_bytes());
    if actual_content_hash != manifest.content_hash {
        return Err(CoreError::ContentHashMismatch {
            expected: manifest.content_hash.clone(),
            actual: actual_content_hash,
        });
    }

    Ok((output, counts))
}

/// Verify structural and cryptographic integrity of a manifest and all its referenced chunks.
pub fn verify_manifest_integrity(
    manifest: &Manifest,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
) -> Result<VerifyReport, CoreError> {
    let (_, counts) = reconstruct(manifest, chunks)?;
    Ok(VerifyReport {
        scope_id: manifest.scope_id.clone(),
        doc_id: manifest.doc_id.clone(),
        version: manifest.version,
        total_bytes: manifest.total_bytes,
        content_hash: manifest.content_hash.clone(),
        inline_entries: counts.inline,
        chunk_entries: counts.leaves,
        unique_chunks_verified: counts.unique.len(),
    })
}
