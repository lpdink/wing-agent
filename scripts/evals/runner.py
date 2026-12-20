"""Run protected wing tasks and preserve one immutable sample per repeat."""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import sys
import time
import urllib.request
import uuid
from pathlib import Path

import yaml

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
    task_hash,
)
from scripts.evals.verify import (
    VerificationError,
    artifact_hash,
    atomic_write_json,
    verify_task,
)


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


def _reserve_port() -> int:
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return int(listener.getsockname()[1])


def _source_config() -> dict[str, object]:
    source_home = Path(
        os.environ.get("WING_HOME", str(Path.home() / ".wing"))
    ).expanduser()
    source = source_home / "core" / "config.yaml"
    if not source.is_file():
        raise EvalRunnerError(f"Gateway config is missing: {source}")
    config = yaml.safe_load(source.read_text())
    if not isinstance(config, dict):
        raise EvalRunnerError(f"Gateway config is not a mapping: {source}")
    return config


def _redact_config(value: object) -> object:
    secret_names = {"api_key", "key", "password", "secret", "token"}
    if isinstance(value, dict):
        return {
            str(key): _redact_config(item)
            for key, item in value.items()
            if str(key).lower() not in secret_names
        }
    if isinstance(value, list):
        return [_redact_config(item) for item in value]
    return value


def _write_runtime_config(
    runtime: Path, *, redacted: bool = True, port: int | None = None
) -> int:
    config = _source_config()
    gateway = config.setdefault("gateway", {})
    if not isinstance(gateway, dict):
        raise EvalRunnerError("Gateway config field must be a mapping")
    selected_port = port or _reserve_port()
    gateway["port"] = selected_port
    if redacted:
        config = _redact_config(config)
    target = runtime / "core" / "config.yaml"
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(yaml.safe_dump(config, sort_keys=False))
    return selected_port


def _gateway_binary() -> Path:
    candidate = Path(sys.executable).parent / "wing-gateway"
    if candidate.is_file():
        return candidate
    located = shutil.which("wing-gateway")
    if located:
        return Path(located)
    raise EvalRunnerError("wing-gateway executable is missing")


def _stop_gateway(process: subprocess.Popen[bytes] | None) -> None:
    if process is None or process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


def _start_gateway(
    private_runtime: Path,
    sessions: Path,
    port: int,
    log_path: Path,
    tool_environment: dict[str, str],
) -> subprocess.Popen[bytes]:
    environment = os.environ.copy()
    environment.update(tool_environment)
    environment.update(
        {"WING_HOME": str(private_runtime), "WING_SESSIONS_PATH": str(sessions)}
    )
    stream = log_path.open("wb")
    process = subprocess.Popen(
        [str(_gateway_binary()), "-p", str(port)],
        env=environment,
        stdout=stream,
        stderr=subprocess.STDOUT,
    )
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if process.poll() is not None:
            stream.close()
            raise EvalRunnerError("gateway_start_failed")
        try:
            with urllib.request.urlopen(
                f"http://127.0.0.1:{port}/api/health", timeout=1
            ):
                return process
        except OSError:
            time.sleep(0.05)
    process.terminate()
    process.wait(timeout=5)
    stream.close()
    raise EvalRunnerError("gateway_start_timeout")


def prepare_layout(
    root: Path,
    task: TaskSpec,
    run_root: Path,
    *,
    configure_gateway: bool = False,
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
    if configure_gateway:
        port = _write_runtime_config(runtime)
        private_runtime = layout.runner_private / "gateway-runtime"
        _write_runtime_config(private_runtime, redacted=False, port=port)
    return layout, workspace, runtime


def _outside_writable_paths(
    workspace: Path, writable_paths: tuple[str, ...]
) -> list[str]:
    allowed = tuple(Path(item).as_posix().rstrip("/") for item in writable_paths)
    violations: list[str] = []
    for path in workspace.rglob("*"):
        if not path.is_file():
            continue
        relative = path.relative_to(workspace).as_posix()
        if relative.startswith(".wing-runtime/"):
            continue
        if not any(
            item in (".", relative) or relative.startswith(f"{item}/")
            for item in allowed
        ):
            violations.append(relative)
    return violations


def _usage(info: dict[str, object]) -> dict[str, int | float]:
    raw = info.get("usage", {})
    if not isinstance(raw, dict):
        return {}
    return {
        str(key): value for key, value in raw.items() if isinstance(value, (int, float))
    }


def _result(
    *,
    root: Path,
    task: TaskSpec,
    repeat: int,
    model: str,
    task_digest: str,
    status: str,
    failure_class: str | None,
    reason: str | None,
    usage: dict[str, int | float],
    artifacts: dict[str, str],
    elapsed: float,
) -> RunResult:
    return RunResult(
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
    task_digest = task_hash(task, task.seed_hash, task.bundle_hash)
    gateway_process: subprocess.Popen[bytes] | None = None
    try:
        layout, workspace, runtime = prepare_layout(
            root, task, run_root, configure_gateway=True
        )
        backend = preflight(layout, workspace)
        environment = cli_environment(wing_home=runtime, sessions=runtime / "sessions")
        historical_private = tuple(
            path for path in run_root.parent.rglob("runner-private") if path.is_dir()
        )
        forbidden = (root / ".git", root / "evals" / "private", *historical_private)
        command_prefix = sandbox_prefix(backend, layout, workspace, forbidden)
        environment.update(
            {
                "WING_EVAL_TOOL_SANDBOX": backend,
                "WING_EVAL_WORKSPACE": str(workspace),
                "WING_EVAL_DENY_ROOTS": os.pathsep.join(
                    str(path) for path in forbidden
                ),
            }
        )
        if backend == "sandbox-exec":
            environment["WING_EVAL_SANDBOX_PROFILE"] = command_prefix[2]
        control = CliControl(wing, environment, command_prefix, cwd=workspace)
        run_id = f"{task.task_id}-repeat-{repeat}-{uuid.uuid4().hex[:8]}"
        task_digest = task_hash(task, task.seed_hash, task.bundle_hash)
        artifact_dir = layout.artifacts / task.task_id / f"repeat-{repeat}"
        artifact_dir.mkdir(parents=True)
        agent_config = yaml.safe_load((runtime / "core/config.yaml").read_text())
        port = int(agent_config["gateway"]["port"])
        gateway_process = _start_gateway(
            layout.runner_private / "gateway-runtime",
            runtime / "sessions",
            port,
            artifact_dir / "gateway.log",
            environment,
        )
    except (OSError, RuntimeError) as exc:
        return _result(
            root=root,
            task=task,
            repeat=repeat,
            model=model,
            task_digest=task_digest,
            status="harness_failure",
            failure_class="harness_failure",
            reason=str(exc),
            usage={},
            artifacts={},
            elapsed=time.monotonic() - started,
        )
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
            diagnostic = f"{wait_result.stdout}\n{wait_result.stderr}"
            if "timed out" in diagnostic or '"subtype":"timeout"' in diagnostic:
                try:
                    control.interrupt(session_id)
                except RuntimeError:
                    pass
                status, failure_class, reason = (
                    "budget_exhausted",
                    "budget_exhausted",
                    "deadline",
                )
            elif "500" in diagnostic or "provider" in diagnostic.lower():
                failure_class, reason = classify_provider_error(500)
            else:
                failure_class, reason = classify_gateway_error(diagnostic)
        else:
            info = control.info(session_id)
            usage = _usage(info)
            token_total = sum(
                value for key, value in usage.items() if key.endswith("tokens")
            )
            violations = _outside_writable_paths(workspace, task.writable_paths)
            _stop_gateway(gateway_process)
            gateway_process = None
            if token_total > task.max_tokens:
                status, failure_class, reason = (
                    "budget_exhausted",
                    "budget_exhausted",
                    "token_budget",
                )
            elif violations:
                status, failure_class, reason = (
                    "harness_failure",
                    "harness_failure",
                    f"writable_path_violation:{','.join(violations)}",
                )
            else:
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
    finally:
        _stop_gateway(gateway_process)
    elapsed = time.monotonic() - started
    result = _result(
        root=root,
        task=task,
        repeat=repeat,
        model=model,
        task_digest=task_digest,
        status=status,
        failure_class=failure_class,
        reason=reason,
        usage=usage,
        artifacts=artifacts,
        elapsed=elapsed,
    )
    atomic_write_json(artifact_dir / "run.json", result.to_dict())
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
    batch_root = output / "runs" / f"run-{uuid.uuid4().hex[:8]}"
    results: list[RunResult] = []
    for repeat in range(1, repeats + 1):
        for task in tasks:
            results.append(
                run_task(
                    root=root,
                    task=task,
                    repeat=repeat,
                    run_root=batch_root / f"task-{task.task_id}-repeat-{repeat}",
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
