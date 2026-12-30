//! Pure synchronous, zero-I/O core engine for **TextCAS** (*Text Content-Addressed Store*).
//!
//! This crate intentionally performs no filesystem, database, or network I/O so it can be
//! reused across CLIs, async servers, WASM builds, and FFI bindings.

pub mod chunker;
pub mod diff;
pub mod error;
pub mod hash;
pub mod manifest;
pub mod reconstruct;

pub use chunker::{
    chunk_text, ChunkConfig, ChunkPayload, ChunkStrategy, ChunkedDocument, DEFAULT_INLINE_THRESHOLD,
};
pub use diff::{
    execute_diff, execute_diff_against_text, execute_diff_with_options, format_unified_diff,
    plan_diff, plan_diff_against_text, DiffHunk, DiffLine, DiffLineKind, DiffOptions, DiffPlan,
    DiffPlanStats, DiffResult, DiffStats, InlineSpan, InlineSpanKind, PlanSegment,
};
pub use error::CoreError;
pub use hash::{
    hash_bytes, hash_str, validate_identifier, validate_rfc3339_timestamp, ChunkHash, HashAlg,
    StreamHasher,
};
pub use manifest::{Manifest, ManifestEntry, VersionSummary, SCHEMA_VERSION};
pub use reconstruct::{
    reconstruct_text, required_chunk_hashes, verify_chunk, verify_manifest_integrity, VerifyReport,
};

pub mod tree;
