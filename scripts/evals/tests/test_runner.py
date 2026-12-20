from __future__ import annotations

from pathlib import Path

import pytest
import yaml

from scripts.evals.control import CliControl
from scripts.evals.runner import _write_runtime_config
from scripts.evals.report import summarize
from scripts.evals.sandbox import (
    RunLayout,
    SandboxUnavailable,
    preflight,
    sandbox_prefix,
)
from scripts.evals.schema import RunResult, load_catalog
from scripts.evals.selftest import run_selftest, validate_selftest


@pytest.fixture(scope="module")
def selftest_cases(repo_root: Path) -> dict[str, object]:
    cases = run_selftest(repo_root)
    validate_selftest(cases)
    return {item.name: item for item in cases}


@pytest.mark.parametrize(
    "case",
    [
        "empty",
        "reference",
        "known_regression",
        "verifier_missing",
        "gateway_start_failure",
        "provider_error",
        "timeout_interrupt",
        "report_rerun",
        "asset_isolation",
    ],
)
def test_selftest_case(case: str, selftest_cases: dict[str, object]) -> None:
    assert case in selftest_cases


def test_catalog_has_eight_tasks_and_private_assets(repo_root: Path) -> None:
    tasks = load_catalog(repo_root / "evals/catalog/wing-mvs.json")
    assert len(tasks) == 8
    assert all((repo_root / "evals/seeds" / task.task_id).is_dir() for task in tasks)
    assert all(
        (repo_root / "evals/private/wing-mvs" / f"{task.task_id}.json").is_file()
        for task in tasks
    )


def test_runtime_config_uses_an_isolated_port(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    source_home = tmp_path / "source-home"
    source = source_home / "core" / "config.yaml"
    source.parent.mkdir(parents=True)
    source.write_text(
        "gateway:\n  port: 32523\nproviders:\n  - api_key: secret-value\n"
    )
    runtime = tmp_path / "runtime"
    monkeypatch.setenv("WING_HOME", str(source_home))
    _write_runtime_config(runtime)
    config = yaml.safe_load((runtime / "core/config.yaml").read_text())
    assert config["gateway"]["port"] != 32523
    assert 1024 < config["gateway"]["port"] < 65536
    assert "api_key" not in config["providers"][0]


def test_private_assets_and_result_are_outside_workspace(tmp_path: Path) -> None:
    layout = RunLayout.create(tmp_path / "run")
    workspace = layout.agent_workspace / "task-1"
    workspace.mkdir()
    with pytest.raises(SandboxUnavailable):
        preflight(layout, layout.runner_private)


def test_sandbox_prefix_masks_private_roots(tmp_path: Path) -> None:
    layout = RunLayout.create(tmp_path / "run")
    workspace = layout.agent_workspace / "task-1"
    workspace.mkdir()
    assert str(layout.runner_private) in sandbox_prefix("bwrap", layout, workspace)
    assert str(layout.artifacts) in sandbox_prefix("bwrap", layout, workspace)
    profile = sandbox_prefix("sandbox-exec", layout, workspace)
    assert profile[:2] == ["sandbox-exec", "-f"]
    assert (
        str(layout.runner_private) in (layout.runner_private / "agent.sb").read_text()
    )


def test_report_preserves_repeat_samples() -> None:
    sample = RunResult(
        task_id="task-1",
        repeat=1,
        task_hash="sha256:a",
        seed_hash="sha256:b",
        private_bundle_hash="sha256:c",
        commit="abc",
        model="probe/eval-smoke",
        model_hash="sha256:d",
        tools=("Read",),
        tools_hash="sha256:e",
        prompt_hash="sha256:f",
        status="passed",
        failure_class=None,
        reason=None,
        usage={"prompt_tokens": 1},
        artifacts={"verifier_result": "sha256:g"},
        wall_clock_seconds=0.1,
    )
    repeated = sample.__class__(
        **(sample.to_dict() | {"repeat": 2, "tools": ("Read",)})
    )
    summary = summarize([repeated, sample])
    assert summary["samples"] == 2
    assert summary["pass@1"] == 1


def test_public_cli_control_uses_run_wait_info(tmp_path: Path) -> None:
    fake = tmp_path / "wing"
    fake.write_text(
        "#!/bin/sh\n"
        'case "$1" in\n'
        'run) printf \'{"session_id": "sid"}\\n\' ;;\n'
        "wait) exit 0 ;;\n"
        'info) printf \'{"usage": {"prompt_tokens": 3}}\\n\' ;;\n'
        "esac\n"
    )
    fake.chmod(0o755)
    control = CliControl(fake, {"WING_HOME": str(tmp_path / "home")})
    assert control.run("prompt", "model", ("Read",), 1) == "sid"
    assert control.wait("sid", 1).returncode == 0
    assert control.info("sid")["usage"] == {"prompt_tokens": 3}
