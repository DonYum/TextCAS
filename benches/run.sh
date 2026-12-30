#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/benches/target"
cargo build --locked --release --manifest-path benches/Cargo.toml
(
    cd adapters/go
    CGO_ENABLED=0 go build -o ../../benches/target/cross-go ../../benches/cross.go
)
PATH="$HOME/.cargo/bin:$PATH" node crates/textcas-wasm/scripts/build.mjs
python3 benches/measure.py core
bash benches/storage.sh
python3 benches/tables.py > benches/target/results/tables.md
echo "Results: benches/target/results/tables.md"
