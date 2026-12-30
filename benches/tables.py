"""Turn the raw JSONL into the Markdown tables used in docs/benchmarks.md."""
import json
from math import ceil
from statistics import median, mean

from measure import OUT


def read(group, n):
    rows = [json.loads(s) for s in (OUT / f"{group}.jsonl").read_text().splitlines()]
    if len(rows) != n:
        raise ValueError(f"incomplete data: {group}, {len(rows)}/{n}")
    return rows


def pct(values, p):
    return sorted(values)[ceil(len(values) * p / 100) - 1]


def latency(values):
    return " / ".join(f"{n / 1e6:.4f}" for n in (median(values), pct(values, 95), pct(values, 99)))


def line(*cells):
    print("| " + " | ".join(str(c) for c in cells) + " |")


def header(title, labels):
    print(f"\n### {title}\n")
    line(*labels.split())
    line(*(["---"] * len(labels.split())))


def sample(r):
    return f"{r['kind']} {r['size']//1000} KB"


def case(r):
    return sample(r) + " " + r["shape"]


core = read("core", 16)
header("分块与端到端 Diff", "样本 首次分块(ms) 编辑重分块(ms) Diff(ms) 首次MB/s RSS峰值MiB")
for r in core:
    line(case(r), latency(r["first_ns"]), latency(r["edit_ns"]), latency(r["diff_ns"]),
         f"{1000*r['size']/mean(r['first_ns']):.1f}", f"{r['rss']:.1f}")

header("两阶段 Diff 与局部编辑", "样本 计划µs 执行ms 加载块 加载B 树条目 清单B 新增块B 复用率 写放大")
for r in core:
    line(case(r), f"{median(r['plan_ns'])/1e3:.2f}", f"{median(r['execute_ns'])/1e6:.4f}",
         r["loaded"], r["read_bytes"], r["trees"], r["manifest"], r["fresh"],
         f"{100*(1-r['fresh']/r['total']):.2f}%", f"{100*r['fresh']/r['size']:.2f}×")

header("首次写入内存后端", "样本 原始B 压缩B 节省 未压缩ms zstd-ms CPU关/开ms")
for r in core:
    line(case(r), r["raw"], r["zstd"], f"{100*(1-r['zstd']/r['raw']):.1f}%",
         latency(r["raw_ns"]), latency(r["zstd_ns"]),
         f"{r['raw_cpu']/1e6:.4f} / {r['zstd_cpu']/1e6:.4f}")

header("三端同样本", "样本 实现 分块ms Diff-ms 分块MB/s Diff次/s RSS峰值MiB 条目 加载块")
for r in read("cross", 12):
    line(sample(r), r["lang"], latency(r["chunk"]), latency(r["diff"]),
         f"{1000*r['size']/mean(r['chunk']):.1f}", f"{1e9/mean(r['diff']):.1f}",
         f"{r['rss']:.1f}", r["entries"], r["loaded"])

storage = read("storage", 9)
header("单文档连续写入", "后端 回读版本 总秒 版本/s 写入ms 唯一块 块体B RSS峰值MiB")
for r in storage:
    if r["mode"] == "history":
        line(r["backend"], r["verified"], f"{r['elapsed']:.3f}", f"{len(r['times'])/r['elapsed']:.1f}",
             latency(r["times"]), r["stats"]["unique_chunks"], r["stats"]["stored_bytes"], f"{r['rss']:.1f}")

header("16 个任务并发读写", "后端 模式 读/成功/冲突 操作/s 成功写/s 读取ms 成功写ms 冲突ms 并发GC-ms 回读版本 RSS峰值MiB")
for r in storage:
    if r["mode"] == "history":
        continue
    counts = [len(r[k]) for k in ("reads", "writes", "conflicts")]
    line(r["backend"], r["mode"], "/".join(map(str, counts)),
         f"{sum(counts)/r['elapsed']:.1f}", f"{counts[1]/r['elapsed']:.1f}",
         latency(r["reads"]), latency(r["writes"]), latency(r["conflicts"]),
         latency(r["gc"]) if r["gc"] else "—", r["verified"], f"{r['rss']:.1f}")

header("PostgreSQL 17 每组 110,000 块", "孤儿比例 扫描清单 保留块 回收块 回收B 耗时ms 扫描块/s RSS峰值MiB")
for r in read("gc", 3):
    g = r["report"]
    line(f"{r['percent']}%", g["scanned_manifests"], g["reachable_chunks"],
         g["reclaimed_chunks"], g["reclaimed_bytes"], f"{r['ns']/1e6:.2f}",
         f"{110000e9/r['ns']:.0f}", f"{r['rss']:.1f}")
