import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const here = dirname(fileURLToPath(import.meta.url));
const crateDir = resolve(here, "..");
const repoRoot = resolve(crateDir, "../..");

const MAX_RAW_BYTES = 700 * 1024;
const MAX_GZIP_BYTES = 260 * 1024;

const wasmPath = resolve(crateDir, "pkg", "nodejs", "textcas_wasm_bg.wasm");
const dtsPath = resolve(crateDir, "pkg", "nodejs", "textcas_wasm.d.ts");

const wasmBytes = readFileSync(wasmPath);
const gzipBytes = gzipSync(wasmBytes, { level: 9 });

console.log(
  `[bundle-check] raw=${wasmBytes.length} bytes (${(wasmBytes.length / 1024).toFixed(1)} KiB), gzip=${gzipBytes.length} bytes (${(gzipBytes.length / 1024).toFixed(1)} KiB)`
);

if (wasmBytes.length > MAX_RAW_BYTES) {
  throw new Error(
    `WASM raw size ${wasmBytes.length} exceeds budget ${MAX_RAW_BYTES} bytes`
  );
}
if (gzipBytes.length > MAX_GZIP_BYTES) {
  throw new Error(
    `WASM gzip size ${gzipBytes.length} exceeds budget ${MAX_GZIP_BYTES} bytes`
  );
}

// Inspect compiled WASM imports to guarantee zero WASI / OS I/O host imports.
const allowedGlueModules = new Set([
  "__wbindgen_placeholder__",
  "./textcas_wasm_bg.js",
  "wbg",
]);
const mod = new WebAssembly.Module(wasmBytes);
const imports = WebAssembly.Module.imports(mod);
const badImports = imports.filter(
  (imp) => !allowedGlueModules.has(imp.module)
);
if (badImports.length > 0) {
  throw new Error(
    `Unexpected non-bindgen WASM imports: ${JSON.stringify(badImports)}`
  );
}
console.log(
  `[bundle-check] WASM imports verified (${imports.length} wasm-bindgen glue imports, 0 WASI/OS imports)`
);

// Inspect Cargo dependency tree on wasm32-unknown-unknown for forbidden runtime/I/O crates.
const tree = execFileSync(
  "cargo",
  ["tree", "--locked", "-p", "textcas-wasm", "--target", "wasm32-unknown-unknown"],
  { cwd: repoRoot, encoding: "utf8" }
);

const forbiddenCrates = [
  "tokio",
  "mio",
  "rusqlite",
  "tokio-postgres",
  "deadpool",
  "reqwest",
  "hyper",
  "clap",
  "getrandom",
];
for (const crate of forbiddenCrates) {
  const re = new RegExp(`\\b${crate}\\s+v\\d+`);
  if (re.test(tree)) {
    throw new Error(
      `Forbidden dependency '${crate}' found in textcas-wasm dependency tree:\n${tree}`
    );
  }
}
console.log(
  `[bundle-check] cargo tree verified: zero tokio / OS I/O / DB crates`
);

// Verify generated TypeScript declaration file exports all promised symbols.
const dts = readFileSync(dtsPath, "utf8");
const requiredExports = [
  "chunkText",
  "planDiff",
  "executeDiff",
  "planDiffAgainstText",
  "executeDiffAgainstText",
  "reconstructText",
  "verifyManifest",
  "formatUnifiedDiff",
  "requiredChunkHashes",
  "hashText",
  "interface Manifest",
  "interface DiffPlan",
  "interface DiffOptions",
  "interface DiffResult",
  "interface VerifyReport",
];
for (const symbol of requiredExports) {
  if (!dts.includes(symbol)) {
    throw new Error(`Expected symbol '${symbol}' missing from ${dtsPath}`);
  }
}
console.log(
  `[bundle-check] TypeScript declarations verified (${requiredExports.length} symbols present)`
);
