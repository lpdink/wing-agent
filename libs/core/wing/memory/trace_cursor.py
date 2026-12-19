"""Trace progress storage, separate from the replaceable document kernel."""

from dataclasses import dataclass, field
from typing import Protocol

# Bump when trace_projection.py changes which segments or source metadata history produces.
TRACE_PROJECTION_VERSION = 1


@dataclass
class TraceCounts:
    bad: int = 0
    unmatched: int = 0
    model_known: int = 0
    model_total: int = 0
    workspace_known: int = 0
    workspace_total: int = 0


@dataclass(frozen=True)
class TraceCursor:
    offset: int = 0
    prefix: bytes | None = None
    version: str | None = None
    lineage: str | None = None
    settled: bool = False
    paused: bool = False
    rejected_version: str | None = None
    counts: TraceCounts = field(default_factory=TraceCounts)
    pending_offset: int = 0
    pending_prefix: bytes | None = None


class TraceCursors(Protocol):
    """A history-root cursor store. Initialize it before reading or changing cursors."""

    async def initialize(self) -> tuple[str, set[str], TraceCounts]: ...

    async def load(self, session_id: str) -> TraceCursor: ...

    async def session_ids(self, after: str, limit: int) -> list[str]: ...

    async def save(self, session_id: str, cursor: TraceCursor) -> None: ...

    async def reset(self, session_id: str) -> None:
        """Clear one source and its checkpoint atomically after draining its collector."""
        ...
