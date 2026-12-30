"""Run each case in a fresh process. Save raw samples and summary rows."""
import argparse
import hashlib
import json
import os
import subprocess
import tempfile
from pathlib import Path

from samples import ROOT, SIZES, SOURCES, edit, sample

BASE = ROOT / "benches"
OUT = Path(os.environ.get("BENCH_RESULTS_DIR", BASE / "target" / "results")).resolve()
BIN = Path(os.environ.get("BENCH_BIN", BASE / "target" / "release" / "textcas-bench")).resolve()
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


def core(local=False, only=None):
    group = "local" if local else "core"
    for kind in SOURCES:
        for size in SIZES:
            name = f"{kind}-{size}"
            if only and name != only:
                continue
            path = OUT / (name + ("-local" if local else ""))
            if FROZEN_DIR is not None:
                a = (FROZEN_DIR / name).read_bytes()
                suffix = ".local" if local else ".edit"
                b = (FROZEN_DIR / (name + suffix)).read_bytes()
                if len(a) != size or b != edit(a, 100 if local else size // 100):
                    raise ValueError(f"invalid frozen input: {name}{suffix}")
            else:
                a, b = sample(kind, size, 100 if local else None)
            path.write_bytes(a)
            Path(f"{path}.edit").write_bytes(b)
            for shape in ("flat", "tree"):
                print(group, path.name, shape, flush=True)
                row = measure(BIN, "core", path, shape)
                folder = BASE / "target" / "criterion" / f"{path.name}-{shape}"
                for metric in ("first", "edit", "plan", "execute", "diff", "raw", "zstd"):
                    s = json.loads((folder / metric / "new/sample.json").read_text())
                    row[metric + "_ns"] = [t / i for t, i in zip(s["times"], s["iters"])]
                save(group, dict(kind=kind, size=size, shape=shape,
                                 original_sha256=hashlib.sha256(a).hexdigest(),
                                 edited_sha256=hashlib.sha256(b).hexdigest(), **row))
            if not local and size in (100_000, 1_000_000):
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
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("core", "local", "storage"))
    names = [f"{kind}-{size}" for kind in SOURCES for size in SIZES]
    parser.add_argument("sample", nargs="?", choices=names)
    args = parser.parse_args()
    OUT.mkdir(parents=True, exist_ok=True)
    if args.mode == "storage":
        if args.sample:
            parser.error("storage does not accept a text sample")
        storage()
    else:
        local = args.mode == "local"
        groups = ("local",) if local else ("core", "cross")
        for group in groups:
            (OUT / f"{group}.jsonl").write_text("")
        core(local, args.sample)
