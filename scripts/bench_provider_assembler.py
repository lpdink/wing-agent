"""Measure OpenAI JSON/SSE decoding and ResponseAssembler collection."""

from __future__ import annotations

import argparse
import json
import resource
import statistics
import sys
import time
import tracemalloc
from collections.abc import Callable

from wing.provider.assembler import ResponseAssembler
from wing.provider.events import (
    BlockFinished,
    BlockStarted,
    GenerationFinished,
    TextDelta,
    ToolArgumentsDelta,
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
    p95_index = min(len(durations) - 1, int(len(durations) * 0.95))
    return {
        "label": label,
        "p50_ms": durations[len(durations) // 2],
        "p95_ms": durations[p95_index],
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
        event = TextDelta(index=0, text=content, kind="text")
        assert event.text is content
        assembler.consume([BlockStarted(index=0, kind="text"), event])
    assembler.consume([GenerationFinished(stop_reason="stop")])
    assembler.finish(include_usage=False, include_flat=False)


def long_tool_stream(fragments: int, fragment_size: int) -> None:
    assembler = ResponseAssembler(model="bench")
    assembler.consume(
        [BlockStarted(index=0, kind="tool_use", tool_id="bench", tool_name="Bash")]
    )
    fragment = "x" * fragment_size
    for _ in range(fragments):
        raw = json.dumps({"choices": [{"delta": {"content": fragment}}]})
        chunk = parse_json_event(SSEEvent(data=raw))
        assert chunk is not None
        value = chunk["choices"][0]["delta"]["content"]
        assembler.consume([ToolArgumentsDelta(index=0, arguments=value)])
    assembler.consume([BlockFinished(index=0), GenerationFinished("tool_calls")])
    assembler.finish(include_usage=False, include_flat=False)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repeats", type=int, default=5)
    args = parser.parse_args()
    results = [
        measure("json_sse_10000_frames", lambda: text_stream(10_000), args.repeats),
        measure("json_sse_100000_frames", lambda: text_stream(100_000), args.repeats),
        measure(
            "json_sse_10000_tool_fragments_4k",
            lambda: long_tool_stream(10_000, 4096),
            args.repeats,
        ),
    ]
    print(json.dumps(results, ensure_ascii=False, indent=2))
    print(f"duration_mean_ms={statistics.mean(item['p50_ms'] for item in results):.3f}")


if __name__ == "__main__":
    main()
