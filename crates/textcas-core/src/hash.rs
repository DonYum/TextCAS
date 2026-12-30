use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

use crate::error::CoreError;

/// Supported cryptographic hash algorithms in TextCAS manifests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HashAlg {
    #[default]
    Sha256,
}

impl HashAlg {
    pub fn as_str(&self) -> &'static str {
        match self {
            HashAlg::Sha256 => "sha256",
        }
    }
}

impl fmt::Display for HashAlg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validated lowercase 64-hex-character cryptographic digest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChunkHash(String);

impl ChunkHash {
    /// Parse and validate a lowercase 64-character hex digest.
    pub fn parse(value: impl Into<String>) -> Result<Self, CoreError> {
        let s = value.into();
        if s.len() != 64 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(CoreError::InvalidHash(s));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for ChunkHash {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ChunkHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for ChunkHash {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ChunkHash {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        ChunkHash::parse(raw).map_err(serde::de::Error::custom)
    }
}

/// Compute the cryptographic digest of raw bytes using the specified algorithm.
pub fn hash_bytes(alg: HashAlg, bytes: &[u8]) -> ChunkHash {
    match alg {
        HashAlg::Sha256 => {
            let mut hasher = Sha256::new();
            hasher.update(bytes);
            let digest = hasher.finalize();
            ChunkHash(hex::encode(digest))
        }
    }
}

/// Compute the cryptographic digest of a UTF-8 string slice.
pub fn hash_str(alg: HashAlg, text: &str) -> ChunkHash {
    hash_bytes(alg, text.as_bytes())
}

/// Validate a `scope_id` or `doc_id` according to `spec/README.md` §1.
pub fn validate_identifier(kind: &'static str, value: &str) -> Result<(), CoreError> {
    if value.is_empty() {
        return Err(CoreError::InvalidIdentifier {
            kind,
            reason: "must not be empty".to_string(),
        });
    }
    if value.len() > 256 {
        return Err(CoreError::InvalidIdentifier {
            kind,
            reason: format!("exceeds 256 bytes (got {})", value.len()),
        });
    }
    if value.as_bytes().contains(&0) {
        return Err(CoreError::InvalidIdentifier {
            kind,
            reason: "must not contain NUL byte".to_string(),
        });
    }
    Ok(())
}
