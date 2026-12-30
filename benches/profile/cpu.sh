#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../target/profiles"
for op in open draft diff save; do
    echo "$op"
    CPUPROFILE="$PWD/$op.prof" CPUPROFILE_FREQUENCY=500 LD_PRELOAD="${PROFILER_LIB:-libprofiler.so.0}" \
        ./native ../frozen/rust-1000000 zstd "$op" 120 > "$op.timing"
    go tool pprof -top -nodecount=30 ./native "$op.prof" > "$op.cpu.txt"
    go tool pprof -top -cum -nodecount=50 ./native "$op.prof" > "$op.cum.txt"
done
