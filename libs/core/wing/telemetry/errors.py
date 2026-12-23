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
    "store": frozenset(
        {"write_uncertain", "sealed_drop", "aux_corrupt", "archive_corrupt"}
    ),
    "db": frozenset(
        {
            "audit_dropped",
            "audit_unavailable",
            "degraded",
            "busy",
            "write_failed",
            "reclaim_failed",
            "usage_rollup_build_failed",
        }
    ),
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
