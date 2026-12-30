"""Compare frozen-input native and Go drivers. See docs/benchmarks.md."""
import json
import math
import os
import statistics
import subprocess
import sys
from pathlib import Path

out = Path(sys.argv[1]).resolve()
os.environ["GOMAXPROCS"] = "4"
cases = [
    ("draft", "before", "draft", "zstd", "rust-1000000", 20),
    ("go", "go-old", "go-new", "", "rust-1000000", 100),
    ("draft", "before", "draft", "raw", "spec-1000000", 20),
    ("draft", "before", "draft", "zstd", "rust-10000000", 5),
    ("save", "before", "draft", "raw", "rust-1000000", 10),
    ("go", "go-old", "go-new", "", "spec-100000", 100),
]


def percentile(values, q):
    return sorted(values)[math.ceil(len(values)*q/100)-1]


def compare(op, a, b, codec, sample, count):
    times = {a: [], b: []}
    rss = {a: [], b: []}
    cpu = {a: [], b: []}
    alloc = {a: [], b: []}
    gains = []
    for i in range(6):
        for binary in ((a, b) if i % 2 == 0 else (b, a)):
            cmd = [out / binary, out / "data" / sample]
            if op != 'go':
                cmd.extend([codec, op, str(count+1)])
            log = out / "time.txt"
            output = subprocess.check_output(
                ["/usr/bin/time", "-f", "%M %U %S", "-o", log, *cmd])
            peak, user, system = map(float, log.read_text().split())
            rss[binary].append(peak/1024)
            cpu[binary].append(user+system)
            row = json.loads(output)
            if op == "go":
                alloc[binary].append(row["bytes"])
                values = row["diff"]
            else:
                values = row[1:]
            assert len(values) == count
            times[binary].extend(t/1e6 for t in values)
        gains.append(100*(1-statistics.median(times[b][-count:]) /
                          statistics.median(times[a][-count:])))
    print(op, codec, sample, [round(g, 1) for g in gains], flush=True)
    for binary in (a, b):
        values = times[binary]
        print(binary, *(round(percentile(values, q), 3) for q in (50, 95, 99)),
              round(1000/statistics.mean(values), 2), round(max(rss[binary]), 2),
              round(sum(cpu[binary]), 2), int(statistics.median(alloc[binary] or [0])), flush=True)
    (out / f"{op}-{codec}-{sample}.json").write_text(json.dumps(
        dict(ms=times, rss=rss, cpu=cpu, alloc=alloc, gains=gains)))


for case in cases:
    compare(*case)
