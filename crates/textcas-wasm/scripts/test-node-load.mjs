import { execFileSync } from "node:child_process";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const crateDir = resolve(here, "..");
const nodeEntry = resolve(crateDir, "pkg", "nodejs", "textcas_wasm.js");
const webEntry = resolve(crateDir, "pkg", "web", "textcas_wasm.js");
const webWasm = resolve(crateDir, "pkg", "web", "textcas_wasm_bg.wasm");

function runNode(args, label) {
  const out = execFileSync(process.execPath, args, {
    cwd: crateDir,
    encoding: "utf8",
  }).trim();
  console.log(`[node-load] ${label}: ${out}`);
}

// 1. Native Node CommonJS require() against pkg/nodejs/textcas_wasm.js
runNode(
  [
    "-e",
    `
const assert = require("node:assert/strict");
const wasm = require(${JSON.stringify(nodeEntry)});
const text = "# Title\\n\\n" + "内容块验证文本。".repeat(20) + "\\n";
const chunked = wasm.chunkText(text);
assert.equal(chunked.total_bytes, Buffer.byteLength(text, "utf8"));
assert.ok(chunked.chunks.length >= 1);
const chunks = Object.fromEntries(chunked.chunks.map((c) => [c.hash, c.bytes]));
const manifest = {
  schema: 1,
  hash_alg: "sha256",
  scope_id: "node-cjs",
  doc_id: "doc",
  version: 1,
  created_at: "2026-12-30T00:00:00Z",
  total_bytes: chunked.total_bytes,
  content_hash: chunked.content_hash,
  entries: chunked.entries,
};
assert.equal(wasm.reconstructText(manifest, chunks), text);
assert.equal(wasm.verifyManifest(manifest, chunks).unique_chunks_verified, chunked.chunks.length);
console.log("OK");
`,
  ],
  "CJS require(pkg/nodejs/textcas_wasm.js)"
);

// 2. Native Node ESM import() against pkg/nodejs/textcas_wasm.js
runNode(
  [
    "--input-type=module",
    "-e",
    `
import assert from "node:assert/strict";
import * as wasm from ${JSON.stringify(nodeEntry)};
const text = "hello ESM import\\n";
const chunked = wasm.chunkText(text);
assert.equal(wasm.hashText(text), chunked.content_hash);
const manifest = {
  schema: 1,
  hash_alg: "sha256",
  scope_id: "node-esm",
  doc_id: "doc",
  version: 1,
  created_at: "2026-12-30T00:00:00Z",
  total_bytes: chunked.total_bytes,
  content_hash: chunked.content_hash,
  entries: chunked.entries,
};
assert.equal(wasm.reconstructText(manifest, {}), text);
const plan = wasm.planDiffAgainstText(manifest, "hello ESM updated\\n");
const diff = wasm.executeDiffAgainstText(manifest, "hello ESM updated\\n", plan, {});
assert.ok(wasm.formatUnifiedDiff(diff).includes("+hello ESM updated"));
console.log("OK");
`,
  ],
  "ESM import(pkg/nodejs/textcas_wasm.js)"
);

// 3. Native Node ESM import() against pkg/web/textcas_wasm.js + initSync()
runNode(
  [
    "--input-type=module",
    "-e",
    `
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import init, { initSync, chunkText, hashText } from ${JSON.stringify(webEntry)};
assert.equal(typeof init, "function");
initSync(readFileSync(${JSON.stringify(webWasm)}));
const text = "hello web wasm\\n";
assert.equal(chunkText(text).content_hash, hashText(text));
console.log("OK");
`,
  ],
  "ESM import(pkg/web/textcas_wasm.js) + initSync"
);
