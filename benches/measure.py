"""Run each case in a fresh process. Save raw samples and summary rows."""
import hashlib
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

from samples import ROOT, SIZES, SOURCES, sample

BASE = ROOT / "benches"
OUT = BASE / "target" / "results"
BIN = BASE / "target" / "release" / "textcas-bench"
FROZEN_DIR = Path(os.environ["BENCH_SAMPLES_DIR"]) if os.environ.get("BENCH_SAMPLES_DIR") else None


def measure(*args):
    with tempfile.NamedTemporaryFile() as rss:
        proc = subprocess.run(["/usr/bin/time", "-f", "%M", "-o", rss.name, *args],
                              check=True, text=True, stdout=subprocess.PIPE, cwd=BASE)
        record = json.loads(proc.stdout.splitlines()[-1])
        record["rss"] = int(rss.read()) / 1024
        return record


def save(group, data):
    with (OUT / f"{group}.jsonl").open("a") as f:
        print(json.dumps(data), file=f)


def core():
    for kind in SOURCES:
        for size in SIZES:
            path = OUT / f"{kind}-{size}"
            if FROZEN_DIR is not None:
                a = (FROZEN_DIR / f"{kind}-{size}").read_bytes()
                b = (FROZEN_DIR / f"{kind}-{size}.edit").read_bytes()
            else:
                a, b = sample(kind, size)
            path.write_bytes(a)
            Path(f"{path}.edit").write_bytes(b)
            for shape in ("flat", "tree"):
                print("core", path.name, shape, flush=True)
                row = measure(BIN, "core", path, shape)
                folder = BASE / "target" / "criterion" / f"{path.name}-{shape}"
                for metric in ("first", "edit", "plan", "execute", "diff", "raw", "zstd"):
                    s = json.loads((folder / metric / "new/sample.json").read_text())
                    row[metric + "_ns"] = [t / i for t, i in zip(s["times"], s["iters"])]
                save("core", dict(kind=kind, size=size, shape=shape, **row))
            if size in (100_000, 1_000_000):
                expected = None
                for lang, command in [("Rust", [BIN, "cross", path, "flat"]),
                                      ("Go", [BASE / "target/cross-go", path]),
                                      ("WASM", ["node", "cross.cjs", path])]:
                    print("cross", path.name, lang, flush=True)
                    result = measure(*command)
                    assert result["hash"] == hashlib.sha256(b).hexdigest()
                    info = result["entries"], result["loaded"]
                    if expected is None:
                        expected = info
                    assert info == expected, (lang, info, expected)
                    save("cross", dict(kind=kind, size=size, lang=lang, **result))


def storage():
    for group in ("storage", "gc"):
        (OUT / f"{group}.jsonl").write_text("")
    for backend in ("fs", "sqlite", "pg"):
        for mode in ("history", "mixed", "race"):
            print(backend, mode, flush=True)
            row = measure(BIN, mode, backend)
            save("storage", dict(backend=backend, mode=mode, **row))
    for percent in ("10", "50", "90"):
        print("pg gc", percent, flush=True)
        subprocess.run([BIN, "seed", "pg", percent], check=True)
        row = measure(BIN, "sweep", "pg", percent)
        subprocess.run([BIN, "verify", "pg", percent], check=True)
        save("gc", row)


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    if sys.argv[1] == "core":
        for group in ("core", "cross"):
            (OUT / f"{group}.jsonl").write_text("")
        core()
    elif sys.argv[1] == "storage":
        storage()
    else:
        raise SystemExit("expected core or storage")
