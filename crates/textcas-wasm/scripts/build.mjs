import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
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

const targetConfigs = [
  {
    target: "nodejs",
    pkg: {
      name: "@textcas/wasm-nodejs",
      version: "0.1.0",
      type: "commonjs",
      main: "textcas_wasm.js",
      types: "textcas_wasm.d.ts",
    },
  },
  {
    target: "web",
    pkg: {
      name: "@textcas/wasm-web",
      version: "0.1.0",
      type: "module",
      module: "textcas_wasm.js",
      types: "textcas_wasm.d.ts",
    },
  },
  {
    target: "bundler",
    pkg: {
      name: "@textcas/wasm-bundler",
      version: "0.1.0",
      type: "module",
      module: "textcas_wasm.js",
      types: "textcas_wasm.d.ts",
    },
  },
];

for (const { target, pkg } of targetConfigs) {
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
  writeFileSync(
    resolve(outDir, "package.json"),
    JSON.stringify(pkg, null, 2) + "\n",
    "utf8"
  );
  const outWasm = resolve(outDir, "textcas_wasm_bg.wasm");
  if (hasCommand("wasm-opt")) {
    run("wasm-opt", ["-Oz", outWasm, "-o", outWasm]);
  }
}

const nodeWasm = resolve(crateDir, "pkg", "nodejs", "textcas_wasm_bg.wasm");
const bytes = readFileSync(nodeWasm);
const gz = gzipSync(bytes, { level: 9 });
console.log(
  `Built textcas-wasm (${targetConfigs.map((c) => c.target).join(", ")}): raw=${(bytes.length / 1024).toFixed(1)} KiB, gzip=${(gz.length / 1024).toFixed(1)} KiB`
);
