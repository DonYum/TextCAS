# TextCAS Format Specification (v0.1 / Schema 1)

This directory is the language-neutral single source of truth (SSOT) for **TextCAS** (*Text Content-Addressed Store*). Every implementation (Rust core, future Go adapter, WASM/Python/Node bindings) MUST conform to these rules and pass all vectors under `spec/vectors/`.

## 1. Core Concepts & Scope Isolation

- **`scope_id`**: Non-empty UTF-8 tenant / workspace isolation boundary (1–256 UTF-8 bytes, no NUL `\u0000`). Note: JSON Schema `maxLength: 256` bounds Unicode code points, so implementations MUST additionally enforce the 256 UTF-8 byte cap at runtime (see `invalid_vectors` in `spec/vectors/v1-golden-vectors.json`).
- **`doc_id`**: Non-empty UTF-8 object identifier unique within a `scope_id` (1–256 UTF-8 bytes, no NUL `\u0000`; same runtime UTF-8 byte cap applies).
- **`version`**: Monotonically increasing 64-bit positive integer (`1, 2, 3, ...`) per `(scope_id, doc_id)`.
- **Scoped Chunk Key**: All chunk storage and retrieval MUST be keyed by `(scope_id, hash)`. Cross-scope bare-hash reads are forbidden so one tenant can never probe or read another tenant's chunks. Before reusing an already-stored chunk on write, stores MUST verify its stored bytes against `(hash, size)` and reject the write without appending a manifest if corruption is detected.

## 2. Hashing Rules

- Default algorithm: `"sha256"` (`SHA-256`, FIPS 180-4).
- Encoding: lowercase 64-character hexadecimal ASCII (`[0-9a-f]{64}`).
- **Chunk Hash**: `sha256(utf8_bytes(chunk_text))` — raw UTF-8 bytes of the chunk payload, with no prefix, trailing newline normalization, or framing.
- **Content Hash (`content_hash`)**: `sha256(utf8_bytes(full_reconstructed_text))` — raw UTF-8 bytes of the full document text produced by concatenating all manifest entries in order. For an empty document (`""`), `total_bytes = 0`, `entries = []`, and `content_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"`.

### Content identity assumption

Schema 1 accepts the negligible risk of accidental collisions in full SHA-256
digests. Each `(scope_id, hash)` identifies one immutable sequence of bytes
before compression. For a leaf these are the original UTF-8 bytes. For a tree
these are the canonical node bytes, while `size` counts expanded text bytes.
For a document, the equality check uses
`(hash_alg, total_bytes, content_hash)`.

This assumption lets stores reuse a single payload per key and lets Diff skip
unchanged chunks and subtrees without fetching them. Schema 1 has no secondary
key for distinct payloads with the same digest. A collision could cause an
incorrect reuse or hide an edit. An empty Diff therefore does not certify the
integrity of stored data.

All scope and integrity checks still apply. Verify stored bytes before reuse
as required in §1 and validate reconstructed text as specified in §4.
Unlike Diff, `skip_if_unchanged` still reads and verifies the stored version
before reporting it unchanged (§7.2). If available bytes contradict an
equality decision, treat the discrepancy as an integrity error. This includes
different payloads at one scoped key, different document text, or conflicting
inline bytes at matching offsets in documents deemed identical.
No extra read is required solely to rule out a collision.

## 3. Manifest Schema (`schema = 1`)

See `manifest.schema.json` for the formal JSON Schema (Draft 2020-12).

### Required Top-Level Fields

| Field | Type | Description |
| --- | --- | --- |
| `schema` | integer (`1`) | Format version; always `1` for v0.1 |
| `hash_alg` | string (`"sha256"`) | Cryptographic hash algorithm for chunks and `content_hash` |
| `scope_id` | string | Tenant / workspace isolation scope |
| `doc_id` | string | Document / object identifier within `scope_id` |
| `version` | integer (`>= 1`) | Monotonic linear version number |
| `created_at` | string (RFC 3339 UTC) | Creation timestamp, e.g. `2026-12-30T09:00:00Z` |
| `total_bytes` | integer (`>= 0`) | Exact UTF-8 byte length of reconstructed document |
| `content_hash` | string (64-hex) | Hash of the full reconstructed UTF-8 text |
| `entries` | array of `ManifestEntry` | Ordered sequence of segments that reconstruct the document |

### Optional / Reserved Top-Level Fields

| Field | Type | Description |
| --- | --- | --- |
| `parent_version` | integer (`>= 1`) or `null` | Previous version number (`null` for `v1`; `version - 1` for linear saves; reserved so future draft/proposal branches can reference any ancestor without breaking schema) |
| `restored_from` | integer (`>= 1`) or `null` | Source version number when this version was created via `restore` |
| `author` | string or `null` | Optional actor identifier for audit trail |
| `message` | string or `null` | Optional change summary / commit message |

### Manifest Entries (`entries[]`)

1. **`inline`**:
   ```json
   { "type": "inline", "text": "# Heading\n\n" }
   ```
   Short UTF-8 text segment stored directly in the manifest.
2. **`chunk`**:
   ```json
   { "type": "chunk", "hash": "<64-hex>", "size": 612 }
   ```
   Reference to an immutable content-addressed chunk in `(scope_id, hash)` whose exact UTF-8 byte length is `size`.
3. **`tree`**:
   ```json
   { "type": "tree", "hash": "<64-hex>", "size": 65536, "depth": 1 }
   ```
   A tree references an immutable node in the same scope and hash namespace as leaves. Writers MUST include depth. Legacy readers that reject this variant must be upgraded before enabling tree writes.

### Tree node encoding

A node is a UTF-8 JSON object conforming to [tree.schema.json](tree.schema.json). Its canonical byte sequence has no BOM, whitespace or final newline. Emit fields in the order `depth`, `entries`. Each entry has `type`, `hash`, `size` and, only for tree entries, `depth` in that order. Use unescaped ASCII strings and minimal unsigned decimal integers. Extra fields, duplicates and alternate spellings are invalid. The node digest is SHA-256 of these exact bytes before compression. The root version's `content_hash` remains SHA-256 of the concatenated original UTF-8 text.

* A node has 1–64 ordered children, at most 16,384 serialized bytes and depth 1–12 inclusive. At depth 1 all children are chunks. At larger depths all children are trees of depth exactly one less. The caller checks the reference depth against the node and verifies the node hash before descending. Self references and cycles are invalid. Strict depth descent bounds every path while allowing reuse of a node in multiple positions.
* `size` on a tree counts expanded UTF-8 bytes, including repeated references each time. All child sizes must be positive. Sum with checked unsigned 64-bit arithmetic and compare to the parent reference. Verify leaf byte lengths, UTF-8 and hashes, then verify the total length and document digest. A missing or malformed node fails reconstruction, verification and any Diff that needs it.
* [Tree vectors](vectors/v1-trees.json) use the shared `blobs` dictionary overlaid by each case's `overrides`. Values are decoded JSON strings whose UTF-8 bytes are stored at the given keys. The cyclic fixture deliberately supplies a self-referencing body at a stale address and must fail hash verification. The child-depth fixture has a valid digest and fails the descent rule.

## 4. Lossless Reconstruction & Integrity Verification

1. Concatenating the UTF-8 text of every entry in `entries` in order MUST produce a string whose byte length equals `total_bytes` and whose hash equals `content_hash`.
2. For every `chunk` entry, the loaded chunk bytes MUST be valid UTF-8, have `bytes.len() == entry.size`, and satisfy `hash(bytes) == entry.hash`.
3. Literal placeholder-like strings inside document text (such as `<<3324b119791196463aed7b77e50426cb>>`) are treated purely as ordinary text and MUST never be interpreted as chunk references.
4. Readers and verifiers MUST validate manifest identity and linear v0.1 metadata invariants:
   - `manifest.scope_id`, `manifest.doc_id`, and `manifest.version` MUST match the storage key / queried identity.
   - `created_at` MUST be a valid RFC 3339 date-time string.
   - On `v1`, `parent_version` and `restored_from` MUST be `null` (or omitted).
   - On `v > 1`, if `parent_version` is present it MUST equal `version - 1` (v0.1 linear chain); if `restored_from` is present it MUST satisfy `1 <= restored_from < version`.

## 5. Chunking Policy (Write-Side Heuristic)

- Chunking strategy is a **write-side policy**; readers and differs MUST work on any valid manifest regardless of the writer's threshold or chunker.
- Default v0.1 strategy: **Markdown semantic block chunking** (top-level CommonMark/GFM block start offsets with lossless contiguous UTF-8 byte slicing), with `inline_threshold = 256` bytes (`segment.len() < 256` -> `inline`; `segment.len() >= 256` -> `chunk`).

The Rust writer keeps `max_chunk_bytes = None` by default. Setting `Some(32768)`, for example, splits only segments larger than 32 KiB, before applying the inline threshold. Leaf boundaries use FastCDC 2020 with maximum M (capped at 16 MiB), average min(M/2, 4 MiB) and minimum min(average/4, 1 MiB), rounding down to UTF-8 boundaries and restarting at the actual cut. Limits below 1 KiB use bounded UTF-8 slices because FastCDC requires a 1 KiB maximum. Values below four are raised to four bytes. Group consecutive leaves in sets of up to 64 and repeat until one root remains. These limits apply to leaves, independently of node serialization size.

### Optional physical compression

The Rust `textcas-store/zstd` feature enables `CompressedChunkStore::new(store)`. `.with_compression(false)` disables new compressed writes and keeps mixed reads. Plain UTF-8 payloads remain valid. An encoded payload consists of hex `ff 54 43 5a 01`, a little-endian u32 original length and one zstd frame. The first byte cannot occur in UTF-8. Writers use level 3, store raw payloads over 64 MiB and keep the encoded form only when smaller. Decoders enforce the length bound and verify the plaintext digest. Without the feature, encoded reads fail with `CompressionUnavailable`. SQL chunk sizes and storage statistics count physical bytes. Manifest addresses and sizes are independent of encoding. Existing keys are reused after verifying the decoded payload. Third-party stores must support encoded writes through `put_with_encoding` and decode on read.

## 6. Two-Stage Diff Semantics

1. **Stage 1 (Manifest alignment — zero chunk I/O)**:
   - Each entry is represented by its content hash (`sha256(inline.text)` for `inline`, `chunk.hash` for `chunk`).
   - Matching entry signatures are skipped without loading chunk bodies.
   - Tree signatures include the node hash, depth and expanded length. They are distinct from leaf signatures. Aligned subtrees are skipped in constant time per matching reference, with no node or leaf fetch.
   - For trees, `required_hashes` covers immediate changed references. Ask `DiffPlan::missing_hashes` with the accumulated map for each batch. The service fetches changed nodes deepest first and the pure core realigns after each level. Draft nodes come from memory. Stop at an empty batch, or fail on a missing requested address. For full reads, `tree::missing_chunks` performs the corresponding traversal without skipping references.
2. **Stage 2 (Changed-span fine-grained diff)**:
   - The caller supplies the resolved map for the target scope. Only changed leaf ranges are assembled. A cut within a long line can yield a partial line. Byte coordinates are document-relative and entry ranges refer to enclosing root entries.
   - Core verifies every fetched chunk hash, reconstructs each changed span, and computes line-level diffs per changed span, reporting exact byte offsets (`old_byte_range`, `new_byte_range`) and entry ranges.

## 7. Append-Only, Restore, Optimistic Locking & Concurrency Semantics (v0.1)

- Versions are immutable and append-only; no per-version deletion or chunk GC exists in v0.1.
- `restore(scope_id, doc_id, target_version)` verifies the target version and appends a **new** version `latest + 1` reusing the target's `entries`, `total_bytes`, and `content_hash`, with `parent_version = latest` and `restored_from = target_version`.

### 7.1 Optimistic Concurrency Control (`expected_version`)

- Both `save_version` and `restore` accept an optional `expected_version: Option<u64>`:
  - `None` (default): unconditional linear append at `latest + 1`.
  - `Some(0)`: requires the document to not yet exist (`actual == 0`), creating `v1` atomically.
  - `Some(v)` (`v >= 1`): requires the current latest version to equal `v`, creating `v + 1` atomically.
- Every `ManifestStore` implementation MUST validate `expected_version` inside its atomic write critical section (e.g., write lock, `BEGIN IMMEDIATE` / `SERIALIZABLE` transaction, or atomic non-overwriting file link without retrying past `expected + 1`).
- On mismatch (`actual != expected`), the store MUST NOT append a new version (rollback / no-op on version history) and MUST return a structured version-conflict error containing `(scope_id, doc_id, expected, actual)`, where `actual = 0` indicates the document does not exist.

### 7.2 No-Op Save Deduplication (`skip_if_unchanged`)

- `save_version` accepts `skip_if_unchanged: bool` (default `false` for backward compatibility).
- When `skip_if_unchanged = true`:
  - `expected_version` (if provided) MUST be checked **first**; a stale `expected_version` MUST still fail with a version-conflict error even when the latest version happens to have identical content.
  - If a latest version already exists and its `(hash_alg, total_bytes, content_hash)` matches the incoming content (checked atomically inside the manifest write critical section so concurrent identical saves cannot both append), no new version is appended; before reporting `unchanged = true`, the service MUST verify the returned manifest and all of its referenced chunks against `(hash, size)` and UTF-8 rules (rejecting corrupted or missing chunks without appending a new version, while performing zero chunk writes on the non-racing fast path, yielding `chunks_written = 0`).
  - If the document does not yet exist (`actual == 0`), `v1` is created normally with `unchanged = false`.
- When `skip_if_unchanged = false`, saving identical content still appends a new version (`unchanged = false`).
- `restore` always appends a new version recording `restored_from = target_version` (subject to `expected_version` validation when provided).

Before returning `unchanged = true`, the service MUST resolve every tree node
and leaf referenced by the latest stored manifest from storage in the same
`scope_id`. Incoming data MUST NOT supply or replace any of those bytes.
The service MUST then verify and reconstruct the stored text (§§3–4) and
compare its UTF-8 bytes with the incoming text, even if chunk boundaries differ.
If a reference is missing, verification fails, or the texts differ, the service
MUST return an error without appending a version.

### 7.3 Deterministic Chunk Write Ordering (Deadlock Prevention)

- Before writing chunks to storage, the service layer and every `ChunkStore` implementation MUST validate all input chunks against `(hash, size)` and UTF-8 rules, deduplicate them by `hash`, and write them in strictly ascending lexicographical `hash` order.
- Enforcing a global lock/insert order on `(scope_id, hash)` eliminates AB-BA unique-key deadlocks in relational backends when concurrent writers save overlapping chunks in opposite orders within the same scope.
- `Manifest.entries` MUST still preserve the original document order and any duplicate chunk references required for lossless reconstruction.

### 7.4 CLI Conflict Exit Code Convention

- `0`: success.
- `1`: general error (I/O, validation, corruption, not found, etc.).
- `2`: CLI argument / usage parse error.
- `3`: optimistic concurrency version conflict (`VersionConflict`). With `--json`, structured conflict JSON (`error = "version_conflict"`, `code = 3`, `scope_id`, `doc_id`, `expected`, `actual`, `message`) is written to `stderr`.

## 8. PostgreSQL and cross-language tests

Run `scripts/test-postgres.sh` from the repository with Docker, psql, pg_isready,
Python 3 and Rust installed. It builds with `--features postgres`, starts a
disposable PostgreSQL 17 database on a random loopback port, installs
[postgres.sql](postgres.sql), runs all workspace tests including the normally
ignored database tests, runs both directions of the Python comparison and
removes the container on exit. The tampering tests need the disposable admin
connection. Run the standalone comparison only on a test database, as it adds
new immutable records under separate, fresh scopes for each direction on every run.

For an existing UTF-8 database, have the owner install (or re-run to upgrade from v0.1) the schema once. Use
a trusted search path and grant the application schema USAGE and `SELECT`, `INSERT`, `DELETE` on the two tables (do not grant `UPDATE`). Scope checks are enforced by the application.
Authenticate callers before choosing their scope. Direct SQL clients with
table privileges can access all tenants.

```sh
psql "$ADMIN_URL" -X -v ON_ERROR_STOP=1 -f spec/postgres.sql
cargo build --locked -p textcas-cli --features postgres
export TEXTCAS_TEST_PG=postgres://textcas_app@127.0.0.1:5432/textcas
target/debug/textcas --backend postgres --store "$TEXTCAS_TEST_PG" --scope team save doc --expected-version 0 --text '你好🌏'
target/debug/textcas --backend postgres --store "$TEXTCAS_TEST_PG" --scope team restore doc 1 --expected-version 1
python3 scripts/interop.py target/debug/textcas
```

The CLI and `PostgresStore::connect` use a plaintext connection for localhost
or a trusted tunnel. Rust applications can use `PostgresStore::from_pool`
with a TLS-configured deadpool-postgres pool. Use the same store for both
traits with `TextCas::new(store.clone(), store)`. Pass `SaveOptions {
expected_version: Some(n), ..Default::default() }` for a conditional save or
restore. Omit the option for unconditional append. Zero requires a new
document. Conflicts return CLI exit code 3.

For a compatible writer in Go or Python, open a READ COMMITTED transaction.
Take the advisory lock shown in the SQL file. Read the latest version in a
separate statement under that lock, treating absence as zero. Roll back on
a mismatch. Allocate latest + 1, use a null parent for v1 and latest otherwise.
Insert chunks in ascending ASCII hash order with ON CONFLICT DO NOTHING.
Read conflicts in a fresh statement within the same transaction and verify
UTF-8, byte length and SHA-256. Always include scope_id in lookups. Verify
the complete document before inserting the Schema 1 JSONB manifest. Restore
copies the verified source entries under the same lock. Commit both tables
together. PostgreSQL versions are limited to positive signed bigint values.
JSONB cannot represent U+0000 in strings, including inline text and metadata.

[v1-interop.json](vectors/v1-interop.json) records the writer strategy and
threshold, a complete v1 manifest, raw UTF-8 strings keyed by chunk hash,
and the expected text. The CLI accepts `--strategy markdown` (default) and
`--strategy paragraph` (blank lines) plus `--inline-threshold N`. Read
`get` output as bytes without newline conversion. See
[interop.py](../scripts/interop.py) for independent fixture insertion,
reading the CLI's rows, and comparing bytes and hashes. Writers may choose
different partitions for the same text. Compare entries only when reproducing
the fixture's specific strategy and threshold.

## 9. Lifecycle Management, Mark-and-Sweep GC & Portable NDJSON Archives

### 9.1 Document Deletion, Scope Deletion & Retention Pruning

- **`delete_document(scope_id, doc_id)`**: Deletes all manifests for `(scope_id, doc_id)` without immediately deleting chunks (shared chunks remain intact for sibling documents; run `gc` to reclaim orphans).
- **`delete_scope(scope_id)`**: Deletes all manifests first and then all chunks strictly inside `scope_id`. Never touches other scopes.
- **`prune_document` / `prune_scope`** (`PrunePolicy { retain_latest_n, retain_after, dry_run }`):
  - Always preserves at least the latest version of every document (use `delete_document` for full removal).
  - When both `retain_latest_n` and `retain_after` are provided, union semantics apply and a contiguous suffix `[min_retained..=latest]` is retained so surviving history has zero interior gaps.
  - Surviving manifests are never mutated: `parent_version` and `restored_from` values `< min_retained` remain valid historical pointers, while any interior gap or dangling reference `>= min_retained` still fails `verify`.

### 9.2 Scope-Isolated Mark-and-Sweep GC

- `gc(scope_id, GcOptions { dry_run, min_age })` returns `GcReport { scanned_manifests, reachable_chunks, reclaimed_chunks, reclaimed_bytes, dry_run }`.
- Safe-by-default options: `GcOptions::default()`, `PrunePolicy::default()`, and `DeleteOptions::default()` all default to `dry_run = true`, and `GcOptions::default().min_age` defaults to 5 minutes (`DEFAULT_GC_MIN_AGE`). CLI maintenance commands (`rm`, `prune`, `gc`) likewise default to dry-run preview unless `--execute` is explicitly passed.
- Strictly scoped to `scope_id`; unified backends (`InMemoryStore`, `FsStore`, `SqliteStore`, `PostgresStore`) execute mark, strict canonical `tree` verification, and sweep atomically against concurrent writers in the same scope so concurrently reused orphan chunks are never reclaimed even when `min_age == 0`.
- Split stores with SQLite manifests and filesystem chunks coordinate publication across processes. A writer holds shared per-scope file locks from before chunk writes through manifest publication, including imports and restores. GC attempts exclusive locks before marking. A busy scope returns live counts with zero reclaimed chunks and bytes. Run GC again after publication to reclaim any orphans.
- Use the same backing paths in all processes and a filesystem supporting OS locks. Keep the stable `.publish-<scope-hash>.lock` files beside the SQLite database and inside the FS root. Closing the handles releases the locks, including on process exit. Local store decorators should forward `publication_lock_path`. Backends without a shared lock path rely on in-process pins and their own coordination.
- Fail-closed tree marking: if any referenced `ManifestEntry::Tree` node is missing or fails canonical verification, GC aborts with an error and performs zero deletions.
- `dry_run = true` performs zero deletes.

### 9.3 Portable NDJSON Archive Format (`textcas-ndjson`, Schema 1)

Line-delimited UTF-8 JSON stream (`header` → `chunk*` → `manifest*` → `footer`):

1. **`header`**: `{"type":"header","format":"textcas-ndjson","schema":1,"hash_alg":"sha256","scope_id":"...","doc_id":null,"exported_at":"..."}`
2. **`chunk`** (deduplicated, sorted by ascending `hash`): `{"type":"chunk","hash":"<64-hex>","size":612,"text":"..."}`
3. **`manifest`** (sorted by `(doc_id, version)` ascending): `{"type":"manifest","manifest":{...Schema 1 Manifest...}}`
4. **`footer`**: `{"type":"footer","documents":N,"manifests":M,"chunks":K,"chunk_bytes":B,"archive_hash":"<sha256 of all preceding lines + LF>"}`

Importers MUST verify every chunk's SHA-256, byte length, and UTF-8 validity, verify every manifest's structure and `content_hash`, verify `footer` counts and `archive_hash`, preserve exact original version numbers (including pruned suffixes), skip identical pre-existing versions idempotently, and abort with an integrity error before writing on any conflict or tampering.
