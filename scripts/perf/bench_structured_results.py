"""Measure structured-result encoding, validation, allocation, and failures."""

from __future__ import annotations

import argparse
import json
import statistics
import time
import tracemalloc
from collections.abc import Callable
from typing import Any

from wing.schema.structured import (
    STRUCTURED_CONTENT_MAX_BYTES,
    canonical_structured_bytes,
    validate_structured_content,
)

_SCHEMA = {
    "type": "object",
    "properties": {
        "entries": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "size": {"type": "integer"},
                    "digest": {"type": "string"},
                },
                "required": ["name", "size", "digest"],
                "additionalProperties": False,
            },
        }
    },
    "required": ["entries"],
    "additionalProperties": False,
}


def _payload(target: int) -> dict[str, Any]:
    count = max(1, target // 125)
    entries = [
        {
            "name": f"file-{index:04d}.txt",
            "size": index * 3 + 1,
            "digest": f"{index:064x}",
        }
        for index in range(count)
    ]
    while len(canonical_structured_bytes({"entries": entries})) < target:
        start = len(entries)
        entries.append(
            {
                "name": f"file-{start:04d}.txt",
                "size": start * 3 + 1,
                "digest": f"{start:064x}",
            }
        )
    return {"entries": entries}


def _percentile(values: list[float], percentile: float) -> float:
    ordered = sorted(values)
    index = min(len(ordered) - 1, int((len(ordered) - 1) * percentile))
    return ordered[index]


def _measure_latency(fn: Callable[[], Any], iterations: int) -> list[float]:
    times: list[float] = []
    for _ in range(iterations):
        started = time.perf_counter_ns()
        fn()
        times.append((time.perf_counter_ns() - started) / 1_000)
    return times


def _measure_peak(fn: Callable[[], Any], iterations: int) -> list[int]:
    peaks: list[int] = []
    for _ in range(iterations):
        tracemalloc.start()
        fn()
        _, peak = tracemalloc.get_traced_memory()
        tracemalloc.stop()
        peaks.append(peak)
    return peaks


def _report(label: str, times: list[float], peaks: list[int]) -> None:
    print(
        f"{label}: latency_us p50={_percentile(times, 0.50):.1f} "
        f"p95={_percentile(times, 0.95):.1f} mean={statistics.mean(times):.1f} "
        f"stdev={statistics.stdev(times) if len(times) > 1 else 0:.1f}; "
        f"peak_bytes p50={_percentile(peaks, 0.50):.0f} "
        f"p95={_percentile(peaks, 0.95):.0f}"
    )


def _text_baseline(value: dict[str, Any]) -> str:
    return json.dumps(value, ensure_ascii=True, separators=(",", ":"))


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--iterations", type=int, default=5_000)
    args = parser.parse_args()
    if args.iterations < 1:
        raise SystemExit("--iterations must be positive")

    for label, target in (
        ("1KiB", 1_024),
        ("64KiB", 64 * 1_024),
        ("256KiB", 256 * 1_024 - 8_192),
    ):
        value = _payload(target)
        encoded = canonical_structured_bytes(value)
        print(
            f"{label}: payload_bytes={len(encoded)} budget={STRUCTURED_CONTENT_MAX_BYTES}"
        )
        for mode, operation in (
            ("text", lambda value=value: _text_baseline(value)),
            (
                "structured",
                lambda value=value: validate_structured_content(value, _SCHEMA),
            ),
        ):
            times = _measure_latency(operation, args.iterations)
            peaks = _measure_peak(operation, args.iterations)
            _report(f"{label} {mode}", times, peaks)

    failures = {
        "root_array": lambda: validate_structured_content([]),
        "missing_required": lambda: validate_structured_content({}, _SCHEMA),
        "over_budget": lambda: validate_structured_content(
            {"payload": "x" * STRUCTURED_CONTENT_MAX_BYTES}
        ),
    }
    for label, operation in failures.items():
        checked = lambda operation=operation: _expect_failure(operation)
        times = _measure_latency(checked, args.iterations)
        peaks = _measure_peak(checked, args.iterations)
        _report(f"failure {label}", times, peaks)


def _expect_failure(operation: Callable[[], Any]) -> None:
    try:
        operation()
    except ValueError:
        return
    raise AssertionError("benchmark failure case unexpectedly succeeded")


if __name__ == "__main__":
    main()
