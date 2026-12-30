//! Pure synchronous WebAssembly / TypeScript bindings for [`textcas_core`].
//!
//! This crate wraps the Sans-I/O `textcas-core` engine with `wasm-bindgen` so browsers,
//! desktop shells, and Node.js runtimes can compute chunking, verification, reconstruction,
//! and two-stage / draft diffs locally with zero network round-trips and zero `tokio` or OS
//! I/O dependencies.

use std::collections::HashMap;

use js_sys::{Error as JsError, Map as JsMap, Object, Reflect, Uint8Array};
use serde::{Deserialize, Serialize, Serializer};
use textcas_core::{
    chunk_text, execute_diff, execute_diff_against_text, execute_diff_with_options,
    format_unified_diff, hash_str, plan_diff, plan_diff_against_text, reconstruct_text,
    required_chunk_hashes, verify_manifest_integrity, ChunkConfig, ChunkHash, ChunkStrategy,
    CoreError, DiffOptions, DiffPlan, DiffResult, HashAlg, Manifest, ManifestEntry,
    DEFAULT_INLINE_THRESHOLD,
};
use wasm_bindgen::prelude::*;

#[wasm_bindgen(typescript_custom_section)]
const TS_TYPES: &str = r#"
export type HashAlg = "sha256";

export type ChunkStrategy =
  | "markdown"
  | "paragraph"
  | "markdown_semantic"
  | "blank_line_paragraph";

export interface ChunkConfig {
  inline_threshold?: number;
  max_chunk_bytes?: number | null;
  strategy?: ChunkStrategy;
  hash_alg?: HashAlg;
}

export interface InlineManifestEntry {
  type: "inline";
  text: string;
}

export interface ChunkManifestEntry {
  type: "chunk";
  hash: string;
  size: number;
}

export interface TreeManifestEntry {
  type: "tree";
  hash: string;
  size: number;
  depth?: number | null;
}

export type ManifestEntry =
  | InlineManifestEntry
  | ChunkManifestEntry
  | TreeManifestEntry;

export interface Manifest {
  schema: number;
  hash_alg: HashAlg;
  scope_id: string;
  doc_id: string;
  version: number;
  parent_version?: number | null;
  restored_from?: number | null;
  created_at: string;
  author?: string | null;
  message?: string | null;
  total_bytes: number;
  content_hash: string;
  entries: ManifestEntry[];
}

export interface ChunkPayload {
  hash: string;
  size: number;
  text: string;
  bytes: Uint8Array;
}

export interface ChunkedDocument {
  entries: ManifestEntry[];
  chunks: ChunkPayload[];
  total_bytes: number;
  content_hash: string;
}

export type ChunkValue = string | Uint8Array;
export type ChunkMap = Record<string, ChunkValue> | Map<string, ChunkValue>;

export interface Range {
  start: number;
  end: number;
}

export interface UnchangedPlanSegment {
  kind: "unchanged";
  old_entry_range: Range;
  new_entry_range: Range;
  old_byte_range: Range;
  new_byte_range: Range;
  skipped_chunks: number;
}

export interface ChangedPlanSegment {
  kind: "changed";
  old_entry_range: Range;
  new_entry_range: Range;
  old_byte_range: Range;
  new_byte_range: Range;
}

export type PlanSegment = UnchangedPlanSegment | ChangedPlanSegment;

export interface DiffPlanStats {
  is_identical: boolean;
  unchanged_entries: number;
  skipped_chunks: number;
  required_unique_chunks: number;
  changed_segments: number;
}

export interface DiffPlan {
  segments: PlanSegment[];
  required_hashes: string[];
  stats: DiffPlanStats;
}

export interface DiffOptions {
  context_lines?: number | null;
  inline_diff?: boolean;
}

export type DiffLineKind = "equal" | "delete" | "insert";
export type InlineSpanKind = "equal" | "delete" | "insert";

export interface InlineSpan {
  kind: InlineSpanKind;
  byte_range: Range;
}

export interface DiffLine {
  kind: DiffLineKind;
  text: string;
  inline_spans?: InlineSpan[];
}

export interface DiffHunk {
  old_entry_range: Range;
  new_entry_range: Range;
  old_byte_range: Range;
  new_byte_range: Range;
  old_start_line?: number | null;
  old_line_count: number;
  new_start_line?: number | null;
  new_line_count: number;
  lines: DiffLine[];
}

export interface DiffStats {
  is_identical: boolean;
  skipped_chunks: number;
  loaded_chunks: number;
  hunks: number;
  added_lines: number;
  deleted_lines: number;
}

export interface DiffResult {
  scope_id: string;
  doc_id: string;
  old_version: number;
  new_version: number | null;
  new_label?: string | null;
  hunks: DiffHunk[];
  stats: DiffStats;
}

export interface VerifyReport {
  scope_id: string;
  doc_id: string;
  version: number;
  total_bytes: number;
  content_hash: string;
  inline_entries: number;
  chunk_entries: number;
  unique_chunks_verified: number;
}

export interface TextCasError extends Error {
  code?: string;
}
"#;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "ChunkConfig | undefined")]
    pub type JsChunkConfig;

    #[wasm_bindgen(typescript_type = "ChunkedDocument")]
    pub type JsChunkedDocument;

    #[wasm_bindgen(typescript_type = "Manifest")]
    pub type JsManifest;

    #[wasm_bindgen(typescript_type = "ChunkMap")]
    pub type JsChunkMap;

    #[wasm_bindgen(typescript_type = "DiffPlan")]
    pub type JsDiffPlan;

    #[wasm_bindgen(typescript_type = "DiffOptions | undefined")]
    pub type JsDiffOptions;

    #[wasm_bindgen(typescript_type = "DiffResult")]
    pub type JsDiffResult;

    #[wasm_bindgen(typescript_type = "VerifyReport")]
    pub type JsVerifyReport;

    #[wasm_bindgen(typescript_type = "string[]")]
    pub type JsStringArray;
}

#[derive(Debug, Default, Deserialize)]
struct ChunkConfigInput {
    #[serde(default)]
    inline_threshold: Option<usize>,
    #[serde(default)]
    max_chunk_bytes: Option<usize>,
    #[serde(default)]
    strategy: Option<String>,
    #[serde(default)]
    hash_alg: Option<HashAlg>,
}

#[derive(Debug, Serialize)]
struct WasmChunkPayload {
    hash: ChunkHash,
    size: u64,
    text: String,
    #[serde(serialize_with = "serialize_bytes")]
    bytes: Vec<u8>,
}

#[derive(Debug, Serialize)]
struct WasmChunkedDocument {
    entries: Vec<ManifestEntry>,
    chunks: Vec<WasmChunkPayload>,
    total_bytes: u64,
    content_hash: ChunkHash,
}

fn serialize_bytes<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_bytes(bytes)
}

fn parse_chunk_config_input(input: ChunkConfigInput) -> Result<ChunkConfig, String> {
    let strategy = match input.strategy.as_deref() {
        None | Some("markdown") | Some("markdown_semantic") => ChunkStrategy::MarkdownSemantic,
        Some("paragraph") | Some("blank_line_paragraph") => ChunkStrategy::BlankLineParagraph,
        Some(other) => {
            return Err(format!(
                "unsupported chunk strategy '{other}': expected 'markdown' or 'paragraph'"
            ));
        }
    };
    Ok(ChunkConfig {
        inline_threshold: input.inline_threshold.unwrap_or(DEFAULT_INLINE_THRESHOLD),
        max_chunk_bytes: input.max_chunk_bytes,
        strategy,
        hash_alg: input.hash_alg.unwrap_or(HashAlg::Sha256),
    })
}

fn core_error_code(err: &CoreError) -> &'static str {
    match err {
        CoreError::InvalidIdentifier { .. } => "invalid_identifier",
        CoreError::InvalidHash(_) => "invalid_hash",
        CoreError::UnsupportedSchema(_) => "unsupported_schema",
        CoreError::UnsupportedEntryType(_) => "unsupported_entry_type",
        CoreError::InvalidTree(_) => "invalid_tree",
        CoreError::InvalidVersion(_) => "invalid_version",
        CoreError::InvalidParentVersion { .. } => "invalid_parent_version",
        CoreError::InvalidRestoredFrom { .. } => "invalid_restored_from",
        CoreError::InvalidTimestamp(_) => "invalid_timestamp",
        CoreError::ManifestIdentityMismatch { .. } => "manifest_identity_mismatch",
        CoreError::MissingChunk { .. } => "missing_chunk",
        CoreError::HashMismatch { .. } => "hash_mismatch",
        CoreError::SizeMismatch { .. } => "size_mismatch",
        CoreError::InvalidUtf8 { .. } => "invalid_utf8",
        CoreError::TotalBytesMismatch { .. } => "total_bytes_mismatch",
        CoreError::ContentHashMismatch { .. } => "content_hash_mismatch",
        CoreError::HashAlgorithmMismatch { .. } => "hash_algorithm_mismatch",
        CoreError::InvalidDiffPlan(_) => "invalid_diff_plan",
    }
}

fn js_error_with_code(code: &str, message: &str) -> JsValue {
    let err = JsError::new(message);
    let _ = Reflect::set(
        err.as_ref(),
        &JsValue::from_str("code"),
        &JsValue::from_str(code),
    );
    err.into()
}

fn core_err_to_js(err: CoreError) -> JsValue {
    js_error_with_code(core_error_code(&err), &err.to_string())
}

fn to_js_value<T: Serialize>(value: &T) -> Result<JsValue, JsValue> {
    let serializer = serde_wasm_bindgen::Serializer::new()
        .serialize_maps_as_objects(true)
        .serialize_missing_as_null(true);
    value
        .serialize(&serializer)
        .map_err(|e| js_error_with_code("serialization_error", &e.to_string()))
}

fn from_js_value<T: for<'de> Deserialize<'de>>(value: JsValue, label: &str) -> Result<T, JsValue> {
    serde_wasm_bindgen::from_value(value)
        .map_err(|e| js_error_with_code("invalid_argument", &format!("invalid {label}: {e}")))
}

fn parse_optional_chunk_config(config: Option<JsChunkConfig>) -> Result<ChunkConfig, JsValue> {
    let Some(raw) = config else {
        return Ok(ChunkConfig::default());
    };
    let val: JsValue = raw.into();
    if val.is_undefined() || val.is_null() {
        return Ok(ChunkConfig::default());
    }
    let input: ChunkConfigInput = from_js_value(val, "chunk config")?;
    parse_chunk_config_input(input).map_err(|msg| js_error_with_code("invalid_argument", &msg))
}

fn parse_optional_diff_options(options: Option<JsDiffOptions>) -> Result<DiffOptions, JsValue> {
    let Some(raw) = options else {
        return Ok(DiffOptions::default());
    };
    let val: JsValue = raw.into();
    if val.is_undefined() || val.is_null() {
        return Ok(DiffOptions::default());
    }
    from_js_value(val, "diff options")
}

fn extract_chunk_bytes(key: &str, value: JsValue) -> Result<Vec<u8>, JsValue> {
    if let Some(text) = value.as_string() {
        return Ok(text.into_bytes());
    }
    if value.is_instance_of::<Uint8Array>() {
        let array = Uint8Array::new(&value);
        return Ok(array.to_vec());
    }
    Err(js_error_with_code(
        "invalid_argument",
        &format!("chunk '{key}' value must be a string or Uint8Array"),
    ))
}

fn parse_chunk_map(chunks: JsChunkMap) -> Result<HashMap<ChunkHash, Vec<u8>>, JsValue> {
    let val: JsValue = chunks.into();
    if val.is_undefined() || val.is_null() {
        return Ok(HashMap::new());
    }

    let mut map = HashMap::new();
    if val.is_instance_of::<JsMap>() {
        let js_map = JsMap::from(val);
        let mut parse_err: Option<JsValue> = None;
        js_map.for_each(&mut |value, key| {
            if parse_err.is_some() {
                return;
            }
            let Some(key_str) = key.as_string() else {
                parse_err = Some(js_error_with_code(
                    "invalid_argument",
                    "chunk map keys must be strings",
                ));
                return;
            };
            let hash = match ChunkHash::parse(key_str.clone()) {
                Ok(h) => h,
                Err(err) => {
                    parse_err = Some(core_err_to_js(err));
                    return;
                }
            };
            match extract_chunk_bytes(&key_str, value) {
                Ok(bytes) => {
                    map.insert(hash, bytes);
                }
                Err(err) => {
                    parse_err = Some(err);
                }
            }
        });
        if let Some(err) = parse_err {
            return Err(err);
        }
        return Ok(map);
    }

    if val.is_object() {
        let obj = Object::from(val);
        let keys = Object::keys(&obj);
        for i in 0..keys.length() {
            let key = keys.get(i);
            let Some(key_str) = key.as_string() else {
                continue;
            };
            let hash = ChunkHash::parse(key_str.clone()).map_err(core_err_to_js)?;
            let value = Reflect::get(&obj, &key).map_err(|_| {
                js_error_with_code("invalid_argument", "failed reading chunk entry")
            })?;
            let bytes = extract_chunk_bytes(&key_str, value)?;
            map.insert(hash, bytes);
        }
        return Ok(map);
    }

    Err(js_error_with_code(
        "invalid_argument",
        "chunks must be a plain object Record<string, string | Uint8Array> or Map",
    ))
}

/// Split UTF-8 text losslessly into inline entries and content-addressed chunks.
#[wasm_bindgen(js_name = chunkText)]
pub fn wasm_chunk_text(
    text: &str,
    config: Option<JsChunkConfig>,
) -> Result<JsChunkedDocument, JsValue> {
    let cfg = parse_optional_chunk_config(config)?;
    let chunked = chunk_text(text, &cfg);
    let chunks = chunked
        .chunks
        .into_iter()
        .map(|chunk| {
            let size = chunk.bytes.len() as u64;
            let chunk_text = String::from_utf8(chunk.bytes.clone()).unwrap_or_default();
            WasmChunkPayload {
                hash: chunk.hash,
                size,
                text: chunk_text,
                bytes: chunk.bytes,
            }
        })
        .collect();
    let payload = WasmChunkedDocument {
        entries: chunked.entries,
        chunks,
        total_bytes: chunked.total_bytes,
        content_hash: chunked.content_hash,
    };
    Ok(to_js_value(&payload)?.unchecked_into())
}

/// Stage-1 (zero I/O): align two manifests by entry signature and return changed chunk hashes.
#[wasm_bindgen(js_name = planDiff)]
pub fn wasm_plan_diff(
    old_manifest: JsManifest,
    new_manifest: JsManifest,
) -> Result<JsDiffPlan, JsValue> {
    let old: Manifest = from_js_value(old_manifest.into(), "old_manifest")?;
    let new: Manifest = from_js_value(new_manifest.into(), "new_manifest")?;
    let plan = plan_diff(&old, &new).map_err(core_err_to_js)?;
    Ok(to_js_value(&plan)?.unchecked_into())
}

/// Stage-2 (pure compute): compute fine-grained line/inline diffs over changed segments only.
#[wasm_bindgen(js_name = executeDiff)]
pub fn wasm_execute_diff(
    old_manifest: JsManifest,
    new_manifest: JsManifest,
    plan: JsDiffPlan,
    chunks: JsChunkMap,
    options: Option<JsDiffOptions>,
) -> Result<JsDiffResult, JsValue> {
    let old: Manifest = from_js_value(old_manifest.into(), "old_manifest")?;
    let new: Manifest = from_js_value(new_manifest.into(), "new_manifest")?;
    let diff_plan: DiffPlan = from_js_value(plan.into(), "plan")?;
    let chunk_map = parse_chunk_map(chunks)?;
    let opts = parse_optional_diff_options(options)?;
    let result = if opts == DiffOptions::default() {
        execute_diff(&old, &new, &diff_plan, &chunk_map)
    } else {
        execute_diff_with_options(&old, &new, &diff_plan, &chunk_map, &opts)
    }
    .map_err(core_err_to_js)?;
    Ok(to_js_value(&result)?.unchecked_into())
}

/// Stage-1 (zero I/O): plan a diff between a stored manifest and an unpersisted draft string.
#[wasm_bindgen(js_name = planDiffAgainstText)]
pub fn wasm_plan_diff_against_text(
    manifest: JsManifest,
    draft_text: &str,
    config: Option<JsChunkConfig>,
) -> Result<JsDiffPlan, JsValue> {
    let base: Manifest = from_js_value(manifest.into(), "manifest")?;
    let cfg = parse_optional_chunk_config(config)?;
    let plan = plan_diff_against_text(&base, draft_text, &cfg).map_err(core_err_to_js)?;
    Ok(to_js_value(&plan)?.unchecked_into())
}

/// Stage-2 (pure compute): execute a diff between a stored manifest and unpersisted draft text.
#[wasm_bindgen(js_name = executeDiffAgainstText)]
pub fn wasm_execute_diff_against_text(
    manifest: JsManifest,
    draft_text: &str,
    plan: JsDiffPlan,
    chunks: JsChunkMap,
    options: Option<JsDiffOptions>,
) -> Result<JsDiffResult, JsValue> {
    let base: Manifest = from_js_value(manifest.into(), "manifest")?;
    let diff_plan: DiffPlan = from_js_value(plan.into(), "plan")?;
    let chunk_map = parse_chunk_map(chunks)?;
    let opts = parse_optional_diff_options(options)?;
    let result = execute_diff_against_text(&base, draft_text, &diff_plan, &chunk_map, &opts)
        .map_err(core_err_to_js)?;
    Ok(to_js_value(&result)?.unchecked_into())
}

/// Reconstruct the complete UTF-8 text from a manifest and its referenced chunks, verifying all
/// chunk sizes, hashes, UTF-8 validity, and overall `content_hash`.
#[wasm_bindgen(js_name = reconstructText)]
pub fn wasm_reconstruct_text(manifest: JsManifest, chunks: JsChunkMap) -> Result<String, JsValue> {
    let m: Manifest = from_js_value(manifest.into(), "manifest")?;
    let chunk_map = parse_chunk_map(chunks)?;
    reconstruct_text(&m, &chunk_map).map_err(core_err_to_js)
}

/// Verify structural and cryptographic integrity of a manifest and all its referenced chunks.
#[wasm_bindgen(js_name = verifyManifest)]
pub fn wasm_verify_manifest(
    manifest: JsManifest,
    chunks: JsChunkMap,
) -> Result<JsVerifyReport, JsValue> {
    let m: Manifest = from_js_value(manifest.into(), "manifest")?;
    let chunk_map = parse_chunk_map(chunks)?;
    let report = verify_manifest_integrity(&m, &chunk_map).map_err(core_err_to_js)?;
    Ok(to_js_value(&report)?.unchecked_into())
}

/// Format a `DiffResult` into human-readable unified diff text.
#[wasm_bindgen(js_name = formatUnifiedDiff)]
pub fn wasm_format_unified_diff(result: JsDiffResult) -> Result<String, JsValue> {
    let diff_result: DiffResult = from_js_value(result.into(), "result")?;
    Ok(format_unified_diff(&diff_result))
}

/// Return the deduplicated, sorted list of chunk hashes required to reconstruct a manifest.
#[wasm_bindgen(js_name = requiredChunkHashes)]
pub fn wasm_required_chunk_hashes(manifest: JsManifest) -> Result<JsStringArray, JsValue> {
    let m: Manifest = from_js_value(manifest.into(), "manifest")?;
    let hashes = required_chunk_hashes(&m).map_err(core_err_to_js)?;
    Ok(to_js_value(&hashes)?.unchecked_into())
}

/// Compute the SHA-256 lowercase hex digest of a UTF-8 string.
#[wasm_bindgen(js_name = hashText)]
pub fn wasm_hash_text(text: &str) -> String {
    hash_str(HashAlg::Sha256, text).into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_chunk_config_defaults_and_aliases() {
        let default_cfg = parse_chunk_config_input(ChunkConfigInput::default()).unwrap();
        assert_eq!(default_cfg, ChunkConfig::default());

        let para_cfg = parse_chunk_config_input(ChunkConfigInput {
            inline_threshold: Some(64),
            max_chunk_bytes: Some(16384),
            strategy: Some("paragraph".to_string()),
            hash_alg: Some(HashAlg::Sha256),
        })
        .unwrap();
        assert_eq!(para_cfg.inline_threshold, 64);
        assert_eq!(para_cfg.max_chunk_bytes, Some(16384));
        assert_eq!(para_cfg.strategy, ChunkStrategy::BlankLineParagraph);

        let alias_cfg = parse_chunk_config_input(ChunkConfigInput {
            inline_threshold: None,
            max_chunk_bytes: None,
            strategy: Some("markdown_semantic".to_string()),
            hash_alg: None,
        })
        .unwrap();
        assert_eq!(alias_cfg.strategy, ChunkStrategy::MarkdownSemantic);

        let err = parse_chunk_config_input(ChunkConfigInput {
            inline_threshold: None,
            max_chunk_bytes: None,
            strategy: Some("unknown".to_string()),
            hash_alg: None,
        })
        .unwrap_err();
        assert!(err.contains("unsupported chunk strategy"));
    }

    #[test]
    fn error_codes_cover_core_variants() {
        assert_eq!(
            core_error_code(&CoreError::UnsupportedEntryType("tree")),
            "unsupported_entry_type"
        );
        assert_eq!(
            core_error_code(&CoreError::InvalidTimestamp("bad".to_string())),
            "invalid_timestamp"
        );
        assert_eq!(
            core_error_code(&CoreError::InvalidIdentifier {
                kind: "scope_id",
                reason: "empty".to_string()
            }),
            "invalid_identifier"
        );
    }
}
