import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import {
  chunkText,
  executeDiff,
  executeDiffAgainstText,
  formatUnifiedDiff,
  hashText,
  planDiff,
  planDiffAgainstText,
  reconstructText,
  requiredChunkHashes,
  verifyManifest,
  type ChunkConfig,
  type ChunkMap,
  type DiffOptions,
  type Manifest,
  type TextCasError,
} from "../pkg/nodejs/textcas_wasm.js";

const here = dirname(fileURLToPath(import.meta.url));
const specVectorsDir = resolve(here, "../../../spec/vectors");

interface ReconstructVector {
  name: string;
  expected_text: string;
  manifest: Manifest;
  chunks: Record<string, string>;
}

interface DiffVector {
  name: string;
  old_manifest: Manifest;
  new_manifest: Manifest;
  expected_required_hashes: string[];
  expected_skipped_chunks: number;
  changed_chunks_only: Record<string, string>;
}

interface EnhancedDiffVector {
  name: string;
  old_manifest: Manifest;
  new_manifest: Manifest;
  options: DiffOptions;
  expected_hunk_headers: string[];
  expected_unified_substrings: string[];
}

interface DraftDiffVector {
  name: string;
  base_manifest: Manifest;
  draft_text: string;
  expected_required_hashes: string[];
  expected_skipped_chunks: number;
  changed_chunks_only: Record<string, string>;
  expected_old_start_line: number;
  expected_new_start_line: number;
  expected_unified_substrings: string[];
}

interface InvalidVector {
  name: string;
  reason: string;
  manifest: Manifest;
}

interface GoldenVectorFile {
  reconstruct_vectors: ReconstructVector[];
  diff_vectors: DiffVector[];
  reserved_tree_vector: { name: string; manifest: Manifest };
  invalid_vectors: InvalidVector[];
  enhanced_diff_vectors: EnhancedDiffVector[];
  draft_diff_vectors: DraftDiffVector[];
}

interface InteropVector {
  name: string;
  strategy: "markdown" | "paragraph";
  inline_threshold: number;
  expected_text: string;
  manifest: Manifest;
  chunks: Record<string, string>;
}

const golden: GoldenVectorFile = JSON.parse(
  readFileSync(resolve(specVectorsDir, "v1-golden-vectors.json"), "utf8")
);
const interop: InteropVector[] = JSON.parse(
  readFileSync(resolve(specVectorsDir, "v1-interop.json"), "utf8")
);

function expectTextCasError(fn: () => unknown, expectedCode?: string): TextCasError {
  try {
    fn();
  } catch (err) {
    const e = err as TextCasError;
    expect(e).toBeInstanceOf(Error);
    if (expectedCode) {
      expect(e.code).toBe(expectedCode);
    }
    return e;
  }
  throw new Error(`Expected function to throw${expectedCode ? ` (${expectedCode})` : ""}`);
}

describe("spec/vectors/v1-golden-vectors.json", () => {
  it("passes all reconstruct_vectors and verifyManifest checks", () => {
    for (const vec of golden.reconstruct_vectors) {
      const text = reconstructText(vec.manifest, vec.chunks);
      expect(text, vec.name).toBe(vec.expected_text);
      expect(hashText(text), vec.name).toBe(vec.manifest.content_hash);

      const report = verifyManifest(vec.manifest, vec.chunks);
      expect(report.scope_id, vec.name).toBe(vec.manifest.scope_id);
      expect(report.doc_id, vec.name).toBe(vec.manifest.doc_id);
      expect(report.version, vec.name).toBe(vec.manifest.version);
      expect(report.total_bytes, vec.name).toBe(vec.manifest.total_bytes);
      expect(report.content_hash, vec.name).toBe(vec.manifest.content_hash);
      expect(report.unique_chunks_verified, vec.name).toBe(
        Object.keys(vec.chunks).length
      );

      // Also verify chunk_text reproduces content_hash and exact text round-trip.
      const chunked = chunkText(vec.expected_text);
      expect(chunked.total_bytes, vec.name).toBe(vec.manifest.total_bytes);
      expect(chunked.content_hash, vec.name).toBe(vec.manifest.content_hash);
      const chunkMap = new Map<string, Uint8Array>();
      for (const c of chunked.chunks) {
        expect(c.bytes).toBeInstanceOf(Uint8Array);
        expect(c.bytes.byteLength).toBe(c.size);
        chunkMap.set(c.hash, c.bytes);
      }
      const rebuiltManifest: Manifest = {
        ...vec.manifest,
        entries: chunked.entries,
      };
      expect(reconstructText(rebuiltManifest, chunkMap), vec.name).toBe(
        vec.expected_text
      );
      expect(requiredChunkHashes(rebuiltManifest), vec.name).toEqual(
        chunked.chunks.map((c) => c.hash)
      );
    }
  });

  it("passes all two-stage diff_vectors skipping unchanged chunks", () => {
    for (const vec of golden.diff_vectors) {
      const plan = planDiff(vec.old_manifest, vec.new_manifest);
      expect(plan.required_hashes, vec.name).toEqual(vec.expected_required_hashes);
      expect(plan.stats.skipped_chunks, vec.name).toBe(vec.expected_skipped_chunks);
      expect(plan.stats.is_identical, vec.name).toBe(false);

      const result = executeDiff(
        vec.old_manifest,
        vec.new_manifest,
        plan,
        vec.changed_chunks_only
      );
      expect(result.stats.skipped_chunks, vec.name).toBe(vec.expected_skipped_chunks);
      expect(result.stats.loaded_chunks, vec.name).toBe(
        vec.expected_required_hashes.length
      );
      expect(result.hunks.length, vec.name).toBeGreaterThan(0);

      const unified = formatUnifiedDiff(result);
      expect(unified, vec.name).toContain("--- tenant-alpha/architecture-charter@v1");
      expect(unified, vec.name).toContain("+++ tenant-alpha/architecture-charter@v2");
      expect(unified, vec.name).toContain("restored_from");
    }
  });

  it("handles reserved_tree_vector requiring payload only for reconstruction", () => {
    const manifest = golden.reserved_tree_vector.manifest;
    expect(requiredChunkHashes(manifest)).toHaveLength(1);
    expectTextCasError(() => reconstructText(manifest, {}), "missing_chunk");
    expectTextCasError(() => verifyManifest(manifest, {}), "missing_chunk");
    expect(planDiff(manifest, manifest).required_hashes).toEqual([]);
  });

  it("rejects all invalid_vectors with structured error codes", () => {
    for (const vec of golden.invalid_vectors) {
      expectTextCasError(() => verifyManifest(vec.manifest, {}));
      expectTextCasError(() => reconstructText(vec.manifest, {}));
      expectTextCasError(() => planDiff(vec.manifest, vec.manifest));
    }
  });

  it("passes all enhanced_diff_vectors (context folding + inline word/CJK diff)", () => {
    for (const vec of golden.enhanced_diff_vectors) {
      const plan = planDiff(vec.old_manifest, vec.new_manifest);
      const result = executeDiff(
        vec.old_manifest,
        vec.new_manifest,
        plan,
        {},
        vec.options
      );
      const unified = formatUnifiedDiff(result);
      for (const header of vec.expected_hunk_headers) {
        expect(unified, `${vec.name} header ${header}`).toContain(header);
      }
      for (const snippet of vec.expected_unified_substrings) {
        expect(unified, `${vec.name} snippet ${snippet}`).toContain(snippet);
      }
    }
  });

  it("passes all draft_diff_vectors with zero unchanged chunk I/O and exact line numbers", () => {
    for (const vec of golden.draft_diff_vectors) {
      const plan = planDiffAgainstText(vec.base_manifest, vec.draft_text);
      expect(plan.required_hashes, vec.name).toEqual(vec.expected_required_hashes);
      expect(plan.stats.skipped_chunks, vec.name).toBe(vec.expected_skipped_chunks);

      const result = executeDiffAgainstText(
        vec.base_manifest,
        vec.draft_text,
        plan,
        vec.changed_chunks_only,
        { context_lines: 0, inline_diff: true }
      );
      expect(result.new_version, vec.name).toBeNull();
      expect(result.new_label, vec.name).toBe("draft");
      expect(result.hunks[0]?.old_start_line, vec.name).toBe(
        vec.expected_old_start_line
      );
      expect(result.hunks[0]?.new_start_line, vec.name).toBe(
        vec.expected_new_start_line
      );

      const unified = formatUnifiedDiff(result);
      for (const snippet of vec.expected_unified_substrings) {
        expect(unified, `${vec.name} snippet ${snippet}`).toContain(snippet);
      }
    }
  });
});

describe("spec/vectors/v1-interop.json", () => {
  it("reproduces exact entries, chunks, and reconstructed bytes across all interop cases", () => {
    for (const vec of interop) {
      const cfg: ChunkConfig = {
        strategy: vec.strategy,
        inline_threshold: vec.inline_threshold,
      };
      const chunked = chunkText(vec.expected_text, cfg);
      expect(chunked.entries, vec.name).toEqual(vec.manifest.entries);
      expect(chunked.total_bytes, vec.name).toBe(vec.manifest.total_bytes);
      expect(chunked.content_hash, vec.name).toBe(vec.manifest.content_hash);

      const reconstructed = reconstructText(vec.manifest, vec.chunks);
      expect(reconstructed, vec.name).toBe(vec.expected_text);
    }
  });
});

describe("error handling and binary chunk inputs", () => {
  it("detects tampered chunk bytes, missing chunks, and invalid UTF-8 Uint8Array", () => {
    const vec = golden.reconstruct_vectors.find(
      (v) => v.name === "mixed_markdown_v1"
    )!;
    const [firstHash, firstBody] = Object.entries(vec.chunks)[0]!;

    // Missing chunk
    const missingMap: ChunkMap = { ...vec.chunks };
    delete (missingMap as Record<string, string>)[firstHash];
    expectTextCasError(() => reconstructText(vec.manifest, missingMap), "missing_chunk");

    // Tampered hash (same length)
    const tamperedBytes = new TextEncoder().encode(firstBody);
    tamperedBytes[0] = (tamperedBytes[0]! + 1) & 0xff;
    expectTextCasError(
      () =>
        verifyManifest(vec.manifest, {
          ...vec.chunks,
          [firstHash]: tamperedBytes,
        }),
      "hash_mismatch"
    );

    // Invalid UTF-8 bytes with matching hash/size triggers invalid_utf8
    const badUtf8 = new Uint8Array([0xff, 0xfe, 0xfd]);
    const badHash = "88823c9487976e78e1e2b8f09c5f2f74c5f76e66d023879c20e15928f4d06b54";
    const badManifest: Manifest = {
      schema: 1,
      hash_alg: "sha256",
      scope_id: "tenant-alpha",
      doc_id: "bad-utf8",
      version: 1,
      created_at: "2026-12-30T09:00:00Z",
      total_bytes: 3,
      content_hash: badHash,
      entries: [{ type: "chunk", hash: badHash, size: 3 }],
    };
    const err = expectTextCasError(() =>
      reconstructText(badManifest, { [badHash]: badUtf8 })
    );
    expect(["invalid_utf8", "hash_mismatch"]).toContain(err.code);
  });
});

interface TreeVectorFile {
  text: string;
  blobs: Record<string, string>;
  cases: Array<{
    name: string;
    manifest: Manifest;
    error: "hash" | "size" | "tree" | null;
    overrides: Record<string, string>;
  }>;
}

const treeVectors: TreeVectorFile = JSON.parse(
  readFileSync(resolve(specVectorsDir, "v1-trees.json"), "utf8")
);

describe("spec/vectors/v1-trees.json", () => {
  it("reconstructs valid nested_shared tree and rejects all 9 invalid tree cases", () => {
    expect(treeVectors.cases).toHaveLength(10);
    for (const tc of treeVectors.cases) {
      const chunks: Record<string, string> = {
        ...treeVectors.blobs,
        ...tc.overrides,
      };
      if (tc.error === null) {
        expect(reconstructText(tc.manifest, chunks), tc.name).toBe(treeVectors.text);
        const report = verifyManifest(tc.manifest, chunks);
        expect(report.unique_chunks_verified, tc.name).toBe(4);
        expect(report.chunk_entries, tc.name).toBe(4);
      } else {
        const expectedCode =
          tc.error === "hash"
            ? "hash_mismatch"
            : tc.error === "size"
              ? "size_mismatch"
              : "invalid_tree";
        expectTextCasError(() => reconstructText(tc.manifest, chunks), expectedCode);
        expectTextCasError(() => verifyManifest(tc.manifest, chunks), expectedCode);
      }
    }
  });
});
