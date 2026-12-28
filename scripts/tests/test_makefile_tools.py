"""Verify tool entry points without launching a recording or a capacity sweep."""

import os
import subprocess

import pytest
from _repo_support import REPO_ROOT


def dry_run(*args: str) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    for key in ("MAKEFLAGS", "MFLAGS", "DEMO_ARGS", "CAPACITY_ARGS"):
        env.pop(key, None)
    return subprocess.run(
        ["make", "-n", *args], cwd=REPO_ROOT, env=env, text=True, capture_output=True
    )


@pytest.mark.parametrize("target", ["capacity", "capacity-selftest"])
def test_capacity_builds_the_gateway_used_by_the_orchestrator(target: str) -> None:
    run = dry_run(target)
    assert run.returncode == 0, run.stderr
    binary = REPO_ROOT / "target/go/wing-gateway"
    assert run.stdout.index(f'-o "{binary}"') < run.stdout.index(
        "scripts/capacity/run.py"
    )
    if target == "capacity-selftest":
        assert "scripts/capacity/run.py --selftest" in run.stdout

    redirected = dry_run(target, "GO_OUT=target/other")
    assert redirected.returncode != 0 and "GO_OUT" in redirected.stderr


def test_demo_publishes_only_on_request() -> None:
    local = dry_run("demo")
    assert local.returncode == 0, local.stderr
    assert "scripts/demo/record.py" in local.stdout and "--release" not in local.stdout
    cast = dry_run("demo", "DEMO_ARGS=--no-render")
    assert cast.returncode == 0, cast.stderr
    assert "scripts/demo/record.py --no-render" in cast.stdout
