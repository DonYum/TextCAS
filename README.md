# TextCAS

**TextCAS** (*Text Content-Addressed Store*) is a reusable, storage-agnostic text versioning and diff module built around **structured manifests, inline short segments, content-addressed chunks, and optional recursive chunk trees**.

> Status: **Design & Architecture Discussion** — see [docs/design-discussion.md](docs/design-discussion.md) for the full design rationale, engineering trade-offs, tech stack selection, and open decisions.

## Motivation

Many modern collaborative & AI-assisted products need lightweight, auditable text versioning across multiple object types—not just traditional docs:

- Project goals, principles, and living charters
- Knowledge base documents & runbooks
- Agent long-term memory & aligned decision summaries
- Rules, checklists, and prompt/skill templates
- High-frequency snapshots or large structured text artifacts

Full Git workflows (branches, merges, PRs) are often too heavy for non-code objects and suffer from multi-repo/branch drift, while naive whole-document snapshots duplicate data and make large-text diffing inefficient. **TextCAS** aims to extract text versioning into a clean, independent module with a pluggable storage layer.

## Core Idea

Each version is stored as a **Manifest** (a structured sequence of entries) rather than a raw monolithic blob:

- **Short segments are stored inline** (avoiding hash/pointer overhead for headings or short lines, similar to Small String Optimization).
- **Longer segments are stored as immutable content-addressed Chunks** referenced by cryptographic hash (e.g., `sha256`).
- **Oversized segments can be stored recursively** as sub-manifests (a Merkle-like chunk tree).
- **Two-stage parallel diff**:
  1. Compare two manifests at the chunk-ref level first—identical hashes are skipped immediately without loading chunk bodies.
  2. Load only the changed/paired chunks and compute fine-grained line/character diffs concurrently.

## Repository Layout

- [docs/design-discussion.md](docs/design-discussion.md) — Full design discussion, architecture trade-offs, pitfalls, tech stack comparison, and open questions before v0.1 implementation.
