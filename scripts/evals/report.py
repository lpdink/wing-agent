"""Reproducible JSON and Markdown projections for evaluation runs."""

from __future__ import annotations

import statistics
from pathlib import Path
from typing import Any

from scripts.evals.schema import RunResult
from scripts.evals.verify import atomic_write_bytes, atomic_write_json


def write_json(path: Path, value: dict[str, Any]) -> str:
    return atomic_write_json(path, value)


def summarize(results: list[RunResult]) -> dict[str, Any]:
    task_ids = sorted({result.task_id for result in results})
    first_samples = {result.task_id: result for result in results if result.repeat == 1}
    pass_at_1 = sum(
        first_samples.get(task_id) is not None
        and first_samples[task_id].status == "passed"
        for task_id in task_ids
    )
    pass_at_k = sum(
        any(r.task_id == task_id and r.status == "passed" for r in results)
        for task_id in task_ids
    )
    durations = [result.wall_clock_seconds for result in results]
    return {
        "samples": len(results),
        "tasks": len(task_ids),
        "pass@1": pass_at_1 / len(task_ids) if task_ids else 0,
        "pass@k": pass_at_k / len(task_ids) if task_ids else 0,
        "wall_clock_seconds": {
            "mean": statistics.fmean(durations) if durations else 0,
            "max": max(durations, default=0),
        },
        "failure_classes": {
            category: sum(result.failure_class == category for result in results)
            for category in ("task_failure", "harness_failure", "budget_exhausted")
        },
    }


def render_markdown(results: list[RunResult], metadata: dict[str, Any]) -> str:
    summary = summarize(results)
    lines = [
        "# wing-mvs evaluation report",
        "",
        f"- suite: `{metadata['suite']}`",
        f"- commit: `{metadata['commit']}`",
        f"- model: `{metadata['model']}`",
        f"- repeats: `{metadata['repeats']}`",
        f"- pass@1: `{summary['pass@1']:.3f}`",
        f"- pass@k: `{summary['pass@k']:.3f}`",
        "",
        "| Task | Repeat | Status | Failure | Wall clock | Artifact hashes |",
        "| --- | ---: | --- | --- | ---: | --- |",
    ]
    for result in results:
        artifacts = ", ".join(
            f"{key}={value}" for key, value in result.artifacts.items()
        )
        lines.append(
            f"| {result.task_id} | {result.repeat} | {result.status} | "
            f"{result.failure_class or ''} | {result.wall_clock_seconds:.3f} | {artifacts} |"
        )
    return "\n".join(lines) + "\n"


def write_report(
    root: Path, results: list[RunResult], metadata: dict[str, Any]
) -> None:
    rows = [result.to_dict() for result in results]
    write_json(
        root / "report.json",
        {"metadata": metadata, "summary": summarize(results), "samples": rows},
    )
    atomic_write_bytes(root / "report.md", render_markdown(results, metadata).encode())
