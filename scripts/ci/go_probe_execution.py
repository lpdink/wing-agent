"""Record pytest collection, process identity and outcomes, including under xdist."""

from __future__ import annotations

import json
import os
import subprocess
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest

# These files each take ~160s despite their low test counts, including a real 120s timeout.
SLOW_FILES = {"scenarios/test_memory_dream.py", "scenarios/test_memory_trace.py"}


def pytest_collection_modifyitems(items: list[pytest.Item]) -> None:
    if os.environ.get("WING_PROBE_SLOW_FIRST") == "1":
        items.sort(key=lambda item: item.nodeid.partition("::")[0] not in SLOW_FILES)


def _gateway_launch(binary: Path, args: Any, kwargs: dict[str, Any]) -> bool:
    argv = args if isinstance(args, (list, tuple)) else [args]
    if not argv or kwargs.get("shell"):
        return False
    name = os.fsdecode(kwargs.get("executable") or argv[0])
    command = Path(name)
    if command.name == "wing-gateway" and not command.is_absolute():
        raise pytest.UsageError(f"expected absolute gateway path, got {command}")
    if os.sep not in name:
        return False
    actual = (Path(kwargs.get("cwd") or ".") / command).resolve()
    if command.name == "wing-gateway" and actual != binary:
        raise pytest.UsageError(f"unexpected gateway: {actual}")
    return actual == binary and not {"-h", "-help", "--help", "--version"}.intersection(
        argv[1:]
    )


def track_coverage_processes(
    patch: pytest.MonkeyPatch, nodeid: str, *, item: pytest.Item | None = None
) -> None:
    directory = os.environ.get("WING_GO_PROBE_COVERAGE_DIR")
    root = Path(directory) if directory else None
    binary = Path(os.environ["WING_GATEWAY_BIN"]).resolve()
    original = subprocess.Popen.__init__

    def start(
        process: subprocess.Popen[bytes], args: Any, *positional: Any, **kwargs: Any
    ) -> None:
        # The POSIX asyncio subprocess transport also uses Popen.
        selected = _gateway_launch(binary, args, kwargs)
        if selected and root:
            env = dict(os.environ if kwargs.get("env") is None else kwargs["env"])
            kwargs["env"] = dict(env, GOCOVERDIR=str(root / "counters"))
        original(process, args, *positional, **kwargs)
        if selected and item is not None:
            item.user_properties.append(("gateway", str(binary)))
        if selected and root:
            try:
                with (root / "spawns" / f"{process.pid}.json").open(
                    "x", encoding="utf-8"
                ) as entry:
                    json.dump(nodeid, entry)
            except OSError:
                process.kill()
                process.wait()
                raise

    if root:
        patch.setenv("WING_PROBE_COVERAGE", "1")
    patch.setattr(subprocess.Popen, "__init__", start)


@pytest.hookimpl(wrapper=True)
def pytest_runtest_protocol(item: pytest.Item) -> Iterator[Any]:
    if not item.nodeid.startswith("scenarios/"):
        return (yield)

    from wing_probe import ProbeEnv

    spawn = ProbeEnv._spawn
    expected = Path(os.environ["WING_GATEWAY_BIN"]).resolve()

    def checked_spawn(env: ProbeEnv, binary: Path, port: int, *, attempt: int) -> None:
        if binary != expected:
            raise pytest.UsageError(f"expected {expected}, got {binary}")
        spawn(env, binary, port, attempt=attempt)
        process = env.process
        assert process is not None
        assert isinstance(process.args, list) and process.args[0] == str(expected)

    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(ProbeEnv, "_spawn", checked_spawn)
        track_coverage_processes(patch, item.nodeid, item=item)
        return (yield)


class ExecutionReport:
    def __init__(self, path: Path) -> None:
        self.path = path
        self.collected: list[str] | None = None
        self.tests: list[dict[str, str]] = []
        self.gateways: dict[str, list[tuple[str, str]]] = {}

    def pytest_collection_finish(self, session: pytest.Session) -> None:
        self.collected = [item.nodeid for item in session.items]

    @pytest.hookimpl(optionalhook=True)
    def pytest_xdist_node_collection_finished(self, ids: list[str]) -> None:
        if self.collected is not None and self.collected != ids:
            raise pytest.UsageError("probe workers collected different node IDs")
        self.collected = ids

    def pytest_collectreport(self, report: Any) -> None:
        if not report.passed:
            self.record(report, "collect")

    def pytest_runtest_logreport(self, report: Any) -> None:
        if report.when == "teardown" and report.nodeid.startswith("scenarios/"):
            self.gateways[report.nodeid] = [
                (role, path)
                for role, path in report.user_properties
                if role == "gateway"
            ]
        if report.when == "call" or not report.passed or hasattr(report, "wasxfail"):
            self.record(report, report.when)

    def record(self, report: Any, phase: str) -> None:
        entry = {"nodeid": report.nodeid, "phase": phase, "outcome": report.outcome}
        if hasattr(report, "wasxfail"):
            entry["wasxfail"] = report.wasxfail
        if report.longrepr is not None:
            entry["reason"] = str(report.longrepr)
        self.tests.append(entry)

    def pytest_sessionfinish(self) -> None:
        data = {
            "collected": self.collected,
            "observed": self.tests,
            "gateways": self.gateways,
        }
        self.path.write_text(json.dumps(data), encoding="utf-8")


def pytest_configure(config: pytest.Config) -> None:
    if config.option.runxfail:
        raise pytest.UsageError("--runxfail hides expected failures in probe reports")
    if not hasattr(config, "workerinput"):
        path = Path(os.environ["WING_PROBE_EXECUTION_REPORT"])
        config.pluginmanager.register(ExecutionReport(path))
