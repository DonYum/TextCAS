#!/usr/bin/env bash
# Linux only. Run from a clean bench build directory, without a custom target.
set -euo pipefail
cd "$(dirname "$0")/../.."
unset CARGO_TARGET_DIR
mkdir -p benches/target
python3 benches/samples.py benches/target/frozen > benches/target/hashes.txt
diff benches/frozen.sha256 benches/target/hashes.txt
node crates/textcas-wasm/scripts/build.mjs
bash benches/profile/native.sh
bash benches/profile/cpu.sh
python3 benches/profile/cross.py
bash benches/profile/postgres.sh
python3 benches/profile/stats.py
