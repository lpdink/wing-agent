"""Measure OpenAI JSON/SSE decoding and ResponseAssembler collection."""

from __future__ import annotations

import argparse
import json
import resource
import statistics
import subprocess
import sys
import time
import tracemalloc
from collections.abc import Callable

from wing.provider.assembler import ResponseAssembler
from wing.provider.openai.provider import OpenAICompatProvider
from wing.provider.events import (
    BlockFinished,
    GenerationFinished,
    TextDelta,
)
from wing.provider.transport import SSEEvent, parse_json_event


def peak_rss_bytes() -> int:
    value = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    return value if sys.platform == "darwin" else value * 1024


def measure(
    label: str, operation: Callable[[], None], repeats: int
) -> dict[str, object]:
    durations: list[float] = []
    peak_allocations: list[int] = []
    for _ in range(repeats):
        tracemalloc.start()
        started = time.perf_counter()
        operation()
        durations.append((time.perf_counter() - started) * 1000)
        _, peak = tracemalloc.get_traced_memory()
        peak_allocations.append(peak)
        tracemalloc.stop()
    durations.sort()
    p95 = (
        statistics.quantiles(durations, n=20, method="inclusive")[18]
        if len(durations) > 1
        else durations[0]
    )
    return {
        "label": label,
        "p50_ms": statistics.median(durations),
        "p95_ms": p95,
        "tracemalloc_peak_bytes": max(peak_allocations),
        "rss_peak_bytes": peak_rss_bytes(),
    }


def text_stream(frames: int) -> None:
    assembler = ResponseAssembler(model="bench")
    for _ in range(frames):
        raw = json.dumps({"choices": [{"delta": {"content": "x"}}]})
        chunk = parse_json_event(SSEEvent(data=raw))
        assert chunk is not None
        content = chunk["choices"][0]["delta"]["content"]
        events = OpenAICompatProvider._stream_events(
            {"delta": {"content": content}}, None, content
        )
        event = next(item for item in events if isinstance(item, TextDelta))
        assert event.text is content
        assembler.consume(events)
    assembler.consume([GenerationFinished(stop_reason="stop")])
    assembler.finish(include_usage=False, include_flat=False)


def long_tool_stream(fragments: int, fragment_size: int) -> None:
    assembler = ResponseAssembler(model="bench")
    prefix = '{"command":"'
    suffix = '"}'
    argument = (
        prefix + "x" * (fragments * fragment_size - len(prefix) - len(suffix)) + suffix
    )
    for index in range(fragments):
        start = index * fragment_size
        piece = argument[start : start + fragment_size]
        choice = {
            "delta": {
                "tool_calls": [
                    {
                        "index": 0,
                        "id": "bench" if index == 0 else "",
                        "function": {
                            "name": "Bash" if index == 0 else "",
                            "arguments": piece,
                        },
                    }
                ]
            }
        }
        assembler.consume(OpenAICompatProvider._stream_events(choice, None, None))
    assembler.consume(
        [
            BlockFinished(2),
            GenerationFinished("tool_calls"),
        ]
    )
    assembler.finish(include_usage=False, include_flat=False)


def _cases() -> dict[str, tuple[str, Callable[[], None]]]:
    return {
        "json_sse_10000_frames": ("json_sse_10000_frames", lambda: text_stream(10_000)),
        "json_sse_100000_frames": (
            "json_sse_100000_frames",
            lambda: text_stream(100_000),
        ),
        "json_sse_10000_tool_fragments_4k": (
            "json_sse_10000_tool_fragments_4k",
            lambda: long_tool_stream(10_000, 4096),
        ),
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repeats", type=int, default=10)
    parser.add_argument("--case", choices=tuple(_cases()))
    args = parser.parse_args()
    cases = _cases()
    if args.case:
        label, operation = cases[args.case]
        print(json.dumps(measure(label, operation, args.repeats)))
        return

    results = []
    for case in cases:
        samples = []
        for _ in range(args.repeats):
            completed = subprocess.run(
                [sys.executable, __file__, "--case", case, "--repeats", "1"],
                check=True,
                capture_output=True,
                text=True,
            )
            samples.append(json.loads(completed.stdout))
        durations = [sample["p50_ms"] for sample in samples]
        results.append(
            {
                "label": samples[0]["label"],
                "p50_ms": statistics.median(durations),
                "p95_ms": statistics.quantiles(durations, n=20, method="inclusive")[18],
                "tracemalloc_peak_bytes": max(
                    sample["tracemalloc_peak_bytes"] for sample in samples
                ),
                "rss_peak_bytes": max(sample["rss_peak_bytes"] for sample in samples),
            }
        )
    print(json.dumps(results, ensure_ascii=False, indent=2))
    print(f"duration_mean_ms={statistics.mean(item['p50_ms'] for item in results):.3f}")


if __name__ == "__main__":
    main()
