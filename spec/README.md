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
3. **`tree` (reserved in v0.1)**:
   ```json
   { "type": "tree", "hash": "<64-hex>", "size": 65536, "depth": 1 }
   ```
   Reserved for recursive sub-manifest trees in future releases. v0.1 parsers MUST recognize this variant during deserialization and return an explicit unsupported-entry error when asked to reconstruct or diff a `tree` entry.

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

## 6. Two-Stage Diff Semantics

1. **Stage 1 (Manifest alignment — zero chunk I/O)**:
   - Each entry is represented by its content hash (`sha256(inline.text)` for `inline`, `chunk.hash` for `chunk`).
   - Matching entry signatures are skipped without loading chunk bodies.
   - Only chunk hashes inside changed spans are returned in `required_hashes`.
2. **Stage 2 (Changed-span fine-grained diff)**:
   - Caller fetches only `required_hashes` for the target `scope_id`.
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

For an existing UTF-8 database, have the owner install the schema once. Use
a trusted search path and grant the application schema USAGE and only SELECT
and INSERT on the two tables. Scope checks are enforced by the application.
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
