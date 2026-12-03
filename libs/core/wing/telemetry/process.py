"""Best-effort process and host readings on Linux and macOS."""

from __future__ import annotations

import ctypes
import os
import resource
import sys
import threading
from collections.abc import Callable
from functools import cache


def cpu_seconds() -> float | None:
    try:
        usage = resource.getrusage(resource.RUSAGE_SELF)
        return usage.ru_utime + usage.ru_stime
    except OSError:
        return None


def peak_rss_bytes() -> int | None:
    try:
        rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
        return rss if sys.platform == "darwin" else rss * 1024
    except OSError:
        return None


def open_fds() -> int | None:
    try:
        directory = "/dev/fd" if sys.platform == "darwin" else "/proc/self/fd"
        # listdir sees the descriptor it opened to enumerate this directory.
        return len(os.listdir(directory)) - 1
    except OSError:
        return None


def max_fds() -> int | None:
    try:
        soft_limit, _ = resource.getrlimit(resource.RLIMIT_NOFILE)
        return None if soft_limit == resource.RLIM_INFINITY else soft_limit
    except OSError:
        return None


def threads() -> int:
    return threading.active_count()


def loadavg() -> tuple[float, float, float] | None:
    try:
        return os.getloadavg()
    except OSError:
        return None


class _SwapUsage(ctypes.Structure):
    # Darwin's struct xsw_usage, with 64-bit byte counts and 32-bit page size/flag.
    _fields_ = [
        ("total", ctypes.c_uint64),
        ("available", ctypes.c_uint64),
        ("used", ctypes.c_uint64),
        ("page_size", ctypes.c_uint32),
        ("encrypted", ctypes.c_int),
    ]


@cache
def _sysctlbyname() -> Callable[..., int]:
    sysctl = ctypes.CDLL(None).sysctlbyname
    sysctl.argtypes = [
        ctypes.c_char_p,
        ctypes.c_void_p,
        ctypes.POINTER(ctypes.c_size_t),
        ctypes.c_void_p,
        ctypes.c_size_t,
    ]
    sysctl.restype = ctypes.c_int
    return sysctl


def _sysctl(name: bytes, result: ctypes.c_uint64 | _SwapUsage) -> bool:
    try:
        size = ctypes.c_size_t(ctypes.sizeof(result))
        return _sysctlbyname()(
            name, ctypes.byref(result), ctypes.byref(size), None, 0
        ) == 0 and size.value == ctypes.sizeof(result)
    except Exception:
        return False


def _meminfo(*keys: str) -> dict[str, int]:
    values: dict[str, int] = {}
    try:
        with open("/proc/meminfo", encoding="ascii") as meminfo:
            for line in meminfo:
                key, _, raw = line.partition(":")
                if key in keys:
                    fields = raw.split()
                    if len(fields) == 2 and fields[1] == "kB" and fields[0].isdigit():
                        values[key] = int(fields[0]) * 1024
    except (OSError, ValueError):
        return {}
    return values


def host_memory() -> dict[str, int] | None:
    if sys.platform == "darwin":
        total = ctypes.c_uint64()
        return {"total": total.value} if _sysctl(b"hw.memsize", total) else None

    values = _meminfo("MemTotal", "MemAvailable")
    if "MemTotal" not in values:
        return None
    memory = {"total": values["MemTotal"]}
    if "MemAvailable" in values:
        memory["available"] = values["MemAvailable"]
    return memory


def host_swap() -> dict[str, int] | None:
    if sys.platform == "darwin":
        swap = _SwapUsage()
        return (
            {"total": swap.total, "used": swap.used}
            if _sysctl(b"vm.swapusage", swap)
            else None
        )

    values = _meminfo("SwapTotal", "SwapFree")
    total, free = values.get("SwapTotal"), values.get("SwapFree")
    if total is None or free is None or free > total:
        return None
    return {"total": total, "used": total - free}


def disk_usage(path: str | os.PathLike[str]) -> tuple[int, int] | None:
    try:
        stat = os.statvfs(path)
        return (stat.f_frsize * stat.f_blocks, stat.f_frsize * stat.f_bavail)
    except (OSError, ValueError):
        return None
