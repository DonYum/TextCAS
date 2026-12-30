use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
#[cfg(not(all(
    not(target_arch = "wasm32"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "linux", target_os = "macos", target_os = "windows")
)))]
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

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[inline]
pub(crate) fn encode_digest_hex_stack(digest: &[u8; 32]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, &b) in digest.iter().enumerate() {
        out[i * 2] = HEX_LOWER[(b >> 4) as usize];
        out[i * 2 + 1] = HEX_LOWER[(b & 0x0f) as usize];
    }
    out
}

#[inline]
pub(crate) fn digest_to_chunk_hash(digest: &[u8; 32]) -> ChunkHash {
    let buf = encode_digest_hex_stack(digest);
    // SAFETY: `HEX_LOWER` only contains ASCII hex digits.
    let s = std::str::from_utf8(&buf)
        .expect("hex digits are ASCII")
        .to_owned();
    ChunkHash(s)
}

#[inline]
pub(crate) fn digest_matches_chunk_hash(digest: &[u8; 32], expected: &ChunkHash) -> bool {
    let buf = encode_digest_hex_stack(digest);
    buf.as_slice() == expected.as_str().as_bytes()
}

#[inline]
pub(crate) fn hash_bytes_raw(alg: HashAlg, bytes: &[u8]) -> [u8; 32] {
    match alg {
        HashAlg::Sha256 => {
            #[cfg(all(
                not(target_arch = "wasm32"),
                any(target_arch = "x86_64", target_arch = "aarch64"),
                any(target_os = "linux", target_os = "macos", target_os = "windows")
            ))]
            {
                let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
                let mut out = [0u8; 32];
                out.copy_from_slice(digest.as_ref());
                out
            }
            #[cfg(not(all(
                not(target_arch = "wasm32"),
                any(target_arch = "x86_64", target_arch = "aarch64"),
                any(target_os = "linux", target_os = "macos", target_os = "windows")
            )))]
            {
                let mut hasher = Sha256::new();
                hasher.update(bytes);
                hasher.finalize().into()
            }
        }
    }
}

/// Compute the cryptographic digest of raw bytes using the specified algorithm.
pub fn hash_bytes(alg: HashAlg, bytes: &[u8]) -> ChunkHash {
    let digest = hash_bytes_raw(alg, bytes);
    digest_to_chunk_hash(&digest)
}

/// Incremental streaming cryptographic hasher supporting [`HashAlg`].
#[derive(Clone)]
pub struct StreamHasher {
    #[cfg(all(
        not(target_arch = "wasm32"),
        any(target_arch = "x86_64", target_arch = "aarch64"),
        any(target_os = "linux", target_os = "macos", target_os = "windows")
    ))]
    inner: ring::digest::Context,
    #[cfg(not(all(
        not(target_arch = "wasm32"),
        any(target_arch = "x86_64", target_arch = "aarch64"),
        any(target_os = "linux", target_os = "macos", target_os = "windows")
    )))]
    inner: Sha256,
}

impl fmt::Debug for StreamHasher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamHasher")
            .field("alg", &"sha256")
            .finish()
    }
}

impl StreamHasher {
    pub fn new(alg: HashAlg) -> Self {
        match alg {
            HashAlg::Sha256 => {
                #[cfg(all(
                    not(target_arch = "wasm32"),
                    any(target_arch = "x86_64", target_arch = "aarch64"),
                    any(target_os = "linux", target_os = "macos", target_os = "windows")
                ))]
                {
                    Self {
                        inner: ring::digest::Context::new(&ring::digest::SHA256),
                    }
                }
                #[cfg(not(all(
                    not(target_arch = "wasm32"),
                    any(target_arch = "x86_64", target_arch = "aarch64"),
                    any(target_os = "linux", target_os = "macos", target_os = "windows")
                )))]
                {
                    Self {
                        inner: Sha256::new(),
                    }
                }
            }
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.inner.update(bytes);
    }

    pub(crate) fn finalize_raw(self) -> [u8; 32] {
        #[cfg(all(
            not(target_arch = "wasm32"),
            any(target_arch = "x86_64", target_arch = "aarch64"),
            any(target_os = "linux", target_os = "macos", target_os = "windows")
        ))]
        {
            let digest = self.inner.finish();
            let mut out = [0u8; 32];
            out.copy_from_slice(digest.as_ref());
            out
        }
        #[cfg(not(all(
            not(target_arch = "wasm32"),
            any(target_arch = "x86_64", target_arch = "aarch64"),
            any(target_os = "linux", target_os = "macos", target_os = "windows")
        )))]
        {
            self.inner.finalize().into()
        }
    }

    pub fn finalize(self) -> ChunkHash {
        let digest = self.finalize_raw();
        digest_to_chunk_hash(&digest)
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

/// Validate an RFC 3339 date-time string (e.g. `2026-12-30T09:00:00Z` or with fractional
/// seconds / numeric UTC offset `[+-]HH:MM`).
pub fn validate_rfc3339_timestamp(value: &str) -> Result<(), CoreError> {
    let err = || CoreError::InvalidTimestamp(value.to_string());
    let bytes = value.as_bytes();
    // Minimum length: "YYYY-MM-DDTHH:MM:SSZ" = 20 bytes
    if bytes.len() < 20 {
        return Err(err());
    }

    let parse_digits = |slice: &[u8]| -> Result<u32, CoreError> {
        if slice.is_empty() || !slice.iter().all(|b| b.is_ascii_digit()) {
            return Err(err());
        }
        let mut acc = 0u32;
        for &b in slice {
            acc = acc * 10 + (b - b'0') as u32;
        }
        Ok(acc)
    };

    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return Err(err());
    }

    let year = parse_digits(&bytes[0..4])?;
    let month = parse_digits(&bytes[5..7])?;
    let day = parse_digits(&bytes[8..10])?;
    let hour = parse_digits(&bytes[11..13])?;
    let minute = parse_digits(&bytes[14..16])?;
    let second = parse_digits(&bytes[17..19])?;

    if !(1..=12).contains(&month) {
        return Err(err());
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return Err(err()),
    };
    if !(1..=max_day).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return Err(err());
    }

    let mut idx = 19;
    if idx < bytes.len() && bytes[idx] == b'.' {
        idx += 1;
        let frac_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == frac_start {
            return Err(err());
        }
    }

    if idx >= bytes.len() {
        return Err(err());
    }

    match bytes[idx] {
        b'Z' | b'z' => {
            if idx + 1 != bytes.len() {
                return Err(err());
            }
        }
        b'+' | b'-' => {
            if idx + 6 != bytes.len() || bytes[idx + 3] != b':' {
                return Err(err());
            }
            let off_h = parse_digits(&bytes[idx + 1..idx + 3])?;
            let off_m = parse_digits(&bytes[idx + 4..idx + 6])?;
            if off_h > 23 || off_m > 59 {
                return Err(err());
            }
        }
        _ => return Err(err()),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn accelerated_sha256_matches_portable_sha2_and_streaming() {
        for len in [0usize, 1, 31, 55, 56, 63, 64, 65, 128, 1024, 65537] {
            let data: Vec<u8> = (0..len).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
            let expected = hex::encode(Sha256::digest(&data));
            let actual = hash_bytes(HashAlg::Sha256, &data);
            assert_eq!(actual.as_str(), expected, "mismatch at len={len}");

            let mut stream = StreamHasher::new(HashAlg::Sha256);
            for chunk in data.chunks(37) {
                stream.update(chunk);
            }
            assert_eq!(stream.finalize().as_str(), expected, "stream mismatch at len={len}");
        }
    }
}
