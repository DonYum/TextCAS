use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::hash::{validate_identifier, validate_rfc3339_timestamp, ChunkHash, HashAlg};

/// Current TextCAS manifest schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// Ordered entry inside a TextCAS [`Manifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ManifestEntry {
    /// Short UTF-8 segment stored inline in the manifest.
    Inline { text: String },
    /// Reference to an immutable content-addressed leaf chunk in `(scope_id, hash)`.
    Chunk { hash: ChunkHash, size: u64 },
    /// Reserved for recursive sub-manifest chunk trees in post-v0.1 releases.
    Tree {
        hash: ChunkHash,
        size: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depth: Option<u32>,
    },
}

impl ManifestEntry {
    /// Exact UTF-8 byte length contributed by this entry.
    pub fn byte_len(&self) -> u64 {
        match self {
            ManifestEntry::Inline { text } => text.len() as u64,
            ManifestEntry::Chunk { size, .. } => *size,
            ManifestEntry::Tree { size, .. } => *size,
        }
    }

    pub fn is_tree(&self) -> bool {
        matches!(self, ManifestEntry::Tree { .. })
    }
}

/// Structured version manifest (Schema 1) conforming to `spec/manifest.schema.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub hash_alg: HashAlg,
    pub scope_id: String,
    pub doc_id: String,
    pub version: u64,
    #[serde(default)]
    pub parent_version: Option<u64>,
    #[serde(default)]
    pub restored_from: Option<u64>,
    pub created_at: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    pub total_bytes: u64,
    pub content_hash: ChunkHash,
    pub entries: Vec<ManifestEntry>,
}

/// Lightweight version metadata returned by `list_versions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionSummary {
    pub scope_id: String,
    pub doc_id: String,
    pub version: u64,
    pub parent_version: Option<u64>,
    pub restored_from: Option<u64>,
    pub created_at: String,
    pub author: Option<String>,
    pub message: Option<String>,
    pub total_bytes: u64,
    pub content_hash: ChunkHash,
    pub entry_count: usize,
    pub chunk_count: usize,
}

impl Manifest {
    /// Validate structural invariants that do not require loading chunk bodies.
    pub fn validate_structure(&self) -> Result<(), CoreError> {
        if self.schema != SCHEMA_VERSION {
            return Err(CoreError::UnsupportedSchema(self.schema));
        }
        validate_identifier("scope_id", &self.scope_id)?;
        validate_identifier("doc_id", &self.doc_id)?;
        if self.version == 0 {
            return Err(CoreError::InvalidVersion(self.version));
        }
        if let Some(pv) = self.parent_version {
            if self.version == 1 || pv != self.version - 1 {
                return Err(CoreError::InvalidParentVersion {
                    version: self.version,
                    parent_version: pv,
                });
            }
        }
        if let Some(rf) = self.restored_from {
            if rf == 0 || rf >= self.version {
                return Err(CoreError::InvalidRestoredFrom {
                    version: self.version,
                    restored_from: rf,
                });
            }
        }
        validate_rfc3339_timestamp(&self.created_at)?;

        let computed_bytes: u64 = self.entries.iter().map(ManifestEntry::byte_len).sum();
        if computed_bytes != self.total_bytes {
            return Err(CoreError::TotalBytesMismatch {
                expected: self.total_bytes,
                actual: computed_bytes,
            });
        }
        Ok(())
    }

    /// Verify that this manifest's internal identity (`scope_id`, `doc_id`, and optionally
    /// `version`) matches the storage/query key it was retrieved under.
    pub fn validate_identity(
        &self,
        expected_scope_id: &str,
        expected_doc_id: &str,
        expected_version: Option<u64>,
    ) -> Result<(), CoreError> {
        if self.scope_id != expected_scope_id {
            return Err(CoreError::ManifestIdentityMismatch {
                field: "scope_id",
                expected: expected_scope_id.to_string(),
                actual: self.scope_id.clone(),
            });
        }
        if self.doc_id != expected_doc_id {
            return Err(CoreError::ManifestIdentityMismatch {
                field: "doc_id",
                expected: expected_doc_id.to_string(),
                actual: self.doc_id.clone(),
            });
        }
        if let Some(ver) = expected_version {
            if self.version != ver {
                return Err(CoreError::ManifestIdentityMismatch {
                    field: "version",
                    expected: ver.to_string(),
                    actual: self.version.to_string(),
                });
            }
        }
        Ok(())
    }

    /// Reject reserved `tree` entries that v0.1 single-layer processing does not expand yet.
    pub fn ensure_v01_entries_supported(&self) -> Result<(), CoreError> {
        if self.entries.iter().any(ManifestEntry::is_tree) {
            return Err(CoreError::UnsupportedEntryType("tree"));
        }
        Ok(())
    }

    /// Project this manifest into a lightweight [`VersionSummary`].
    pub fn summary(&self) -> VersionSummary {
        let chunk_count = self
            .entries
            .iter()
            .filter(|e| matches!(e, ManifestEntry::Chunk { .. }))
            .count();
        VersionSummary {
            scope_id: self.scope_id.clone(),
            doc_id: self.doc_id.clone(),
            version: self.version,
            parent_version: self.parent_version,
            restored_from: self.restored_from,
            created_at: self.created_at.clone(),
            author: self.author.clone(),
            message: self.message.clone(),
            total_bytes: self.total_bytes,
            content_hash: self.content_hash.clone(),
            entry_count: self.entries.len(),
            chunk_count,
        }
    }
}
