"""Print operation and process statistics for compare.py JSON lines."""
import collections
import json
import math
import statistics
import sys


def distribution(values):
    ordered = sorted(values)
    return [statistics.median(ordered)] + [
        ordered[math.ceil(p * len(ordered)) - 1] for p in (.95, .99)
    ]


def series(row):
    if row["case"][0] == "cross":
        yield "chunk", row["chunk"]
        yield "diff", row["diff"]
    else:
        first, *iterations = row["times"]
        yield "initial", [first[0]]
        yield "v2", [iterations[0][0]]
        for i, name in enumerate(("save", "open", "diff", "draft")):
            yield name, [it[i] for it in iterations]


def summarize(rows):
    groups = collections.defaultdict(list)
    peak = collections.defaultdict(float)
    for row in rows:
        case = " ".join(row["case"][1:])
        key = case, row["binary"]
        peak[key] = max(peak[key], row["rss"])
        for name, values in series(row):
            groups[key, name].extend(values)
    print("case,binary,op,n,p50_ms,p95_ms,p99_ms,ops_s,process_peak_mib")
    for (key, name), values in sorted(groups.items()):
        stats = [f"{v / 1e6:.4f}" for v in distribution(values)]
        print(*key, name, len(values), *stats, f"{1e9 / statistics.mean(values):.2f}",
              f"{peak[key]:.2f}", sep=",")


if __name__ == "__main__":
    summarize(json.loads(line) for line in sys.stdin if line.startswith("{"))
