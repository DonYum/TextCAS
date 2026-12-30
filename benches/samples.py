"""Build two byte-exact UTF-8 corpora from the checkout, outside timed regions."""
import argparse
import hashlib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SIZES = (10_000, 100_000, 1_000_000, 10_000_000)
SOURCES = ("spec", "rust")


def sample(kind, size, edit_bytes=None, source=ROOT):
    if kind == "spec":
        paths = [source / "spec/README.md", source / "README.md"]
    elif kind == "rust":
        paths = sorted((source / "crates/textcas-core/src").glob("*.rs"))
    else:
        raise ValueError(f"unknown sample kind: {kind}")
    # Pack consecutive nonempty lines in ~8 KiB numbered paragraphs. The
    # number distinguishes repeated pages when the corpus wraps around.
    lines = [line for path in paths
             for line in path.read_bytes().splitlines() if line.strip()]
    buf = bytearray()
    idx = page = 0
    while len(buf) < size:
        start = len(buf)
        label = "## Section" if kind == "spec" else "// Module"
        buf.extend(f"{label} {page:06}\n".encode())
        while len(buf) - start < 8192:
            buf.extend(lines[idx % len(lines)] + b"\n")
            idx += 1
        buf.extend(b"\n")
        page += 1
    original = bytes(buf[:size]).decode("utf8", "ignore").encode().ljust(size)
    return original, edit(original, size // 100 if edit_bytes is None else edit_bytes)


def edit(original, count):
    """Change exactly count printable non-space ASCII bytes from the midpoint."""
    size = len(original)
    changed = bytearray(original)
    left = count
    for i in range(size // 2, size):
        if 32 < changed[i] < 127:
            changed[i] = 120 if changed[i] != 120 else 121
            left -= 1
            if not left:
                break
    if left:
        raise ValueError(f"not enough editable bytes for {count} changes")
    return bytes(changed)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Freeze both edit workloads with SHA-256 hashes")
    parser.add_argument("directory", type=Path)
    parser.add_argument("--source", type=Path, default=ROOT, help="checkout to sample")
    args = parser.parse_args()
    args.directory.mkdir(parents=True, exist_ok=True)
    for kind in SOURCES:
        for size in SIZES:
            original, changed = sample(kind, size, source=args.source)
            for suffix, data in [("", original), (".edit", changed), (".local", edit(original, 100))]:
                name = f"{kind}-{size}{suffix}"
                (args.directory / name).write_bytes(data)
                print(hashlib.sha256(data).hexdigest(), name)
