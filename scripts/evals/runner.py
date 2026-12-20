"""Run protected wing tasks and preserve one immutable sample per repeat."""

from __future__ import annotations

import json
import shutil
import subprocess
import time
import uuid
from pathlib import Path

from scripts.evals.control import (
    CliControl,
    classify_gateway_error,
    classify_provider_error,
    cli_environment,
)
from scripts.evals.report import write_report
from scripts.evals.sandbox import (
    RunLayout,
    copy_seed,
    freeze_workspace,
    preflight,
    sandbox_prefix,
)
from scripts.evals.schema import (
    RunResult,
    TaskSpec,
    load_catalog,
    sha256_bytes,
    sha256_tree,
    task_hash,
)
from scripts.evals.verify import VerificationError, artifact_hash, verify_task


class EvalRunnerError(RuntimeError):
    """The evaluation harness could not start or settle a task."""


def repository_root() -> Path:
    return Path(__file__).resolve().parents[2]


def current_commit(root: Path) -> str:
    completed = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        check=True,
    )
    return completed.stdout.strip()


def private_bundle(root: Path) -> Path:
    return root / "evals" / "private" / "wing-mvs"


def prepare_layout(
    root: Path, task: TaskSpec, run_root: Path
) -> tuple[RunLayout, Path, Path]:
    layout = RunLayout.create(run_root)
    catalog_source = root / "evals" / "catalog" / "wing-mvs.json"
    layout.catalog.joinpath(catalog_source.name).write_bytes(
        catalog_source.read_bytes()
    )
    bundle_source = private_bundle(root)
    for source in bundle_source.iterdir():
        destination = layout.runner_private / source.name
        if source.is_file():
            destination.write_bytes(source.read_bytes())
    workspace = layout.agent_workspace / task.task_id
    copy_seed(root / "evals" / "seeds" / task.task_id, workspace)
    runtime = workspace / ".wing-runtime"
    runtime.mkdir()
    return layout, workspace, runtime


def _usage(info: dict[str, object]) -> dict[str, int | float]:
    raw = info.get("usage", {})
    if not isinstance(raw, dict):
        return {}
    return {
        str(key): value for key, value in raw.items() if isinstance(value, (int, float))
    }


def run_task(
    *,
    root: Path,
    task: TaskSpec,
    repeat: int,
    run_root: Path,
    wing: Path,
    model: str,
) -> RunResult:
    started = time.monotonic()
    layout, workspace, runtime = prepare_layout(root, task, run_root)
    backend = preflight(layout, workspace)
    environment = cli_environment(wing_home=runtime, sessions=runtime / "sessions")
    environment["WING_EVAL_SANDBOX_BACKEND"] = backend
    control = CliControl(wing, environment, sandbox_prefix(backend, layout, workspace))
    run_id = f"{task.task_id}-repeat-{repeat}-{uuid.uuid4().hex[:8]}"
    task_digest = task_hash(
        task, sha256_tree(workspace), sha256_tree(layout.runner_private)
    )
    artifact_dir = layout.artifacts / task.task_id / f"repeat-{repeat}"
    artifact_dir.mkdir(parents=True)
    status = "task_failure"
    failure_class: str | None = "task_failure"
    reason: str | None = "verifier_failed"
    usage: dict[str, int | float] = {}
    artifacts: dict[str, str] = {}
    try:
        session_id = control.run(task.prompt, model, task.tools, task.deadline_seconds)
        wait_result = control.wait(session_id, task.deadline_seconds)
        wait_stdout = artifact_dir / "cli.wait.stdout"
        wait_stderr = artifact_dir / "cli.wait.stderr"
        wait_stdout.write_text(wait_result.stdout)
        wait_stderr.write_text(wait_result.stderr)
        artifacts["cli_wait_stdout"] = artifact_hash(wait_stdout)
        artifacts["cli_wait_stderr"] = artifact_hash(wait_stderr)
        history = runtime / "sessions" / session_id / "history.jsonl"
        if history.is_file():
            stored_history = artifact_dir / "history.jsonl"
            shutil.copy2(history, stored_history)
            artifacts["history"] = artifact_hash(stored_history)
        if wait_result.returncode != 0:
            if "500" in wait_result.stderr or "provider" in wait_result.stderr.lower():
                failure_class, reason = classify_provider_error(500)
            else:
                failure_class, reason = classify_gateway_error(wait_result.stderr)
        else:
            info = control.info(session_id)
            usage = _usage(info)
            freeze_workspace(workspace)
            verifier_result, verifier_hash = verify_task(
                verifier=layout.runner_private / "verifier.py",
                private_root=layout.runner_private,
                workspace=workspace,
                task_id=task.task_id,
                run_id=run_id,
                artifact_path=artifact_dir / "verifier.result.json",
                timeout=task.deadline_seconds,
            )
            artifacts["verifier_result"] = verifier_hash
            if verifier_result.get("passed") is True:
                status, failure_class, reason = "passed", None, None
            else:
                status, failure_class, reason = (
                    "task_failure",
                    "task_failure",
                    "verifier_failed",
                )
    except TimeoutError:
        status, failure_class, reason = (
            "budget_exhausted",
            "budget_exhausted",
            "deadline",
        )
    except VerificationError as exc:
        status, failure_class, reason = "harness_failure", "harness_failure", str(exc)
    except (OSError, RuntimeError) as exc:
        status, failure_class, reason = "harness_failure", "harness_failure", str(exc)
    elapsed = time.monotonic() - started
    result = RunResult(
        task_id=task.task_id,
        repeat=repeat,
        task_hash=task_digest,
        seed_hash=task.seed_hash,
        private_bundle_hash=task.bundle_hash,
        commit=current_commit(root),
        model=model,
        model_hash=sha256_bytes(model.encode()),
        tools=task.tools,
        tools_hash=sha256_bytes(json.dumps(task.tools).encode()),
        prompt_hash=sha256_bytes(task.prompt.encode()),
        status=status,
        failure_class=failure_class,
        reason=reason,
        usage=usage,
        artifacts=artifacts,
        wall_clock_seconds=elapsed,
    )
    (artifact_dir / "run.json").write_text(
        json.dumps(result.to_dict(), indent=2, sort_keys=True) + "\n"
    )
    return result


def run_suite(
    *,
    root: Path,
    output: Path,
    wing: Path,
    model: str,
    repeats: int,
) -> list[RunResult]:
    tasks = load_catalog(root / "evals" / "catalog" / "wing-mvs.json")
    results: list[RunResult] = []
    for repeat in range(1, repeats + 1):
        for task in tasks:
            results.append(
                run_task(
                    root=root,
                    task=task,
                    repeat=repeat,
                    run_root=output / f"task-{task.task_id}-repeat-{repeat}",
                    wing=wing,
                    model=model,
                )
            )
    write_report(
        output,
        results,
        {
            "suite": "wing-mvs",
            "commit": current_commit(root),
            "model": model,
            "repeats": repeats,
        },
    )
    return results
