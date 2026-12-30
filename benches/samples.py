"""Build two byte-exact UTF-8 corpora from the checkout, outside timed regions."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SIZES = (10_000, 100_000, 1_000_000, 10_000_000)
SOURCES = {"spec": [ROOT / "spec/README.md", ROOT / "README.md"],
           "rust": sorted((ROOT / "crates/textcas-core/src").glob("*.rs"))}


def sample(kind, size):
    # Pack consecutive nonempty lines in ~8 KiB numbered paragraphs. The
    # number distinguishes repeated pages when the corpus wraps around.
    lines = [line for path in SOURCES[kind]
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
    changed = bytearray(original)
    left = size // 100
    for i in range(size // 2, size):
        if 32 < changed[i] < 127:
            changed[i] = 120 if changed[i] != 120 else 121
            left -= 1
            if not left:
                break
    assert not left and len(original) == len(changed) == size
    return original, changed
