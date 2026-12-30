//! Physical encoding is below the plaintext integrity boundary.
use crate::StoreError;
use textcas_core::ChunkHash;

const MAGIC: &[u8] = b"\xffTCZ\x01";
#[cfg(feature = "zstd")]
const MAX_RAW: usize = 64 * 1024 * 1024;

pub(crate) fn encode(raw: &[u8], compress: bool) -> Result<Vec<u8>, StoreError> {
    if compress {
        #[cfg(not(feature = "zstd"))]
        return Err(StoreError::CompressionUnavailable);
        #[cfg(feature = "zstd")]
        if raw.len() <= MAX_RAW {
            let frame = zstd::bulk::compress(raw, 3)?;
            if frame.len() + MAGIC.len() + 4 < raw.len() {
                let mut buf = MAGIC.to_vec();
                buf.extend_from_slice(&(raw.len() as u32).to_le_bytes());
                buf.extend(frame);
                return Ok(buf);
            }
        }
    }
    Ok(raw.to_vec())
}

pub(crate) fn decode(_hash: &ChunkHash, data: Vec<u8>) -> Result<Vec<u8>, StoreError> {
    let Some(_rest) = data.strip_prefix(MAGIC) else {
        return Ok(data);
    };
    #[cfg(not(feature = "zstd"))]
    return Err(StoreError::CompressionUnavailable);
    #[cfg(feature = "zstd")]
    {
        let len = u32::from_le_bytes(
            _rest
                .get(..4)
                .ok_or(StoreError::InvalidCompression)?
                .try_into()
                .unwrap(),
        ) as usize;
        if len > MAX_RAW || len <= data.len() {
            return Err(StoreError::InvalidCompression);
        }
        let raw =
            zstd::bulk::decompress(&_rest[4..], len).map_err(|_| StoreError::InvalidCompression)?;
        textcas_core::verify_chunk(textcas_core::HashAlg::Sha256, _hash, len as u64, &raw)?;
        Ok(raw)
    }
}

#[cfg(feature = "zstd")]
use crate::{ChunkMaintenance, ChunkStore, ChunkStoreStats, StoredChunkMeta};
#[cfg(feature = "zstd")]
use textcas_core::ChunkPayload;

/// Selects compression for new writes. Existing addresses are immutable.
/// Mixed stores remain readable with compression disabled at runtime.
#[cfg(feature = "zstd")]
#[derive(Clone)]
pub struct CompressedChunkStore<C> {
    inner: C,
    enabled: bool,
}
#[cfg(feature = "zstd")]
impl<C> CompressedChunkStore<C> {
    pub fn new(inner: C) -> Self {
        Self {
            inner,
            enabled: true,
        }
    }
    pub fn with_compression(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

#[cfg(feature = "zstd")]
#[async_trait::async_trait]
impl<C: ChunkStore> ChunkStore for CompressedChunkStore<C> {
    fn publication_lock_path(&self, scope: &str) -> Option<std::path::PathBuf> {
        self.inner.publication_lock_path(scope)
    }
    fn storage_identity(&self) -> Option<String> {
        self.inner.storage_identity()
    }
    fn compress_writes(&self) -> bool {
        self.enabled
    }
    async fn put_chunks(&self, scope: &str, chunks: &[ChunkPayload]) -> Result<usize, StoreError> {
        self.inner
            .put_with_encoding(scope, chunks, self.enabled)
            .await
    }
    async fn put_with_encoding(
        &self,
        scope: &str,
        chunks: &[ChunkPayload],
        compress: bool,
    ) -> Result<usize, StoreError> {
        self.inner.put_with_encoding(scope, chunks, compress).await
    }

    async fn get_chunks(
        &self,
        scope: &str,
        hashes: &[ChunkHash],
    ) -> Result<std::collections::HashMap<ChunkHash, Vec<u8>>, StoreError> {
        let chunks = self.inner.get_chunks(scope, hashes).await?;
        for (hash, bytes) in &chunks {
            textcas_core::verify_chunk(
                textcas_core::HashAlg::Sha256,
                hash,
                bytes.len() as u64,
                bytes,
            )?;
        }
        Ok(chunks)
    }
    async fn has_chunk(&self, scope: &str, hash: &ChunkHash) -> Result<bool, StoreError> {
        self.inner.has_chunk(scope, hash).await
    }
    async fn chunk_stats(&self, scope: &str) -> Result<ChunkStoreStats, StoreError> {
        self.inner.chunk_stats(scope).await
    }
}

#[cfg(feature = "zstd")]
#[async_trait::async_trait]
impl<C: ChunkMaintenance> ChunkMaintenance for CompressedChunkStore<C> {
    async fn list_scope_chunks(&self, scope_id: &str) -> Result<Vec<StoredChunkMeta>, StoreError> {
        self.inner.list_scope_chunks(scope_id).await
    }

    async fn delete_chunks(
        &self,
        scope_id: &str,
        hashes: &[ChunkHash],
        created_before_unix: Option<(i64, u32)>,
    ) -> Result<(u64, u64), StoreError> {
        self.inner
            .delete_chunks(scope_id, hashes, created_before_unix)
            .await
    }

    async fn delete_scope_chunks(&self, scope_id: &str) -> Result<(u64, u64), StoreError> {
        self.inner.delete_scope_chunks(scope_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_frame_or_missing_feature() {
        let hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, "abc");
        let error = decode(&hash, MAGIC.to_vec()).unwrap_err();
        #[cfg(feature = "zstd")]
        assert!(matches!(error, StoreError::InvalidCompression));
        #[cfg(not(feature = "zstd"))]
        assert!(matches!(error, StoreError::CompressionUnavailable));
    }
}
