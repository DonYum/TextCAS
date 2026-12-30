# TextCAS

**TextCAS** (*Text Content-Addressed Store*) is a reusable, storage-agnostic text versioning and diff engine built around **structured manifests, inline short segments, tenant-scoped content-addressed chunks, and two-stage diffing**.

> Status: **v0.1 Implemented** — Rust Cargo Workspace (`spec/` + `textcas-core` + `textcas-store` + `textcas-cli` + `textcas-wasm`, MSRV `1.75`) + Official Go Adapter (`adapters/go/`).

## Core Idea

Each version is stored as an immutable **Manifest** (Schema 1 JSON) rather than a raw monolithic blob:

- **Short segments are stored inline** (`< 256` bytes by default, avoiding hash/pointer overhead for headings or short lines).
- **Longer segments are stored as immutable content-addressed Chunks** addressed strictly by `(scope_id, hash)` (`sha256`) for multi-tenant isolation.
- **Opt-in recursive chunking** with `ChunkConfig { max_chunk_bytes: Some(32 * 1024), ..Default::default() }`. Existing struct literals must add the new field or use a default update. Upgrade readers before enabling tree writes.
- **Optional zstd** with `textcas-store/zstd` and `TextCas::new(store.clone(), CompressedChunkStore::new(store))`. See the [format and compatibility rules](spec/README.md).
- **Two-stage Sans-I/O diff**:
  1. `plan_diff` (in `textcas-core`, zero I/O) aligns manifests purely by entry signatures—identical chunks are skipped without loading chunk bodies, returning only changed `required_hashes`.
  2. The store/service layer (`TextCas::diff` / `TextCas::diff_against_text`) progressively resolves changed nodes and leaves from `ChunkStore` and passes them to pure `execute_diff` (in `textcas-core`) for chunk verification and fine-grained line diffs.

## Installation

### Prebuilt Binaries (No Rust Toolchain Required)

Linux (`x86_64` / `aarch64`, static musl) and macOS (`arm64` / `x86_64`):

```bash
curl -fsSL https://raw.githubusercontent.com/DonYum/TextCAS/main/install.sh | sh
```

You can customize the install with environment variables:

```bash
curl -fsSL https://raw.githubusercontent.com/DonYum/TextCAS/main/install.sh | \
  TEXTCAS_VERSION=v0.1.0 TEXTCAS_INSTALL_DIR=/usr/local/bin sh
```

Windows (`x86_64`) and manual downloads: grab the archive and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/DonYum/TextCAS/releases).

### From Source (`cargo install`)

```bash
# Local SQLite + FS backends (default)
cargo install --git https://github.com/DonYum/TextCAS.git textcas-cli

# Include optional remote PostgreSQL backend
cargo install --git https://github.com/DonYum/TextCAS.git textcas-cli --features postgres
```

## CLI Quickstart (Zero-Config Workspace)

Initialize a workspace once (creates `.textcas/config.toml` and `.textcas/store.db`), then run commands from the workspace root or any nested subdirectory:

```bash
# 1. Initialize local workspace (default: SQLite; pass --backend fs for filesystem store)
textcas init

# 2. Store document versions from file, inline --text, or stdin
textcas put charter.md --text $'# Charter\n\nInitial version.\n' -m "v1"
textcas put charter.md --text $'# Charter\n\nUpdated version with audit rules.\n' --expected-version 1 --skip-unchanged -m "v2"
cat notes.md | textcas put notes.md -m "from stdin"

# 3. Browse documents, version history, two-stage diff & zero-write draft diff
textcas ls
textcas log charter.md
textcas diff charter.md 1 2
textcas diff-draft charter.md --file ./charter-draft.md

# 4. Restore historical versions (append-only), verify integrity, and view dedup stats
textcas restore charter.md 1 --expected-version 2
textcas get charter.md
textcas verify
textcas stats

# 5. Lifecycle management, scope-isolated Mark-and-Sweep GC (dry-run by default) & portable NDJSON migration
textcas prune charter.md --retain-latest 10          # preview
textcas prune charter.md --retain-latest 10 --execute
textcas rm old-draft.md                              # preview
textcas rm old-draft.md --execute
textcas gc                                           # preview (default --min-age 5m)
textcas gc --execute --min-age 5m
textcas export --scope default --output backup.ndjson
textcas --backend fs --store ./target-fs import --input backup.ndjson
```

> Backward compatibility: v0.1 aliases `save` (`put`), `--skip-if-unchanged` (`--skip-unchanged`), `list <doc_id>` (`log`), and `inspect <doc_id>` remain supported.

## Configuration & Discovery Precedence

`textcas` resolves configuration in strict priority order (highest to lowest):

1. **CLI flags**: `--backend`, `--store`, `--scope`, `--inline-threshold`, `--strategy`, `--color`, `--json`
2. **Environment variables**: `TEXTCAS_BACKEND`, `TEXTCAS_STORE`, `TEXTCAS_SCOPE`, `TEXTCAS_INLINE_THRESHOLD`, `TEXTCAS_STRATEGY`, `TEXTCAS_COLOR` (`NO_COLOR` is honored when `--color auto`)
3. **Nearest ancestor workspace config**: walks upward from current directory to find `.textcas/config.toml`
4. **User global config**: `$XDG_CONFIG_HOME/textcas/config.toml` (defaults to `~/.config/textcas/config.toml`)

Example `.textcas/config.toml` or `~/.config/textcas/config.toml`:

```toml
backend = "sqlite" # "sqlite", "fs", or "postgres"
store = "store.db" # relative paths resolve against this config file's directory
scope = "default"
inline_threshold = 256
strategy = "markdown"
```

Switching to a remote PostgreSQL store (when built with `--features postgres`) requires only pointing `--store` / `TEXTCAS_STORE` / `config.toml` at a `postgres://` URI (backend is auto-detected):

```bash
export TEXTCAS_STORE="postgres://user:pass@localhost:5432/textcas"
export TEXTCAS_SCOPE="team-a"
textcas ls --json
```

## Scripting, AI Agents & Exit-Code Contract

Every command supports `--json` for deterministic machine-readable output:

- **Success**: writes structured JSON directly to `stdout` (no ANSI escape sequences).
- **Failure**: writes structured error JSON (`{"error": "...", "code": N, "message": "..."}`) to `stderr`.

| Exit Code | Meaning | JSON `error` |
| --- | --- | --- |
| `0` | Success | — |
| `1` | General, I/O, configuration, or feature-disabled error | `error` / `config_error` / `feature_disabled` |
| `2` | Invalid CLI usage or arguments (`clap`) | `invalid_arguments` (when `--json` is set) |
| `3` | Optimistic concurrency version conflict (`--expected-version`) | `version_conflict` |
| `4` | Resource not found (workspace, document, or version) | `not_found` / `workspace_not_found` |
| `5` | Cryptographic or structural integrity verification failure | `integrity_error` |

## Shell Completions

```bash
# Bash
textcas completions bash > ~/.local/share/bash-completion/completions/textcas

# Zsh
textcas completions zsh > ~/.zfunc/_textcas

# Fish
textcas completions fish > ~/.config/fish/completions/textcas.fish
```

## Repository Layout

```text
TextCAS/
├── .github/workflows/             # Cross-platform CI & tag-triggered Release pipelines
├── install.sh                     # POSIX one-line installer with SHA-256 verification
├── spec/                          # Language-neutral SSOT: Schema 1 JSON Schemas & golden vectors
│   ├── README.md
│   ├── manifest.schema.json
│   ├── chunk.schema.json
│   ├── postgres.sql
│   └── vectors/                   # Golden and interoperability fixtures
├── crates/
│   ├── textcas-core/              # Pure sync, zero-I/O Sans-I/O core (chunker/manifest/verify/diff)
│   ├── textcas-store/             # Async ManifestStore/ChunkStore traits + memory/sqlite/fs + optional postgres
│   ├── textcas-cli/               # Single-binary `textcas` CLI
│   └── textcas-wasm/              # Pure sync WebAssembly / TypeScript bindings & Vitest golden tests
├── adapters/
│   └── go/                        # Zero-CGO official Go core + pgx.Tx / *sql.Tx PostgreSQL adapter
└── docs/
    └── design-discussion.md       # Architecture rationale, tech stack selection, and aligned v0.1 boundaries
```

## Multi-Language Bindings & Adapters

- **WebAssembly / TypeScript (`crates/textcas-wasm`)**: Pure synchronous `wasm-bindgen` bindings exposing `chunkText`, `planDiff`, `executeDiff`, `planDiffAgainstText`, `executeDiffAgainstText`, `reconstructText`, `verifyManifest`, `formatUnifiedDiff`, `requiredChunkHashes`, and `hashText` with full `.d.ts` declarations and zero `tokio` / OS I/O dependencies. See [`crates/textcas-wasm/README.md`](crates/textcas-wasm/README.md).
- **Official Go Adapter (`adapters/go/`)**: Standalone zero-CGO Go module with a pure-stdlib core (`textcas`), driver-agnostic PostgreSQL protocol (`pgstore`), `*sql.Tx` adapter (`sqlstore`), and `pgx/v5` transaction adapter (`pgxstore`) for atomic writes inside caller-owned transactions. See [`adapters/go/README.md`](adapters/go/README.md).

## Development & Testing

Build and test the full workspace (compatible with Rust `1.75+`):

```bash
cargo test --workspace --all-targets
(cd crates/textcas-wasm && npm ci && npm run verify)
(cd adapters/go && go test -race ./...)
```

For the optional PostgreSQL backend and cross-language round-trip suites (Python + Go `pgx.Tx` / `*sql.Tx` ↔ Rust `textcas-cli`), run `./scripts/test-postgres.sh` and `./scripts/test-go-postgres.sh` (or see [the setup guide](spec/README.md#8-postgresql-and-cross-language-tests)).
