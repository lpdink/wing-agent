"""Record node IDs from pytest's runtime reports on the xdist controller."""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any


class ExecutionReport:
    def __init__(self, path: Path) -> None:
        self.path = path
        self.tests: list[dict[str, str]] = []

    def pytest_runtest_logreport(self, report: Any) -> None:
        # Setup errors and skips are terminal for a test whose call never ran.
        if report.when == "call" or (report.when == "setup" and not report.passed):
            entry = {
                "nodeid": report.nodeid,
                "phase": report.when,
                "outcome": report.outcome,
            }
            if report.skipped:
                entry["reason"] = str(report.longrepr)
            self.tests.append(entry)

    def pytest_sessionfinish(self) -> None:
        self.path.write_text(json.dumps(self.tests), encoding="utf-8")


def pytest_configure(config: Any) -> None:
    if not hasattr(config, "workerinput"):
        path = Path(os.environ["WING_PROBE_EXECUTION_REPORT"])
        config.pluginmanager.register(ExecutionReport(path))
