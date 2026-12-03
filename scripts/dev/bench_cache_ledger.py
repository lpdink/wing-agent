#!/usr/bin/env python
"""scripts/dev/bench_cache_ledger.py — 缓存账本读 / 写路径的微基准（跨版本可比）。

用临时 `wing.db` 测量随会话增长的调用记录、报告读取与落盘大小。
尺寸取关闭连接后的主文件字节数，跨版本比较使用相同参数和尺寸口径。

    uv run python scripts/dev/bench_cache_ledger.py                 # 典型 40 轮会话
    uv run python scripts/dev/bench_cache_ledger.py --calls 200 --per-round 2   # 环形上界形态

造数模型（一次调用一段前缀）：`system:base` + `system:wire` + 每个工具一段 + 每轮 2 条
`history:` 段（提问 / 回答）。第 k 轮的调用因此有 `2 + 工具数 + 2k` 段——和真实会话一样，
**越靠后的调用包含越多段**。

量的两件事：
  - ``report``：`GET /api/session/cache` / `wing cache` 的读路径（读整本账本 + 投影）；
  - ``record``：每次 LLM 调用之后的记账（`ContextManager.observe_cache_call`）。
"""

from __future__ import annotations

import argparse
import statistics
import tempfile
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

from wing.context import CacheLedger
from wing.db import Database
from wing.schema import CachePart

TOOLS = (
    "Bash",
    "Read",
    "Write",
    "Edit",
    "Glob",
    "Grep",
    "AskUserQuestion",
    "TodoWrite",
)


def segments_for(round_index: int, per_round: int) -> list[CachePart]:
    """第 round_index 轮调用的前缀（段数随轮次线性增长）。"""
    parts = [
        CachePart.text("system:base", "SYS-PROMPT " * 40),
        CachePart.text("system:wire", '{"system":"SYS-PROMPT"}'),
    ]
    parts += [
        CachePart.text(f"tools:{name}", f"{name} tool declaration") for name in TOOLS
    ]
    for past in range(round_index + 1):
        for slot in range(per_round):
            parts.append(
                CachePart.text(
                    f"history:r{past:03d}-{slot}:user",
                    f"message body {past}-{slot}",
                )
            )
    return parts


def measure(
    call: Callable[[], Any], *, rounds: int, warmup: int = 3
) -> dict[str, float]:
    for _ in range(warmup):
        call()
    samples: list[float] = []
    for _ in range(rounds):
        started = time.perf_counter()
        call()
        samples.append((time.perf_counter() - started) * 1000)
    samples.sort()
    return {
        "p50": round(statistics.median(samples), 3),
        "p95": round(samples[min(len(samples) - 1, int(len(samples) * 0.95))], 3),
        "mean": round(statistics.fmean(samples), 3),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--calls", type=int, default=40, help="预填多少次逐轮增长的调用"
    )
    parser.add_argument(
        "--per-round", type=int, default=2, help="每轮长几条 history 段"
    )
    parser.add_argument("--rounds", type=int, default=50, help="每个测量点跑多少轮")
    args = parser.parse_args()

    with tempfile.TemporaryDirectory(prefix="wing-bench-ledger-") as directory:
        path = Path(directory) / "wing.db"
        database = Database(path)
        try:
            run_benchmark(CacheLedger("bench", database), args)
        finally:
            database.close()
        print(f"wing.db 字节（关闭连接后）: {path.stat().st_size}")


def run_benchmark(ledger: CacheLedger, args: argparse.Namespace) -> None:
    record_samples: list[float] = []
    for index in range(args.calls):
        parts = segments_for(index, args.per_round)
        started = time.perf_counter()
        ledger.record(
            parts,
            purpose="main",
            model="bench-model",
            provider="bench",
            prompt=1000 + index * 500,
            cached=max(0, 1000 + (index - 1) * 500),
        )
        record_samples.append((time.perf_counter() - started) * 1000)

    report_20 = measure(lambda: ledger.report(limit=20), rounds=args.rounds)
    report_all = measure(lambda: ledger.report(limit=200), rounds=args.rounds)
    rewrite = measure(
        lambda: ledger.record(
            segments_for(args.calls, args.per_round),
            purpose="main",
            model="bench-model",
            provider="bench",
            prompt=10_000,
            cached=9_000,
        ),
        rounds=args.rounds,
    )

    print(f"calls={args.calls} per_round={args.per_round} rounds={args.rounds}")
    print(f"record (bulk, 首次建账): p50={statistics.median(record_samples):.3f} ms")
    print(f"record (稳态, 再记一条): {rewrite}")
    print(f"report limit=20:  {report_20}")
    print(f"report limit=200: {report_all}")


if __name__ == "__main__":
    main()
