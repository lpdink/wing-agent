"""Bounded error vocabulary for domain instrumentation."""

import logging
from threading import Lock

from .registry import _plain_text, registry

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
    "store": frozenset({"write_uncertain", "sealed_drop", "aux_corrupt"}),
    "db": frozenset({"degraded", "busy", "write_failed"}),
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
    component = _plain_text(component)
    kind = _plain_text(kind)
    kinds = _KINDS.get(component)
    if kinds is not None and kind in kinds:
        _errors.inc(component=component, kind=kind)
        return

    global _warned
    with _lock:
        if _warned:
            return
        _warned = True
    _log.warning("Ignoring an unregistered telemetry error component or kind")
