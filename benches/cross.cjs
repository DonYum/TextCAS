const fs = require("node:fs");
const tc = require("../crates/textcas-wasm/pkg/nodejs");
const path = process.argv[2];
const a = fs.readFileSync(path, "utf8");
const b = fs.readFileSync(path + ".edit", "utf8");
const cfg = { strategy: "paragraph", inline_threshold: 0 };
const chunks = new Map();

function manifest(text, version) {
  const doc = tc.chunkText(text, cfg);
  for (const chunk of doc.chunks) chunks.set(chunk.hash, chunk.bytes);
  return {
    schema: 1, hash_alg: "sha256", scope_id: "bench", doc_id: "file",
    version, parent_version: version === 1 ? null : 1, restored_from: null,
    created_at: "2026-01-01T00:00:00Z", author: null, message: null,
    content_hash: doc.content_hash, total_bytes: doc.total_bytes, entries: doc.entries,
  };
}

function measure(f) {
  for (let i = 0; i < 3; ++i) f();
  return Array.from({ length: 100 }, () => {
    const start = process.hrtime.bigint();
    f();
    return Number(process.hrtime.bigint() - start);
  });
}

const old = manifest(a, 1);
const next = manifest(b, 2);
const plan = () => tc.planDiff(old, next);
const changed = Object.fromEntries(plan().required_hashes.map(h => [h, chunks.get(h)]));
const diff = () => tc.executeDiff(old, next, plan(), changed, {
  context_lines: 3, inline_diff: true,
});
const result = diff();
if (result.stats.is_identical || !result.hunks.length) throw Error("missing diff");
console.log(JSON.stringify({
  chunk: measure(() => tc.chunkText(a, cfg)), diff: measure(diff),
  hash: next.content_hash, entries: next.entries.length, loaded: result.stats.loaded_chunks,
}));
