# TextCAS

**TextCAS** (*Text Content-Addressed Store*) is a reusable, storage-agnostic text versioning and diff engine built around **structured manifests, inline short segments, tenant-scoped content-addressed chunks, and two-stage diffing**.

> Status: **v0.1 Implemented** — Rust Cargo Workspace (`spec/` + `textcas-core` + `textcas-store` + `textcas-cli`, MSRV `1.75`).

## Core Idea

Each version is stored as an immutable **Manifest** (Schema 1 JSON) rather than a raw monolithic blob:

- **Short segments are stored inline** (`< 256` bytes by default, avoiding hash/pointer overhead for headings or short lines).
- **Longer segments are stored as immutable content-addressed Chunks** addressed strictly by `(scope_id, hash)` (`sha256`) for multi-tenant isolation.
- **Schema-ready for future evolution**: `ManifestEntry::Tree` is reserved in Schema 1 for recursive sub-manifests, and optional `parent_version` is populated/reserved for future proposal/draft branching.
- **Two-stage Sans-I/O diff**:
  1. `plan_diff` aligns manifests purely by entry signatures—identical chunks are skipped without loading chunk bodies.
  2. `execute_diff` fetches only changed chunk hashes and computes fine-grained line diffs.

## Repository Layout

```text
TextCAS/
├── spec/                          # Language-neutral SSOT: Schema 1 JSON Schemas & golden vectors
│   ├── README.md
│   ├── manifest.schema.json
│   ├── chunk.schema.json
│   └── vectors/v1-golden-vectors.json
├── crates/
│   ├── textcas-core/              # Pure sync, zero-I/O Sans-I/O core (chunker/manifest/verify/diff)
│   ├── textcas-store/             # Async ManifestStore/ChunkStore traits + memory/sqlite/fs backends
│   └── textcas-cli/               # Single-binary `textcas` CLI
└── docs/
    └── design-discussion.md       # Architecture rationale, tech stack selection, and aligned v0.1 boundaries
```

## Quickstart

Build and test the full workspace (compatible with Rust `1.75+`):

```bash
cargo test --workspace --all-targets
```

Run the CLI (`--backend sqlite` or `--backend fs`):

```bash
# Save v1 and a modified v2 under the same tenant scope and doc_id
cargo run -p textcas-cli -- --store /tmp/demo.db --scope acme save charter.md --text $'# Charter\n\nInitial version.\n' -m "v1"
cargo run -p textcas-cli -- --store /tmp/demo.db --scope acme save charter.md --text $'# Charter\n\nUpdated version with audit rules.\n' -m "v2"
cargo run -p textcas-cli -- --store /tmp/demo.db --scope acme list charter.md

# Diff v1 -> v2, restore v1 (appends v3), verify all versions, and inspect latest manifest
cargo run -p textcas-cli -- --store /tmp/demo.db --scope acme diff charter.md 1 2
cargo run -p textcas-cli -- --store /tmp/demo.db --scope acme restore charter.md 1
cargo run -p textcas-cli -- --store /tmp/demo.db --scope acme verify charter.md
cargo run -p textcas-cli -- --store /tmp/demo.db --scope acme inspect charter.md
```
