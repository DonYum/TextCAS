//! Portable NDJSON archive export and import with per-chunk and per-manifest SHA-256 verification.
//!
//! Archive stream format (`textcas-ndjson`, schema 1):
//! 1. One `header` JSON line (`format`, `schema`, `hash_alg`, `scope_id`, optional `doc_id`, `exported_at`)
//! 2. Zero or more `chunk` JSON lines sorted by ascending `hash` (`hash`, `size`, UTF-8 `text`)
//! 3. Zero or more `manifest` JSON lines sorted by `(doc_id, version)` ascending (Schema 1 `Manifest`)
//! 4. One `footer` JSON line carrying counts (`documents`, `manifests`, `chunks`, `chunk_bytes`)
//!    and `archive_hash` (SHA-256 over all preceding lines separated by `\n`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, Write};

use serde::{Deserialize, Serialize};
use textcas_core::{
    tree::missing_chunks, validate_identifier, validate_rfc3339_timestamp, verify_chunk,
    verify_manifest_integrity, ChunkHash, ChunkPayload, CoreError, HashAlg, Manifest, StreamHasher,
};

use crate::error::StoreError;
use crate::service::TextCas;
use crate::time::utc_now_rfc3339;
use crate::traits::{
    ChunkMaintenance, ChunkStore, ImportManifestOutcome, ManifestMaintenance, ManifestStore,
};

pub const ARCHIVE_FORMAT: &str = "textcas-ndjson";
pub const ARCHIVE_SCHEMA_VERSION: u32 = 1;

const CHUNK_BATCH_SIZE: usize = 500;

/// Options controlling [`TextCas::export_ndjson`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportOptions {
    /// Restrict export to a single document within `scope_id`; omit to export the entire scope.
    pub doc_id: Option<String>,
}

/// Summary returned by [`TextCas::export_ndjson`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportReport {
    pub scope_id: String,
    pub doc_id: Option<String>,
    pub documents: u64,
    pub manifests: u64,
    pub chunks: u64,
    pub chunk_bytes: u64,
    pub archive_hash: ChunkHash,
}

/// Options controlling [`TextCas::import_ndjson`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportOptions {
    /// Optional destination scope override. Defaults to the archive header's `scope_id`.
    pub target_scope: Option<String>,
}

/// Summary returned by [`TextCas::import_ndjson`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub source_scope_id: String,
    pub target_scope_id: String,
    pub documents_imported: u64,
    pub manifests_inserted: u64,
    pub manifests_skipped: u64,
    pub chunks_verified: u64,
    pub chunks_written: u64,
    pub chunks_reused: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ArchiveRecord {
    Header {
        format: String,
        schema: u32,
        hash_alg: HashAlg,
        scope_id: String,
        #[serde(default)]
        doc_id: Option<String>,
        exported_at: String,
    },
    Chunk {
        hash: ChunkHash,
        size: u64,
        text: String,
    },
    Manifest {
        manifest: Manifest,
    },
    Footer {
        documents: u64,
        manifests: u64,
        chunks: u64,
        chunk_bytes: u64,
        archive_hash: ChunkHash,
    },
}

fn write_hashed_record<W: Write>(
    writer: &mut W,
    hasher: &mut StreamHasher,
    record: &ArchiveRecord,
) -> Result<(), StoreError> {
    let line = serde_json::to_string(record)?;
    hasher.update(line.as_bytes());
    hasher.update(b"\n");
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    Ok(())
}

/// Export a scope (or a single document within that scope) to a standardized NDJSON stream.
pub async fn export_ndjson<M, C, W>(
    cas: &TextCas<M, C>,
    scope_id: &str,
    opts: ExportOptions,
    writer: &mut W,
) -> Result<ExportReport, StoreError>
where
    M: ManifestStore + ManifestMaintenance,
    C: ChunkStore + ChunkMaintenance,
    W: Write,
{
    validate_identifier("scope_id", scope_id)?;
    if let Some(ref doc_id) = opts.doc_id {
        validate_identifier("doc_id", doc_id)?;
    }

    let mut manifests = match opts.doc_id.as_deref() {
        Some(doc_id) => {
            let list = cas
                .manifest_store()
                .list_doc_manifests(scope_id, doc_id)
                .await?;
            if list.is_empty() {
                return Err(StoreError::DocumentNotFound {
                    scope_id: scope_id.to_string(),
                    doc_id: doc_id.to_string(),
                });
            }
            list
        }
        None => cas.manifest_store().list_scope_manifests(scope_id).await?,
    };

    manifests.sort_by(|a, b| a.doc_id.cmp(&b.doc_id).then_with(|| a.version.cmp(&b.version)));

    // Validate all manifests and per-document version chain continuity before streaming.
    let mut per_doc_versions: BTreeMap<String, Vec<u64>> = BTreeMap::new();

    for m in &manifests {
        m.validate_structure()?;
        m.validate_identity(scope_id, &m.doc_id, Some(m.version))?;
        per_doc_versions
            .entry(m.doc_id.clone())
            .or_default()
            .push(m.version);
    }

    for (doc_id, versions) in &per_doc_versions {
        let min_ver = versions[0];
        for (idx, &v) in versions.iter().enumerate() {
            let expected = min_ver + idx as u64;
            if v != expected {
                return Err(StoreError::Integrity(format!(
                    "missing version v{} in history of {}/{} (found v{})",
                    expected, scope_id, doc_id, v
                )));
            }
        }
    }

    // Progressively fetch and verify all referenced leaf chunks AND recursive tree nodes
    // strictly within `scope_id`.
    let mut chunk_map: HashMap<ChunkHash, Vec<u8>> = HashMap::new();
    let mut all_hashes: BTreeSet<ChunkHash> = BTreeSet::new();
    for m in &manifests {
        loop {
            let needed = missing_chunks(m, &chunk_map)?;
            if needed.is_empty() {
                break;
            }
            for batch in needed.chunks(CHUNK_BATCH_SIZE) {
                let fetched = cas.chunk_store().get_chunks(scope_id, batch).await?;
                for hash in batch {
                    let bytes = fetched.get(hash).ok_or_else(|| {
                        StoreError::from(CoreError::MissingChunk { hash: hash.clone() })
                    })?;
                    let _ = verify_chunk(m.hash_alg, hash, bytes.len() as u64, bytes)?;
                    all_hashes.insert(hash.clone());
                    chunk_map.insert(hash.clone(), bytes.clone());
                }
            }
        }
    }

    let mut verified_chunks: Vec<(ChunkHash, String)> = Vec::with_capacity(all_hashes.len());
    for hash in &all_hashes {
        let bytes = chunk_map
            .get(hash)
            .ok_or_else(|| StoreError::from(CoreError::MissingChunk { hash: hash.clone() }))?;
        let text = verify_chunk(HashAlg::Sha256, hash, bytes.len() as u64, bytes)?;
        verified_chunks.push((hash.clone(), text.to_string()));
    }

    // Verify full reconstruction integrity of every exported manifest.
    for m in &manifests {
        let _ = verify_manifest_integrity(m, &chunk_map)?;
    }

    // Stream NDJSON: header -> chunks (ascending hash) -> manifests ((doc_id, version) asc) -> footer.
    let mut hasher = StreamHasher::new(HashAlg::Sha256);
    let header = ArchiveRecord::Header {
        format: ARCHIVE_FORMAT.to_string(),
        schema: ARCHIVE_SCHEMA_VERSION,
        hash_alg: HashAlg::Sha256,
        scope_id: scope_id.to_string(),
        doc_id: opts.doc_id.clone(),
        exported_at: utc_now_rfc3339(),
    };
    write_hashed_record(writer, &mut hasher, &header)?;

    let mut chunk_bytes = 0u64;
    for (hash, text) in &verified_chunks {
        let size = text.len() as u64;
        chunk_bytes += size;
        let rec = ArchiveRecord::Chunk {
            hash: hash.clone(),
            size,
            text: text.clone(),
        };
        write_hashed_record(writer, &mut hasher, &rec)?;
    }

    for m in &manifests {
        let rec = ArchiveRecord::Manifest {
            manifest: m.clone(),
        };
        write_hashed_record(writer, &mut hasher, &rec)?;
    }

    let documents = per_doc_versions.len() as u64;
    let manifest_count = manifests.len() as u64;
    let chunk_count = verified_chunks.len() as u64;
    let archive_hash = hasher.finalize();

    let footer = ArchiveRecord::Footer {
        documents,
        manifests: manifest_count,
        chunks: chunk_count,
        chunk_bytes,
        archive_hash: archive_hash.clone(),
    };
    let footer_line = serde_json::to_string(&footer)?;
    writer.write_all(footer_line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;

    Ok(ExportReport {
        scope_id: scope_id.to_string(),
        doc_id: opts.doc_id,
        documents,
        manifests: manifest_count,
        chunks: chunk_count,
        chunk_bytes,
        archive_hash,
    })
}

/// Import a standardized NDJSON archive into `cas`, verifying every chunk, every manifest,
/// archive digest, version chain continuity, and target conflict safety before committing.
pub async fn import_ndjson<M, C, R>(
    cas: &TextCas<M, C>,
    opts: ImportOptions,
    mut reader: R,
) -> Result<ImportReport, StoreError>
where
    M: ManifestStore + ManifestMaintenance,
    C: ChunkStore + ChunkMaintenance,
    R: BufRead,
{
    if let Some(ref target) = opts.target_scope {
        validate_identifier("scope_id", target)?;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Stage {
        ExpectHeader,
        ReadingChunks,
        ReadingManifests,
        Done,
    }

    let mut stage = Stage::ExpectHeader;
    let mut hasher = StreamHasher::new(HashAlg::Sha256);

    let mut source_scope_id = String::new();
    let mut target_scope_id = String::new();
    let mut header_doc_id: Option<String> = None;
    let mut header_hash_alg = HashAlg::Sha256;

    let mut archive_chunks: BTreeMap<ChunkHash, Vec<u8>> = BTreeMap::new();
    let mut archive_chunks_lookup: HashMap<ChunkHash, Vec<u8>> = HashMap::new();
    let mut chunk_bytes = 0u64;
    let mut manifests: Vec<Manifest> = Vec::new();
    let mut seen_manifest_keys: BTreeSet<(String, u64)> = BTreeSet::new();
    let mut per_doc_versions: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();

    let mut raw_line = String::new();
    let mut line_no = 0usize;

    loop {
        raw_line.clear();
        let n = reader.read_line(&mut raw_line)?;
        if n == 0 {
            break;
        }
        line_no += 1;
        let line = raw_line.trim_end_matches(&['\r', '\n'][..]);
        if line.is_empty() {
            return Err(StoreError::Integrity(format!(
                "unexpected empty line at archive line {}",
                line_no
            )));
        }

        if stage == Stage::Done {
            return Err(StoreError::Integrity(format!(
                "unexpected trailing record at archive line {} after footer",
                line_no
            )));
        }

        let record: ArchiveRecord = serde_json::from_str(line).map_err(|e| {
            StoreError::Integrity(format!("invalid archive JSON at line {}: {}", line_no, e))
        })?;

        match record {
            ArchiveRecord::Header {
                format,
                schema,
                hash_alg,
                scope_id,
                doc_id,
                exported_at,
            } => {
                if stage != Stage::ExpectHeader {
                    return Err(StoreError::Integrity(format!(
                        "unexpected header record at line {}",
                        line_no
                    )));
                }
                if format != ARCHIVE_FORMAT {
                    return Err(StoreError::Integrity(format!(
                        "unsupported archive format '{}' (expected '{}')",
                        format, ARCHIVE_FORMAT
                    )));
                }
                if schema != ARCHIVE_SCHEMA_VERSION {
                    return Err(StoreError::Integrity(format!(
                        "unsupported archive schema {} (expected {})",
                        schema, ARCHIVE_SCHEMA_VERSION
                    )));
                }
                validate_identifier("scope_id", &scope_id)?;
                if let Some(ref d) = doc_id {
                    validate_identifier("doc_id", d)?;
                }
                validate_rfc3339_timestamp(&exported_at)?;

                hasher.update(line.as_bytes());
                hasher.update(b"\n");

                target_scope_id = opts
                    .target_scope
                    .clone()
                    .unwrap_or_else(|| scope_id.clone());
                source_scope_id = scope_id;
                header_doc_id = doc_id;
                header_hash_alg = hash_alg;
                stage = Stage::ReadingChunks;
            }
            ArchiveRecord::Chunk { hash, size, text } => {
                if stage != Stage::ReadingChunks {
                    return Err(StoreError::Integrity(format!(
                        "unexpected chunk record at line {} (chunks must follow header and precede manifests)",
                        line_no
                    )));
                }
                let bytes = text.into_bytes();
                let _ = verify_chunk(header_hash_alg, &hash, size, &bytes)?;
                if archive_chunks.contains_key(&hash) {
                    return Err(StoreError::Integrity(format!(
                        "duplicate chunk record '{}' at line {}",
                        hash, line_no
                    )));
                }
                hasher.update(line.as_bytes());
                hasher.update(b"\n");

                chunk_bytes += size;
                archive_chunks_lookup.insert(hash.clone(), bytes.clone());
                archive_chunks.insert(hash, bytes);
            }
            ArchiveRecord::Manifest { mut manifest } => {
                if !matches!(stage, Stage::ReadingChunks | Stage::ReadingManifests) {
                    return Err(StoreError::Integrity(format!(
                        "unexpected manifest record at line {} before header",
                        line_no
                    )));
                }
                stage = Stage::ReadingManifests;

                manifest.validate_structure()?;
                if manifest.hash_alg != header_hash_alg {
                    return Err(StoreError::Integrity(format!(
                        "manifest hash_alg mismatch at line {}: expected {}, got {}",
                        line_no, header_hash_alg, manifest.hash_alg
                    )));
                }
                if manifest.scope_id != source_scope_id {
                    return Err(StoreError::Integrity(format!(
                        "manifest scope_id '{}' does not match archive header scope_id '{}' at line {}",
                        manifest.scope_id, source_scope_id, line_no
                    )));
                }
                if let Some(ref expected_doc) = header_doc_id {
                    if manifest.doc_id != *expected_doc {
                        return Err(StoreError::Integrity(format!(
                            "manifest doc_id '{}' does not match archive header doc_id '{}' at line {}",
                            manifest.doc_id, expected_doc, line_no
                        )));
                    }
                }
                if !seen_manifest_keys.insert((manifest.doc_id.clone(), manifest.version)) {
                    return Err(StoreError::Integrity(format!(
                        "duplicate manifest {}/{} v{} at line {}",
                        manifest.scope_id, manifest.doc_id, manifest.version, line_no
                    )));
                }

                // Rewrite scope_id when remapping via --target-scope.
                manifest.scope_id = target_scope_id.clone();

                // Verify every chunk (including recursive tree nodes) referenced by this manifest
                // exists in the archive and reconstructs to exact total_bytes and content_hash.
                let _ = verify_manifest_integrity(&manifest, &archive_chunks_lookup)?;

                hasher.update(line.as_bytes());
                hasher.update(b"\n");

                per_doc_versions
                    .entry(manifest.doc_id.clone())
                    .or_default()
                    .insert(manifest.version);
                manifests.push(manifest);
            }
            ArchiveRecord::Footer {
                documents,
                manifests: expected_manifests,
                chunks: expected_chunks,
                chunk_bytes: expected_bytes,
                archive_hash,
            } => {
                if !matches!(stage, Stage::ReadingChunks | Stage::ReadingManifests) {
                    return Err(StoreError::Integrity(format!(
                        "unexpected footer record at line {} before header",
                        line_no
                    )));
                }
                let actual_hash = hasher.clone().finalize();
                if actual_hash != archive_hash {
                    return Err(StoreError::Integrity(format!(
                        "archive_hash mismatch: expected {}, actual {}",
                        archive_hash, actual_hash
                    )));
                }
                let actual_docs = per_doc_versions.len() as u64;
                let actual_manifests = manifests.len() as u64;
                let actual_chunks = archive_chunks.len() as u64;
                if documents != actual_docs
                    || expected_manifests != actual_manifests
                    || expected_chunks != actual_chunks
                    || expected_bytes != chunk_bytes
                {
                    return Err(StoreError::Integrity(format!(
                        "archive footer count mismatch: header/body had docs={} manifests={} chunks={} bytes={}, footer declared docs={} manifests={} chunks={} bytes={}",
                        actual_docs,
                        actual_manifests,
                        actual_chunks,
                        chunk_bytes,
                        documents,
                        expected_manifests,
                        expected_chunks,
                        expected_bytes
                    )));
                }
                stage = Stage::Done;
            }
        }
    }

    if stage != Stage::Done {
        return Err(StoreError::Integrity(
            "unexpected EOF: missing archive footer".to_string(),
        ));
    }

    // Validate archive-internal version continuity per document.
    for (doc_id, versions) in &per_doc_versions {
        let min_ver = *versions.iter().next().unwrap();
        for (idx, &v) in versions.iter().enumerate() {
            let expected = min_ver + idx as u64;
            if v != expected {
                return Err(StoreError::Integrity(format!(
                    "archive has non-contiguous version chain for {}/{}: missing v{} (found v{})",
                    target_scope_id, doc_id, expected, v
                )));
            }
        }
    }

    // Prepare chunks (ascending hash order) and manifests ((doc_id, version) ascending).
    let chunk_payloads: Vec<ChunkPayload> = archive_chunks
        .into_iter()
        .map(|(hash, bytes)| ChunkPayload { hash, bytes })
        .collect();
    let chunks_verified = chunk_payloads.len() as u64;
    manifests.sort_by(|a, b| a.doc_id.cmp(&b.doc_id).then_with(|| a.version.cmp(&b.version)));

    // Atomic single-backend import: writes ALL chunks and ALL manifests inside one transaction /
    // lock so concurrent GC (even with min_age = 0) can never reclaim in-flight archive chunks.
    if cas.manifest_store().storage_identity().is_some()
        && cas.manifest_store().storage_identity() == cas.chunk_store().storage_identity()
    {
        if let Some(atomic) = cas.manifest_store().atomic_gc() {
            let (chunks_written, manifests_inserted, manifests_skipped) = atomic
                .atomic_import(
                    &target_scope_id,
                    &chunk_payloads,
                    &manifests,
                    cas.chunk_store().compress_writes(),
                )
                .await?;
            let chunks_reused = chunks_verified.saturating_sub(chunks_written);
            return Ok(ImportReport {
                source_scope_id,
                target_scope_id,
                documents_imported: per_doc_versions.len() as u64,
                manifests_inserted,
                manifests_skipped,
                chunks_verified,
                chunks_written,
                chunks_reused,
            });
        }
    }

    // Split-backend fallback (`M != C`): pre-flight check before writing chunks & manifests.
    for (doc_id, incoming_versions) in &per_doc_versions {
        let existing_summaries = cas
            .manifest_store()
            .list_manifests(&target_scope_id, doc_id)
            .await?;
        if !existing_summaries.is_empty() {
            let mut combined: BTreeSet<u64> = existing_summaries.iter().map(|s| s.version).collect();
            combined.extend(incoming_versions.iter().copied());
            let min_ver = *combined.iter().next().unwrap();
            for (idx, &v) in combined.iter().enumerate() {
                let expected = min_ver + idx as u64;
                if v != expected {
                    return Err(StoreError::Integrity(format!(
                        "importing {}/{} would create a version gap: missing v{} (found v{})",
                        target_scope_id, doc_id, expected, v
                    )));
                }
            }
        }
    }

    for m in &manifests {
        if let Some(existing) = cas
            .manifest_store()
            .get_manifest(&target_scope_id, &m.doc_id, m.version)
            .await?
        {
            if existing != *m {
                return Err(StoreError::Integrity(format!(
                    "import conflict: {}/{} v{} already exists with different content or metadata",
                    target_scope_id, m.doc_id, m.version
                )));
            }
        }
    }

    // Pin every archive chunk from before writing chunks until after all manifests are published
    // so split-backend GC (even with `min_age == 0`) cannot reclaim in-flight imported chunks.
    let _publication = cas.guard_publication(&target_scope_id).await?;
    let _write_pin = crate::pins::WritePinGuard::acquire(
        &target_scope_id,
        chunk_payloads.iter().map(|c| c.hash.clone()),
    );

    // Commit chunks in deterministic ascending hash order (verifying any existing stored chunks).
    let mut chunks_written = 0u64;
    for batch in chunk_payloads.chunks(CHUNK_BATCH_SIZE) {
        let inserted = cas
            .chunk_store()
            .put_with_encoding(&target_scope_id, batch, cas.chunk_store().compress_writes())
            .await?;
        chunks_written += inserted as u64;
    }
    let chunks_reused = chunks_verified.saturating_sub(chunks_written);

    let mut manifests_inserted = 0u64;
    let mut manifests_skipped = 0u64;
    for m in &manifests {
        match cas.manifest_store().put_manifest_exact(m).await? {
            ImportManifestOutcome::Inserted => manifests_inserted += 1,
            ImportManifestOutcome::SkippedIdentical => manifests_skipped += 1,
        }
    }

    Ok(ImportReport {
        source_scope_id,
        target_scope_id,
        documents_imported: per_doc_versions.len() as u64,
        manifests_inserted,
        manifests_skipped,
        chunks_verified,
        chunks_written,
        chunks_reused,
    })
}
