"""Deterministic runner self-test that never calls a model or Gateway."""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

from scripts.evals.control import classify_gateway_error, classify_provider_error
from scripts.evals.report import write_report
from scripts.evals.runner import prepare_layout, repository_root
from scripts.evals.schema import RunResult, load_catalog
from scripts.evals.verify import VerificationError, verify_task


@dataclass(frozen=True, slots=True)
class SelfTestCase:
    name: str
    status: str
    detail: str


def _verify_fixture(
    root: Path, task_id: str, repeat: int, reference: bool
) -> tuple[str, str, Path]:
    tasks = {
        task.task_id: task
        for task in load_catalog(root / "evals/catalog/wing-mvs.json")
    }
    task = tasks[task_id]
    with tempfile.TemporaryDirectory(prefix="wing-eval-selftest-") as temporary:
        run_root = Path(temporary) / "run"
        layout, workspace, _ = prepare_layout(root, task, run_root)
        if reference:
            expected = json.loads(
                (layout.runner_private / f"{task_id}.json").read_text()
            )
            for relative, content in expected["files"].items():
                path = workspace / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content)
        artifact = (
            layout.artifacts / task_id / f"repeat-{repeat}" / "verifier.result.json"
        )
        result, result_hash = verify_task(
            verifier=layout.runner_private / "verifier.py",
            private_root=layout.runner_private,
            workspace=workspace,
            task_id=task_id,
            run_id=f"selftest-{task_id}-{repeat}",
            artifact_path=artifact,
            timeout=2,
        )
        return (
            ("passed" if result["passed"] else "task_failure"),
            result_hash,
            workspace,
        )


def _timeout_case() -> SelfTestCase:
    started = time.monotonic()
    process = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(10)"])
    interrupted = False
    try:
        process.wait(timeout=0.05)
    except subprocess.TimeoutExpired:
        process.terminate()
        process.wait(timeout=2)
        interrupted = True
    elapsed = (time.monotonic() - started) * 1000
    return SelfTestCase(
        "timeout_interrupt",
        "budget_exhausted",
        f"interrupt_sent={interrupted} elapsed_ms={elapsed:.1f}",
    )


def run_selftest(root: Path | None = None) -> list[SelfTestCase]:
    checkout = root or repository_root()
    cases: list[SelfTestCase] = []
    task_ids = [
        task.task_id for task in load_catalog(checkout / "evals/catalog/wing-mvs.json")
    ]
    empty_results = [
        _verify_fixture(checkout, task_id, 1, False)[0] for task_id in task_ids
    ]
    cases.append(
        SelfTestCase(
            "empty",
            "task_failure"
            if all(result == "task_failure" for result in empty_results)
            else "harness_failure",
            f"tasks={len(empty_results)}",
        )
    )
    reference_results = [
        _verify_fixture(checkout, task_id, 1, True)[0] for task_id in task_ids
    ]
    cases.append(
        SelfTestCase(
            "reference",
            "passed"
            if all(result == "passed" for result in reference_results)
            else "harness_failure",
            f"tasks={len(reference_results)}",
        )
    )
    before, _, _ = _verify_fixture(checkout, "task-1", 1, True)
    after, _, _ = _verify_fixture(checkout, "task-1", 1, False)
    cases.append(
        SelfTestCase(
            "known_regression", "task_failure", f"before={before} after={after}"
        )
    )
    try:
        _verify_fixture(checkout, "task-1", 1, False)
        with tempfile.TemporaryDirectory(prefix="wing-eval-missing-") as temporary:
            missing = Path(temporary) / "missing.py"
            verify_task(
                verifier=missing,
                private_root=Path(temporary),
                workspace=Path(temporary),
                task_id="task-1",
                run_id="missing",
                artifact_path=Path(temporary) / "result.json",
                timeout=1,
            )
    except VerificationError as exc:
        cases.append(SelfTestCase("verifier_missing", "harness_failure", str(exc)))
    cases.append(
        SelfTestCase(
            "gateway_start_failure", *classify_gateway_error("binary does not exist")
        )
    )
    cases.append(SelfTestCase("provider_error", *classify_provider_error(500)))
    cases.append(_timeout_case())
    with tempfile.TemporaryDirectory(prefix="wing-eval-report-") as temporary:
        report_root = Path(temporary)
        sample = RunResult(
            task_id="task-1",
            repeat=1,
            task_hash="sha256:task",
            seed_hash="sha256:seed",
            private_bundle_hash="sha256:bundle",
            commit="commit",
            model="probe/eval-smoke",
            model_hash="sha256:model",
            tools=("Read",),
            tools_hash="sha256:tools",
            prompt_hash="sha256:prompt",
            status="passed",
            failure_class=None,
            reason=None,
            usage={"prompt_tokens": 1},
            artifacts={"verifier_result": "sha256:artifact"},
            wall_clock_seconds=0.1,
        )
        metadata = {
            "suite": "wing-mvs",
            "commit": "commit",
            "model": "model",
            "repeats": 1,
        }
        write_report(report_root, [sample], metadata)
        first = tuple(
            hashlib.sha256((report_root / name).read_bytes()).hexdigest()
            for name in ("report.json", "report.md")
        )
        write_report(report_root, [sample], metadata)
        second = tuple(
            hashlib.sha256((report_root / name).read_bytes()).hexdigest()
            for name in ("report.json", "report.md")
        )
    cases.append(
        SelfTestCase("report_rerun", "passed", f"same_result_sha256={first == second}")
    )
    with tempfile.TemporaryDirectory(prefix="wing-eval-asset-") as temporary:
        task = load_catalog(checkout / "evals/catalog/wing-mvs.json")[0]
        layout, workspace, _ = prepare_layout(checkout, task, Path(temporary) / "run")
        (workspace / "result.json").write_text('{"passed": true}\n')
        artifact = layout.artifacts / task.task_id / "repeat-1" / "verifier.result.json"
        result, _ = verify_task(
            verifier=layout.runner_private / "verifier.py",
            private_root=layout.runner_private,
            workspace=workspace,
            task_id=task.task_id,
            run_id="asset-isolation",
            artifact_path=artifact,
            timeout=2,
        )
        visible = sorted(
            path.relative_to(workspace).as_posix()
            for path in workspace.rglob("*")
            if path.is_file()
        )
        cases.append(
            SelfTestCase(
                "asset_isolation",
                "passed" if not result["passed"] else "task_failure",
                f"agent_visible={visible}",
            )
        )
    if len(cases) != 9:
        raise AssertionError(f"expected 9 self-test cases, got {len(cases)}")
    return cases


EXPECTED_STATUSES = {
    "empty": "task_failure",
    "reference": "passed",
    "known_regression": "task_failure",
    "verifier_missing": "harness_failure",
    "gateway_start_failure": "harness_failure",
    "provider_error": "harness_failure",
    "timeout_interrupt": "budget_exhausted",
    "report_rerun": "passed",
    "asset_isolation": "passed",
}


def validate_selftest(cases: list[SelfTestCase]) -> None:
    actual = {case.name: case.status for case in cases}
    if actual != EXPECTED_STATUSES:
        raise AssertionError(f"unexpected self-test results: {actual}")
    details = {case.name: case.detail for case in cases}
    if details["known_regression"] != "before=passed after=task_failure":
        raise AssertionError("known regression did not detect the mutation")
    if "same_result_sha256=True" not in details["report_rerun"]:
        raise AssertionError("report rerun was not reproducible")


def main() -> int:
    cases = run_selftest()
    validate_selftest(cases)
    for case in cases:
        print(f"{case.name}: {case.status} {case.detail}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
