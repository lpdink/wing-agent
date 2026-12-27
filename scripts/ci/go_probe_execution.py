"""Record pytest collection, process identity and outcomes, including under xdist."""

from __future__ import annotations

import json
import os
import subprocess
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest


def track_coverage_processes(patch: pytest.MonkeyPatch, nodeid: str) -> None:
    if not (directory := os.environ.get("WING_GO_PROBE_COVERAGE_DIR")):
        return
    root = Path(directory)
    binary = Path(os.environ["WING_GATEWAY_BIN"]).resolve()
    original = subprocess.Popen.__init__

    def start(
        process: subprocess.Popen[bytes], args: Any, *positional: Any, **kwargs: Any
    ) -> None:
        # The POSIX asyncio subprocess transport also uses Popen.
        selected = (
            isinstance(args, (list, tuple))
            and bool(args)
            and (Path(kwargs.get("cwd") or ".") / os.fsdecode(args[0])).resolve()
            == binary
            and not {"-h", "-help", "--help", "--version"}.intersection(args[1:])
        )
        if selected:
            env = dict(os.environ if kwargs.get("env") is None else kwargs["env"])
            kwargs["env"] = dict(env, GOCOVERDIR=str(root / "counters"))
        original(process, args, *positional, **kwargs)
        if selected:
            try:
                with (root / "spawns" / f"{process.pid}.json").open(
                    "x", encoding="utf-8"
                ) as entry:
                    json.dump(nodeid, entry)
            except OSError:
                process.kill()
                process.wait()
                raise

    patch.setenv("WING_PROBE_COVERAGE", "1")
    patch.setattr(subprocess.Popen, "__init__", start)


@pytest.hookimpl(wrapper=True)
def pytest_runtest_protocol(item: pytest.Item) -> Iterator[Any]:
    if not item.nodeid.startswith("scenarios/"):
        return (yield)

    from wing_probe import ProbeEnv

    spawn = ProbeEnv._spawn

    def record(env: ProbeEnv, binary: Path, port: int, *, attempt: int) -> None:
        spawn(env, binary, port, attempt=attempt)
        process = env.process
        assert process is not None
        args = process.args
        assert isinstance(args, list) and isinstance(args[0], str)
        path = (env.root / args[0]).resolve()
        upstream = vars(type(env)).get("fleet_upstream_fixture") is True
        item.user_properties.append(
            ("fleet_upstream" if upstream else "gateway", str(path))
        )

    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(ProbeEnv, "_spawn", record)
        track_coverage_processes(patch, item.nodeid)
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
                if role in ("gateway", "fleet_upstream")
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
