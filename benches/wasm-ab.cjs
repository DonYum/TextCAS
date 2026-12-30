// Compare two Node packages in one process. Alternate the first call in each pair.
const assert = require("node:assert/strict");
const { createHash } = require("node:crypto");
const { readFileSync } = require("node:fs");
const { resolve } = require("node:path");

const [baseline, candidate, file] = process.argv.slice(2);
if (!file) throw Error("usage: node benches/wasm-ab.cjs BASE_PKG NEW_PKG SAMPLE");
const modules = [baseline, candidate].map(dir => require(resolve(dir)));
assert.notEqual(modules[0], modules[1], "use two different WASM packages");
const text = readFileSync(file, "utf8");
const cfg = { strategy: "paragraph", inline_threshold: 0 };
const run = i => modules[i].chunkText(text, cfg);
const sha256 = createHash("sha256").update(text).digest("hex");
const original = run(0);
assert.equal(original.content_hash, sha256);
assert.deepEqual(run(1), original);

for (let round = 0; round < 5; round++) {
  const samples = [[], []];
  for (let pair = -10; pair < 100; pair++) {
    const first = (round + pair) & 1;
    for (const i of [first, 1 - first]) {
      const start = process.hrtime.bigint();
      run(i);
      const ns = Number(process.hrtime.bigint() - start);
      if (pair >= 0) samples[i].push(ns);
    }
  }
  console.log(JSON.stringify({ round: round + 1, sha256, bytes: Buffer.byteLength(text),
    baseline_ns: samples[0], candidate_ns: samples[1] }));
}
