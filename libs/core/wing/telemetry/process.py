"""Best-effort process and host readings on Linux and macOS.

也包含进程级的一处**写**：网关启动时给自己抬 fd 软限（`raise_nofile`）。
"""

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


#: 网关给进程自己的 fd 地板。依据见 ``scripts/capacity/proc.py`` 的 ``nofile_target``
#: （每会话 4 个 fd + 256 固定余量）：默认容量梯级顶端（100 会话）要 656，
#: 2000 会话档要 8256 —— 16384 一次盖住。
#:
#: 它同时是**上限**：真出现 >16384 个并发 fd 的场景（``nofile_target`` 本身没有上限）
#: 会撞回 EMFILE —— 那时抬这个常量，现场的线索是启动那行 INFO 里的 ``floor=``。
NOFILE_FLOOR = 16384


def format_limit(value: int) -> str:
    """把 rlimit 数值渲染成日志用的文本：``RLIM_INFINITY`` → ``unlimited``，其余十进制。

    **不要写 ``value < 0``**：macOS 的 ``resource.RLIM_INFINITY`` 是
    ``9223372036854775807``（正数），Linux 才是 -1 —— 判据必须是等值比较，
    与 `max_fds()` 同一口径。
    """
    return "unlimited" if value == resource.RLIM_INFINITY else str(value)


def raise_nofile(floor: int = NOFILE_FLOOR) -> tuple[int, int] | None:
    """把 fd 软限抬到 ``floor``（封顶硬限），返回生效的 ``(soft, hard)``；读不到返回 None。

    两条分支写死（**不是** ``max(soft, floor)``）：

    - **有限软限**：``target = min(floor, hard)``；``soft >= target`` 时不动（早退）。
    - **无限软限（``soft == RLIM_INFINITY``）**：**有意降到 ``target``**。无限会让
      `max_fds()` 返回 None → ``wing_process_max_fds`` 这个 gauge 从 /metrics 整行
      消失（实测：软限无限时那一行确实没有）；16384 对一个实际持有几十个 fd 的进程
      是「事实上的无限」，换来的是这件事继续可观测。

    只动软限、不越硬限（不需要任何权限）。**永不抛**：``getrlimit`` / ``setrlimit``
    都可能失败（受限环境 / 容器），失败时原样返回现状——调用方按 ``soft < floor``
    自己决定怎么喊。
    """
    try:
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    except (OSError, ValueError):
        return None
    target = floor if hard == resource.RLIM_INFINITY else min(floor, int(hard))
    if soft != resource.RLIM_INFINITY and int(soft) >= target:
        return int(soft), int(hard)
    try:
        resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
    except (OSError, ValueError):
        # 原样返回：无限就是 RLIM_INFINITY 那个大数，format_limit 认得它（不要折成 0）
        return int(soft), int(hard)
    try:
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    except (OSError, ValueError):
        # 回读失败也算「永不抛」：setrlimit 已经成功了，按我们设的值报（target <= hard）。
        return target, int(hard)
    return int(soft), int(hard)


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
