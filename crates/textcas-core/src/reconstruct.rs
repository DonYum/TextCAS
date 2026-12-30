use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::hash::{hash_bytes, ChunkHash, HashAlg};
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

/// Collect the deduplicated, sorted list of chunk hashes required to reconstruct `manifest`.
pub fn required_chunk_hashes(manifest: &Manifest) -> Result<Vec<ChunkHash>, CoreError> {
    manifest.validate_structure()?;
    manifest.ensure_v01_entries_supported()?;

    let mut set = BTreeSet::new();
    for entry in &manifest.entries {
        if let ManifestEntry::Chunk { hash, .. } = entry {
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
    let actual_hash = hash_bytes(alg, bytes);
    if &actual_hash != expected_hash {
        return Err(CoreError::HashMismatch {
            expected: expected_hash.clone(),
            actual: actual_hash,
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
    manifest.validate_structure()?;
    manifest.ensure_v01_entries_supported()?;

    let mut output = String::with_capacity(manifest.total_bytes as usize);
    for entry in &manifest.entries {
        match entry {
            ManifestEntry::Inline { text } => output.push_str(text),
            ManifestEntry::Chunk { hash, size } => {
                let bytes = chunks
                    .get(hash)
                    .ok_or_else(|| CoreError::MissingChunk { hash: hash.clone() })?;
                let verified = verify_chunk(manifest.hash_alg, hash, *size, bytes)?;
                output.push_str(verified);
            }
            ManifestEntry::Tree { .. } => {
                return Err(CoreError::UnsupportedEntryType("tree"));
            }
        }
    }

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

    Ok(output)
}

/// Verify structural and cryptographic integrity of a manifest and all its referenced chunks.
pub fn verify_manifest_integrity(
    manifest: &Manifest,
    chunks: &HashMap<ChunkHash, Vec<u8>>,
) -> Result<VerifyReport, CoreError> {
    let _reconstructed = reconstruct_text(manifest, chunks)?;

    let mut inline_entries = 0usize;
    let mut chunk_entries = 0usize;
    let mut unique = BTreeSet::new();
    for entry in &manifest.entries {
        match entry {
            ManifestEntry::Inline { .. } => inline_entries += 1,
            ManifestEntry::Chunk { hash, .. } => {
                chunk_entries += 1;
                unique.insert(hash.clone());
            }
            ManifestEntry::Tree { .. } => {
                return Err(CoreError::UnsupportedEntryType("tree"));
            }
        }
    }

    Ok(VerifyReport {
        scope_id: manifest.scope_id.clone(),
        doc_id: manifest.doc_id.clone(),
        version: manifest.version,
        total_bytes: manifest.total_bytes,
        content_hash: manifest.content_hash.clone(),
        inline_entries,
        chunk_entries,
        unique_chunks_verified: unique.len(),
    })
}
