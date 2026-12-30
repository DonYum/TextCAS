"""Compare release binaries in alternating order on byte-identical inputs."""
import argparse
import hashlib
import json
from pathlib import Path

from measure import BASE, measure

TARGET = BASE / "target"
SAMPLES = TARGET / "frozen"


def cases(group):
    for kind in ("rust", "spec"):
        for size in (10000, 100000, 1000000, 10000000):
            path = SAMPLES / f"{kind}-{size}"
            if group == "cross":
                if size in (100000, 1000000):
                    yield ("cross", path, "flat")
                continue
            for db in ("memory", "sqlite", "pg", "fs"):
                for shape in ("flat", "tree"):
                    for codec in ("raw", "zstd"):
                        for edit in ("local", "edit"):
                            if group == "flat":
                                if (kind, size, edit, shape, codec) != (
                                        "spec", 10000000, "edit", "flat", "zstd"):
                                    continue
                                if db not in ("pg", "sqlite"):
                                    continue
                            elif group == "focus":
                                if kind != "rust" or size != 10000000 or edit != "edit":
                                    continue
                                if shape != "tree" or codec != "zstd":
                                    continue
                            elif group == "matrix":
                                # Cross the axes without a full Cartesian product.
                                if (shape == "tree") != (kind == "rust"):
                                    continue
                                if (codec == "zstd") != (edit == "edit"):
                                    continue
                            yield ("ops", db, path, edit, shape, codec)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("group", choices=("matrix", "focus", "flat", "full", "cross"))
    parser.add_argument("binaries", type=Path, nargs="+")
    parser.add_argument("--rounds", type=int, default=2)
    parser.add_argument("--iterations", type=int, default=3)
    args = parser.parse_args()
    if args.iterations < 1 or args.rounds < 1:
        parser.error("rounds and iterations must be positive")
    for line in (BASE / "frozen.sha256").read_text().splitlines():
        digest, name = line.split()
        if hashlib.sha256((SAMPLES / name).read_bytes()).hexdigest() != digest:
            raise ValueError(name)
    for r in range(args.rounds):
        for case in cases(args.group):
            commands = [(p.name, [p.resolve(), *case]) for p in args.binaries]
            if case[0] == "cross":
                path = case[1]
                commands.extend([("Go", [TARGET / "cross-go", path]),
                                 ("WASM", ["node", "cross.cjs", path])])
                expected = hashlib.sha256(Path(f"{path}.edit").read_bytes()).hexdigest()
                counts = None
            for name, cmd in commands[::1 if r % 2 == 0 else -1]:
                if case[0] == "ops":
                    row = measure(*cmd, str(args.iterations))
                else:
                    row = measure(*cmd)
                    assert row["hash"] == expected
                    pair = row["entries"], row["loaded"]
                    assert counts is None or counts == pair
                    counts = pair
                print(json.dumps(dict(round=r, binary=name,
                                      case=[Path(p).name for p in case], **row)), flush=True)


if __name__ == "__main__":
    main()
