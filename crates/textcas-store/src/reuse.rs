//! Compare plaintext only after the normal integrity checks. Never carry evidence
//! across reads, operations or scopes.
use crate::StoreError;
use std::collections::HashMap;
use textcas_core::{reconstruct_text, ChunkHash, ChunkPayload, Manifest, ManifestEntry};
#[cfg(any(feature = "memory", feature = "fs", feature = "sqlite"))]
use textcas_core::{verify_chunk, HashAlg};

pub(crate) type Candidate<'a> = (&'a [ManifestEntry], &'a [ChunkPayload]);

pub(crate) fn same_bytes(a: &[u8], b: &[u8]) -> Result<(), StoreError> {
    if a != b {
        return Err(StoreError::Integrity(
            "different plaintext for the same content address".into(),
        ));
    }
    Ok(())
}

#[cfg(any(feature = "memory", feature = "fs", feature = "sqlite"))]
pub(crate) fn verify_existing(chunk: &ChunkPayload, decoded: &[u8]) -> Result<(), StoreError> {
    verify_chunk(
        HashAlg::Sha256,
        &chunk.hash,
        chunk.bytes.len() as u64,
        decoded,
    )?;
    same_bytes(&chunk.bytes, decoded)
}

// A split manifest store has no access to the chunk store. Check self-contained
// manifests here. TextCas also checks the returned version against the input.
#[cfg(any(feature = "memory", feature = "fs", feature = "sqlite"))]
pub(crate) fn verify_inline(
    stored: &Manifest,
    entries: &[ManifestEntry],
) -> Result<(), StoreError> {
    if stored
        .entries
        .iter()
        .chain(entries)
        .all(|e| matches!(e, ManifestEntry::Inline { .. }))
    {
        verify_stored(stored, HashMap::new(), Some((entries, &[])))?;
    }
    Ok(())
}

// Resolve the stored version first. Incoming bytes must never mask a missing
// stored block. Only after that can a repartitioned draft use supplied bodies
// alongside references to other blocks already persisted in this scope.
pub(crate) fn missing(
    stored: &Manifest,
    bodies: &mut HashMap<ChunkHash, Vec<u8>>,
    candidate: Option<Candidate<'_>>,
) -> Result<Vec<ChunkHash>, StoreError> {
    use textcas_core::tree::missing_chunks;
    let keys = missing_chunks(stored, bodies)?;
    let Some((entries, chunks)) = candidate else {
        return Ok(keys);
    };
    if !keys.is_empty() || entries == stored.entries {
        return Ok(keys);
    }
    for chunk in chunks {
        bodies
            .entry(chunk.hash.clone())
            .or_insert_with(|| chunk.bytes.clone());
    }
    let mut incoming = stored.clone();
    incoming.entries = entries.to_vec();
    Ok(missing_chunks(&incoming, bodies)?)
}

// The caller has checked the candidate's algorithm, total length and content hash,
// and normalized every incoming payload. A different chunking policy is allowed.
pub(crate) fn verify_stored(
    stored: &Manifest,
    bodies: HashMap<ChunkHash, Vec<u8>>,
    candidate: Option<Candidate<'_>>,
) -> Result<(), StoreError> {
    let original = reconstruct_text(stored, &bodies)?;
    let Some((entries, chunks)) = candidate else {
        return Ok(());
    };
    for chunk in chunks {
        if let Some(previous) = bodies.get(&chunk.hash) {
            same_bytes(previous, &chunk.bytes)?;
        }
    }
    // Identical references and identical payloads already establish equality.
    if entries != stored.entries {
        let mut incoming = stored.clone();
        incoming.entries = entries.to_vec();
        let text = reconstruct_text(&incoming, &bodies)?;
        same_bytes(original.as_bytes(), text.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use textcas_core::{hash_bytes, HashAlg};

    #[test]
    fn conflicting_bytes_after_verification_are_not_reused() {
        // Controlled stand-in at the post-verification boundary, no fake hash implementation.
        let hash = hash_bytes(HashAlg::Sha256, b"left");
        let stored = Manifest {
            schema: 1,
            scope_id: "s".into(),
            doc_id: "d".into(),
            version: 1,
            parent_version: None,
            restored_from: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            author: None,
            message: None,
            hash_alg: HashAlg::Sha256,
            total_bytes: 4,
            content_hash: hash.clone(),
            entries: vec![ManifestEntry::Chunk {
                hash: hash.clone(),
                size: 4,
            }],
        };
        let bodies = HashMap::from([(hash.clone(), b"left".to_vec())]);
        let candidate = [ChunkPayload {
            hash,
            bytes: b"east".to_vec(),
        }];
        assert!(matches!(
            verify_stored(&stored, bodies, Some((&stored.entries, &candidate))),
            Err(StoreError::Integrity(_))
        ));
    }
}
