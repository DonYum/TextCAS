#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
out=$PWD/target/profiles
mkdir -p "$out"
cargo build --locked --release --manifest-path Cargo.toml
deps=target/release/deps
args=()
for name in textcas_core textcas_store tokio; do
    files=("$deps"/lib"$name"-*.rlib)
    [[ ${#files[@]} -eq 1 ]] || { echo "Use a clean benches/target for unambiguous rlibs" >&2; exit 1; }
    args+=(--extern "$name=${files[0]}")
done
rustc --edition=2021 -C opt-level=3 -C debuginfo=1 -L "dependency=$deps" "${args[@]}" profile/native.rs -o "$out/native"
cd "$out"
sample=../frozen/rust-1000000
for op in idle open draft diff save; do
    echo "$op"
    if [[ $op != idle ]]; then
        valgrind --tool=callgrind --collect-atstart=no --toggle-collect=measured_operation \
            --callgrind-out-file="$op.cg" ./native "$sample" zstd "$op" 1 2>"$op.cg.log"
        callgrind_annotate --inclusive=no --auto=no --threshold=96 "$op.cg" > "$op.self"
        callgrind_annotate --inclusive=yes --tree=none --auto=no "$op.cg" > "$op.incl"
    fi
    for mode in heap copy; do
        valgrind --tool=dhat --mode="$mode" --num-callers=30 --dhat-out-file="$op.$mode" \
            ./native "$sample" zstd "$op" 1 2>"$op.$mode.log"
    done
done
# Run without instrumentation to measure wall time. Overwrite prior runs.
for codec in raw zstd; do
    for op in open draft diff save; do
        : > "$op-$codec.wall"
    done
done
for round in 1 2 3; do
    for codec in raw zstd; do
        for op in open draft diff save; do
            ./native ../frozen/rust-10000000 "$codec" "$op" 5 >> "$op-$codec.wall"
        done
    done
done
