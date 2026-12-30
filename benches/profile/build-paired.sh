#!/usr/bin/env bash
# Run from the checkout under test. Arguments: frozen input revision and output directory.
set -euo pipefail
cd "$(dirname "$0")/../.."
out=$(realpath -m "$2")
mkdir -p "$out"
mkdir "$out/old"
git archive "$1" | tar -x -C "$out/old"
python3 benches/samples.py "$out/data" --source "$out/old" > "$out/hash"
sha256sum "$out/hash"
python3 - "$out" <<'PY'
from pathlib import Path
import sys
s = Path("benches/cross.go").read_text().replace("import (", 'import (\n"runtime"')
s = s[:s.index("out := map[string]any")] + """
    var start, end runtime.MemStats
    runtime.ReadMemStats(&start)
    times := measure(func(){ diff() })
    runtime.ReadMemStats(&end)
    out := map[string]any{"bytes": (end.TotalAlloc-start.TotalAlloc)/103, "diff": times}
    if err := json.NewEncoder(os.Stdout).Encode(out); err != nil { panic(err) }
}
"""
(Path(sys.argv[1]) / "go.go").write_text(s)
PY
for version in old new; do
    tree=$PWD
    binary=draft
    if [[ $version == old ]]; then
        tree="$out/old"
        binary=before
    fi
    (cd "$tree/adapters/go" && CGO_ENABLED=0 go build -o "$out/go-$version" "$out/go.go")
    deps="$out/$version-build/release/deps"
    CARGO_TARGET_DIR="$out/$version-build" cargo build --release --locked --manifest-path "$tree/benches/Cargo.toml"
    args=()
    for name in tokio textcas_core textcas_store; do
        files=("$deps"/lib"$name"-*.rlib)
        [[ ${#files[@]} -eq 1 ]]
        args+=(--extern "$name=${files[0]}")
    done
    rustc --edition=2021 -C opt-level=3 -C debuginfo=1 -L "dependency=$deps" "${args[@]}" benches/profile/native.rs -o "$out/$binary"
done
