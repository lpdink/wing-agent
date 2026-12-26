"""Record pytest collection, process identity and outcomes, including under xdist."""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any, Iterator

import pytest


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
