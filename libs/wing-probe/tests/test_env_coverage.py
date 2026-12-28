"""The probe's fast-stop handshake must match the Go coverage build."""

import importlib
import subprocess
from pathlib import Path

import pytest

from wing_probe.env import (
    COVERAGE_ENV,
    COVERAGE_FLUSH_SIGNAL,
    ProbeEnv,
    coverage_enabled,
)

CI = Path(__file__).resolve().parents[3] / "scripts/ci"
GO_HOOK = CI / "go_probe_coverage_hook.go"


def test_coverage_env_name_is_shared_by_all_three_places(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    assert f'os.Getenv("{COVERAGE_ENV}") != "1"' in GO_HOOK.read_text()
    monkeypatch.syspath_prepend(CI)
    plugin = importlib.import_module("go_probe_execution")
    monkeypatch.delenv(COVERAGE_ENV, raising=False)
    monkeypatch.setenv("WING_GATEWAY_BIN", str(tmp_path / "binary"))
    monkeypatch.setenv("WING_GO_PROBE_COVERAGE_DIR", str(tmp_path))
    plugin.track_coverage_processes(monkeypatch, "example")
    assert coverage_enabled()
    monkeypatch.setenv("PATH", str(tmp_path))
    for command in ("wing-gateway", ["wing-gateway", "--help"]):
        with pytest.raises(pytest.UsageError, match="absolute gateway path"):
            subprocess.run(command, check=True)
    with pytest.raises(pytest.UsageError, match="unexpected gateway"):
        subprocess.run([tmp_path / "wing-gateway", "--help"], check=True)


def test_flush_signal_is_shared_by_probe_and_go_gateway() -> None:
    assert (
        f"signal.Notify(signals, syscall.{COVERAGE_FLUSH_SIGNAL.name})"
        in GO_HOOK.read_text()
    )


def test_coverage_enabled_reads_the_switch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    env = ProbeEnv(tmp_path)
    monkeypatch.delenv(COVERAGE_ENV, raising=False)
    assert not coverage_enabled()
    for value in ("0", "false", "no", " ", "", "yes", "true"):
        monkeypatch.setenv(COVERAGE_ENV, value)
        assert not coverage_enabled()
        assert COVERAGE_ENV not in env.env_vars()
    monkeypatch.setenv(COVERAGE_ENV, "1")
    assert coverage_enabled()
    assert env.env_vars()[COVERAGE_ENV] == "1"
