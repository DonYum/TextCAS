import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const here = dirname(fileURLToPath(import.meta.url));
const crateDir = resolve(here, "..");
const repoRoot = resolve(crateDir, "../..");
const targetDir = process.env.CARGO_TARGET_DIR
  ? resolve(process.env.CARGO_TARGET_DIR)
  : resolve(repoRoot, "target");

function run(cmd, args, cwd = repoRoot) {
  execFileSync(cmd, args, { cwd, stdio: "inherit" });
}

function hasCommand(cmd) {
  const res = spawnSync(cmd, ["--version"], { stdio: "ignore" });
  return res.status === 0;
}

run("cargo", [
  "build",
  "--locked",
  "--profile",
  "wasm-release",
  "--target",
  "wasm32-unknown-unknown",
  "-p",
  "textcas-wasm",
]);

const rawWasm = resolve(
  targetDir,
  "wasm32-unknown-unknown",
  "wasm-release",
  "textcas_wasm.wasm"
);

const targets = ["nodejs", "web", "bundler"];
for (const target of targets) {
  const outDir = resolve(crateDir, "pkg", target);
  mkdirSync(outDir, { recursive: true });
  run("wasm-bindgen", [
    "--target",
    target,
    "--out-dir",
    outDir,
    "--out-name",
    "textcas_wasm",
    rawWasm,
  ]);
  const outWasm = resolve(outDir, "textcas_wasm_bg.wasm");
  if (hasCommand("wasm-opt")) {
    run("wasm-opt", ["-Oz", outWasm, "-o", outWasm]);
  }
}

const nodeWasm = resolve(crateDir, "pkg", "nodejs", "textcas_wasm_bg.wasm");
const bytes = readFileSync(nodeWasm);
const gz = gzipSync(bytes, { level: 9 });
console.log(
  `Built textcas-wasm (${targets.join(", ")}): raw=${(bytes.length / 1024).toFixed(1)} KiB, gzip=${(gz.length / 1024).toFixed(1)} KiB`
);
