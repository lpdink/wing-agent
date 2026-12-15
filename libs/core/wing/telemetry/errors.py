"""Bounded error vocabulary for domain instrumentation."""

import logging
from threading import Lock

from .registry import registry

_KINDS = {
    "tool": frozenset(
        {
            "error",
            "exception",
            "invalid_args",
            "unknown_tool",
            "remote_unavailable",
            "remote_send_failed",
            "remote_timeout",
        }
    ),
    "worker": frozenset({"undead", "died", "turn_crash"}),
    # no_space：store 的写路径写不进去（磁盘满 / 配额用尽，ENOSPC / EDQUOT）。
    # 与 write_uncertain 相邻的同一个组件：事故里前者是 11（回滚失败的账），
    # 这个数的是「有多少次写入因为磁盘满被打回」——请求路径上的那部分另有
    # wing_http_requests_total{status="507"} 直读，这个计数器覆盖没有 HTTP
    # 请求在飞的写（后台 turn / 落盘收尾）。
    "store": frozenset({"write_uncertain", "sealed_drop", "aux_corrupt", "no_space"}),
    "db": frozenset({"degraded", "busy", "write_failed", "reclaim_failed"}),
    "wake": frozenset({"write_lost", "dispatch_failed"}),
    "ws": frozenset({"invalid_frame", "frame_oversized"}),
}
_errors = registry.counter(
    "wing_errors_total", "Errors by component and kind", ("component", "kind")
)
_log = logging.getLogger(__name__)
_lock = Lock()
_warned = False


def record_error(component: str, kind: str) -> None:
    kinds = _KINDS.get(component)
    if kinds is not None and kind in kinds:
        _errors.inc(component=component, kind=kind)
        return

    global _warned
    with _lock:
        if _warned:
            return
        _warned = True
    _log.warning("Ignoring unregistered telemetry error %s/%s", component, kind)
