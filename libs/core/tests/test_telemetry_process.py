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
        "store": ("write_uncertain", "sealed_drop", "aux_corrupt"),
        "db": ("degraded", "busy", "write_failed"),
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
    assert caplog.messages == [
        "Ignoring an unregistered telemetry error component or kind"
    ]


def test_error_vocabulary_checks_the_normalized_text(monkeypatch, caplog):
    from wing.telemetry import Registry, errors

    class CaseInsensitiveText(str):
        def __hash__(self):
            return hash(self.casefold())

        def __eq__(self, other):
            return isinstance(other, str) and self.casefold() == other.casefold()

    reg = Registry()
    counter = reg.counter("wing_errors_total", "Errors", ("component", "kind"))
    monkeypatch.setattr(errors, "_errors", counter)
    monkeypatch.setattr(errors, "_warned", False)
    errors.record_error(CaseInsensitiveText("TOOL"), "exception")
    errors.record_error("tool", CaseInsensitiveText("EXCEPTION"))
    errors.record_error(CaseInsensitiveText("tool"), CaseInsensitiveText("exception"))

    text = reg.render()
    assert text.count("\nwing_errors_total{") == 1
    assert 'wing_errors_total{component="tool",kind="exception"} 1\n' in text
    assert caplog.messages == [
        "Ignoring an unregistered telemetry error component or kind"
    ]
