"""``wing-gateway`` 启动时抬 fd 软限：三条分支的日志。

``main()`` 是所有网关启动路径的唯一入口（``wing start`` / ``make gateway`` / probe），
抬限发生在那里、且早于任何连接。这里用假 ``raise_nofile`` 走遍三条分支：抬到了（INFO）、
抬不动（WARNING 带可行动命令）、连读都读不到（WARNING）。
"""

from __future__ import annotations

import sys
from types import SimpleNamespace

import pytest

from wing.gateway import cli
from wing.telemetry import process


class _RecordingLog:
    """接住 ``cli.log`` 的两级调用（真 logger 的 handler 会把行写进日志文件）。"""

    def __init__(self) -> None:
        self.infos: list[str] = []
        self.warnings: list[str] = []

    def info(self, message: str) -> None:
        self.infos.append(message)

    def warning(self, message: str) -> None:
        self.warnings.append(message)


@pytest.fixture
def run_main(monkeypatch: pytest.MonkeyPatch):
    """跑一次 ``cli.main()``（不真的起服务），返回它写进 ``cli.log`` 的记录。"""
    monkeypatch.setattr(sys, "argv", ["wing-gateway"])
    started: list[bool] = []
    monkeypatch.setattr(
        cli,
        "GatewayServer",
        lambda **_: SimpleNamespace(
            in_setup_mode=False, start=lambda: started.append(True)
        ),
    )
    recording = _RecordingLog()
    monkeypatch.setattr(cli, "log", recording)

    def run(limits: tuple[int, int] | None) -> _RecordingLog:
        monkeypatch.setattr(cli, "raise_nofile", lambda: limits)
        cli.main()
        return recording

    return run


def test_raised_limit_is_reported_at_info(run_main):
    infinity = process.resource.RLIM_INFINITY
    floor = process.NOFILE_FLOOR
    log = run_main((floor, infinity))
    assert log.infos == [f"fd soft limit: {floor} (hard=unlimited, floor={floor})"]
    assert log.warnings == []


def test_limit_below_floor_warns_with_an_actionable_instruction(run_main):
    floor = process.NOFILE_FLOOR
    log = run_main((256, process.resource.RLIM_INFINITY))
    assert log.infos == [f"fd soft limit: 256 (hard=unlimited, floor={floor})"]
    assert len(log.warnings) == 1
    warning = log.warnings[0]
    assert "fd soft limit is 256" in warning
    assert f"below the {floor} floor" in warning
    assert "launchctl limit maxfiles" in warning
    assert "ulimit -Hn" in warning
    # mac 的 RLIM_INFINITY 是正数大数：必须渲染成 unlimited，不能是 9223372036854775807。
    assert "9223372036854775807" not in warning


def test_unreadable_limit_warns_and_skips_the_floor_check(run_main):
    log = run_main(None)
    assert log.infos == []
    assert log.warnings == [
        "cannot read the fd limit (getrlimit failed); fd floor check skipped"
    ]
