use thiserror::Error;

use crate::hash::ChunkHash;

/// Errors returned by the pure Sans-I/O `textcas-core` engine.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CoreError {
    #[error("invalid {kind}: {reason}")]
    InvalidIdentifier { kind: &'static str, reason: String },

    #[error("invalid hash '{0}': expected 64 lowercase hex characters")]
    InvalidHash(String),

    #[error("unsupported manifest schema version: {0} (expected 1)")]
    UnsupportedSchema(u32),

    #[error("unsupported manifest entry type in v0.1: '{0}'")]
    UnsupportedEntryType(&'static str),

    #[error("invalid tree: {0}")]
    InvalidTree(&'static str),

    #[error("invalid version number: {0} (must be >= 1)")]
    InvalidVersion(u64),

    #[error("invalid parent_version {parent_version} for version {version} (expected version - 1, or null for v1)")]
    InvalidParentVersion { version: u64, parent_version: u64 },

    #[error("invalid restored_from {restored_from} for version {version} (must satisfy 1 <= restored_from < version)")]
    InvalidRestoredFrom { version: u64, restored_from: u64 },

    #[error("invalid RFC 3339 timestamp: '{0}'")]
    InvalidTimestamp(String),

    #[error("manifest {field} mismatch: expected '{expected}', got '{actual}'")]
    ManifestIdentityMismatch {
        field: &'static str,
        expected: String,
        actual: String,
    },

    #[error("missing required chunk: {hash}")]
    MissingChunk { hash: ChunkHash },

    #[error("chunk hash mismatch: expected {expected}, got {actual}")]
    HashMismatch {
        expected: ChunkHash,
        actual: ChunkHash,
    },

    #[error("chunk size mismatch for {hash}: expected {expected} bytes, got {actual} bytes")]
    SizeMismatch {
        hash: ChunkHash,
        expected: u64,
        actual: u64,
    },

    #[error("chunk {hash} payload is not valid UTF-8")]
    InvalidUtf8 { hash: ChunkHash },

    #[error("manifest total_bytes mismatch: header claims {expected}, entries sum to {actual}")]
    TotalBytesMismatch { expected: u64, actual: u64 },

    #[error("manifest content_hash mismatch: expected {expected}, reconstructed {actual}")]
    ContentHashMismatch {
        expected: ChunkHash,
        actual: ChunkHash,
    },

    #[error("cannot diff manifests with different hash algorithms ({old:?} vs {new:?})")]
    HashAlgorithmMismatch {
        old: crate::hash::HashAlg,
        new: crate::hash::HashAlg,
    },

    #[error("invalid diff plan: {0}")]
    InvalidDiffPlan(String),
}
