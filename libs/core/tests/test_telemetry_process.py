import io
import sys
from collections.abc import Callable
from types import SimpleNamespace
from typing import Any

import pytest

from wing.telemetry import process


def test_process_readings_are_reasonable(tmp_path):
    cpu = process.cpu_seconds()
    peak = process.peak_rss_bytes()
    fds = process.open_fds()
    limit = process.max_fds()
    load = process.loadavg()
    memory = process.host_memory()
    swap = process.host_swap()
    disk = process.disk_usage(tmp_path)

    assert cpu is None or cpu >= 0
    assert peak is None or peak > 0
    assert fds is None or fds >= 0
    assert limit is None or limit > 0
    assert process.threads() >= 1
    assert load is None or len(load) == 3 and all(value >= 0 for value in load)
    assert memory is None or memory["total"] > 0
    if memory is not None and sys.platform == "darwin":
        assert "available" not in memory
    assert swap is None or 0 <= swap["used"] <= swap["total"]
    assert disk is not None and 0 <= disk[1] <= disk[0]
    assert process.disk_usage(tmp_path / "missing") is None


def test_linux_resource_units_and_fd_directory(monkeypatch):
    monkeypatch.setattr(process, "sys", SimpleNamespace(platform="linux"))
    monkeypatch.setattr(
        process.resource,
        "getrusage",
        lambda _: SimpleNamespace(ru_utime=1.5, ru_stime=0.25, ru_maxrss=40),
    )
    directories = []

    def listdir(path):
        directories.append(path)
        return ["0", "1", "2", "3"]

    monkeypatch.setattr(process.os, "listdir", listdir)
    assert process.cpu_seconds() == 1.75
    assert process.peak_rss_bytes() == 40 * 1024
    assert process.open_fds() == 3
    assert directories == ["/proc/self/fd"]


@pytest.mark.parametrize("available", ["MemAvailable: 3 kB\n", ""])
def test_linux_memory_and_swap_parse_proc_meminfo(monkeypatch, available):
    monkeypatch.setattr(process, "sys", SimpleNamespace(platform="linux"))

    def open_meminfo(path, *, encoding):
        assert path == "/proc/meminfo"
        assert encoding == "ascii"
        return io.StringIO(
            f"MemTotal: 8 kB\n{available}SwapTotal: 4 kB\nSwapFree: 1 kB\n"
        )

    monkeypatch.setattr(process, "open", open_meminfo, raising=False)
    memory = {"total": 8 * 1024}
    if available:
        memory["available"] = 3 * 1024
    assert process.host_memory() == memory
    assert process.host_swap() == {"total": 4 * 1024, "used": 3 * 1024}


def _unavailable(*args: Any, **kwargs: Any) -> Any:
    raise OSError("resource unavailable")


def test_platform_resource_failures_are_absent(monkeypatch):
    readers: tuple[tuple[object, str, Callable[[], object]], ...] = (
        (process.resource, "getrusage", process.cpu_seconds),
        (process.resource, "getrusage", process.peak_rss_bytes),
        (process.resource, "getrlimit", process.max_fds),
        (process.os, "listdir", process.open_fds),
        (process.os, "getloadavg", process.loadavg),
    )
    for source, name, reader in readers:
        with monkeypatch.context() as patch:
            patch.setattr(source, name, _unavailable)
            assert reader() is None

    monkeypatch.setattr(process, "sys", SimpleNamespace(platform="darwin"))
    monkeypatch.setattr(process, "_sysctlbyname", _unavailable)
    assert process.host_memory() is None
    assert process.host_swap() is None

    monkeypatch.setattr(process, "sys", SimpleNamespace(platform="linux"))
    monkeypatch.setattr(process, "open", _unavailable, raising=False)
    assert process.host_memory() is None
    assert process.host_swap() is None


def test_format_limit_matches_rlimit_infinity():
    assert process.format_limit(process.resource.RLIM_INFINITY) == "unlimited"
    assert process.format_limit(256) == "256"
    assert process.format_limit(0) == "0"


class _FakeLimits:
    """进程 rlimit 状态的假实现：``getrlimit`` / ``setrlimit`` 一对，可注入失败。"""

    def __init__(self, soft: int, hard: int) -> None:
        self.soft = soft
        self.hard = hard
        self.set_calls: list[tuple[int, int]] = []
        self.get_error: Exception | None = None
        self.set_error: Exception | None = None
        self.reads = 0
        #: 第 N 次（1-based）读开始失败：`raise_nofile` 回读效值那条路径用。
        self.fail_reads_from: int | None = None

    def getrlimit(self, _which: int) -> tuple[int, int]:
        self.reads += 1
        if self.get_error is not None:
            raise self.get_error
        if self.fail_reads_from is not None and self.reads >= self.fail_reads_from:
            raise OSError("resource unavailable")
        return self.soft, self.hard

    def setrlimit(self, _which: int, values: tuple[int, int]) -> None:
        if self.set_error is not None:
            raise self.set_error
        self.set_calls.append(values)
        self.soft, self.hard = values

    def install(self, monkeypatch: pytest.MonkeyPatch) -> None:
        monkeypatch.setattr(process.resource, "getrlimit", self.getrlimit)
        monkeypatch.setattr(process.resource, "setrlimit", self.setrlimit)


def test_raise_nofile_lifts_soft_to_floor(monkeypatch):
    infinity = process.resource.RLIM_INFINITY
    # 默认 shell 的形态：软限 256、硬限无限。
    limits = _FakeLimits(256, infinity)
    limits.install(monkeypatch)
    assert process.raise_nofile() == (process.NOFILE_FLOOR, infinity)
    assert limits.set_calls == [(process.NOFILE_FLOOR, infinity)]

    # 已经是无限软限：有意降到 floor（保住 wing_process_max_fds 这个 gauge）。
    limits = _FakeLimits(infinity, infinity)
    limits.install(monkeypatch)
    assert process.raise_nofile() == (process.NOFILE_FLOOR, infinity)
    assert limits.set_calls == [(process.NOFILE_FLOOR, infinity)]

    # 已达标就早退，不动进程全局状态。
    limits = _FakeLimits(process.NOFILE_FLOOR + 1, infinity)
    limits.install(monkeypatch)
    assert process.raise_nofile() == (process.NOFILE_FLOOR + 1, infinity)
    assert limits.set_calls == []


def test_raise_nofile_caps_at_hard_and_never_raises(monkeypatch):
    infinity = process.resource.RLIM_INFINITY
    # 硬限比地板低：封顶到硬限。
    limits = _FakeLimits(256, 1024)
    limits.install(monkeypatch)
    assert process.raise_nofile() == (1024, 1024)
    assert limits.set_calls == [(1024, 1024)]

    # setrlimit 失败（容器 / 受限环境）：不抛，原样返回现状供调用方打 WARNING。
    limits = _FakeLimits(256, infinity)
    limits.set_error = PermissionError("operation not permitted")
    limits.install(monkeypatch)
    assert process.raise_nofile() == (256, infinity)
    # 无限软限不被折成 0（format_limit 认得那个大数）。
    limits = _FakeLimits(infinity, infinity)
    limits.set_error = PermissionError("operation not permitted")
    limits.install(monkeypatch)
    assert process.raise_nofile() == (infinity, infinity)

    # getrlimit 本身失败：返回 None。
    limits = _FakeLimits(256, infinity)
    limits.get_error = OSError("resource unavailable")
    limits.install(monkeypatch)
    assert process.raise_nofile() is None

    # setrlimit 成功、回读失败：同样不抛，按设进去的值报（target <= hard）。
    limits = _FakeLimits(256, infinity)
    limits.fail_reads_from = 2
    limits.install(monkeypatch)
    assert process.raise_nofile() == (process.NOFILE_FLOOR, infinity)


def test_error_vocabulary_filters_unknown_pairs(monkeypatch, caplog):
    from wing.telemetry import Registry, errors

    reg = Registry()
    counter = reg.counter("wing_errors_total", "Errors", ("component", "kind"))
    monkeypatch.setattr(errors, "_errors", counter)
    monkeypatch.setattr(errors, "_warned", False)
    allowed = {
        "tool": (
            "error",
            "exception",
            "invalid_args",
            "unknown_tool",
            "remote_unavailable",
            "remote_send_failed",
            "remote_timeout",
        ),
        "worker": ("undead", "died", "turn_crash"),
        "store": ("write_uncertain", "sealed_drop", "aux_corrupt", "archive_corrupt"),
        "db": (
            "audit_dropped",
            "audit_unavailable",
            "degraded",
            "busy",
            "write_failed",
            "reclaim_failed",
            "usage_rollup_build_failed",
        ),
        "wake": ("write_lost", "dispatch_failed"),
        "ws": ("invalid_frame", "frame_oversized"),
    }
    for component, kinds in allowed.items():
        for kind in kinds:
            errors.record_error(component, kind)

    errors.record_error("tool", "died")
    errors.record_error("unregistered", "error")
    errors.record_error("tool", "session_id=123")
    text = reg.render()
    assert text.count("\nwing_errors_total{") == sum(map(len, allowed.values()))
    for component, kinds in allowed.items():
        for kind in kinds:
            assert (
                f'wing_errors_total{{component="{component}",kind="{kind}"}} 1\n'
                in text
            )
    assert caplog.messages == ["Ignoring unregistered telemetry error tool/died"]
