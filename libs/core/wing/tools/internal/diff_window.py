# wing/tools/internal/diff_window.py
"""Diff payload windowing — the shape contract of ``DiffContentEvent`` payloads.

A ``DiffContentEvent`` used to carry the **whole file** on both sides. Every
Edit therefore shipped hundreds of kilobytes over the wire and made the
frontend feed tens of thousands of lines into the syntect state machine on
resume (99.7% of the first-frame layout cost in the 2026-09-13 measurement).

The payload is windowed instead: ``old_text`` / ``new_text`` carry only the
**changed region plus 3 context lines** on each side, and the two new fields
``old_start_line`` / ``new_start_line`` tell the frontend which absolute file
line each window starts at. The frontend renders exactly what it is given —
there is no second collapsing policy on that side.

Contract:

  - windows are line-aligned: the changed region's full lines, ± 3 context
    lines, clipped at the file boundaries (never padded),
  - ``replace_all`` produces one event **per match position** (same
    ``tool_call_id``), in left-to-right order,
  - ``Write`` / new files keep the full payload (``old_text=None`` => all add).

The producers here are the only place that knows the match positions; the
Rust side only re-diffs the two window texts with the same "lines" semantics.
"""

from __future__ import annotations

from collections.abc import Iterable, Iterator, Sequence
from dataclasses import dataclass

from wing.event import DiffContentEvent

# Context lines kept before and after the changed region on each side.
DIFF_CONTEXT_LINES = 3


def split_lines(text: str) -> list[str]:
    """Split ``text`` the way Rust's ``str::lines()`` does.

    Rust's ``lines()`` splits on ``\\n``, drops the final empty element for a
    trailing newline and strips a trailing ``\\r`` from every line; Python's
    ``str.splitlines()`` also splits on ``\\v``/``\\f``/``\\x1c``/``\\u2028``,
    which would desynchronize the two sides' line counts. The window text is
    re-joined with ``\\n``, so a CRLF file is normalized to LF inside a diff
    window (display only — the file on disk is untouched).
    """
    lines = text.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    return [line[:-1] if line.endswith("\r") else line for line in lines]


def find_all(content: str, needle: str) -> list[int]:
    """All non-overlapping match positions of ``needle`` in ``content``.

    Mirrors ``str.replace`` / ``str.count`` semantics (left to right, no
    overlap: ``"aaa".find_all("aa") == [0]``), so the positions line up with
    the string that ``content.replace`` would produce.
    """
    if not needle:
        return []
    positions: list[int] = []
    start = 0
    while True:
        pos = content.find(needle, start)
        if pos == -1:
            return positions
        positions.append(pos)
        start = pos + len(needle)


@dataclass(frozen=True)
class DiffWindow:
    """One line-aligned window: texts plus their absolute start lines."""

    old_text: str
    new_text: str
    old_start_line: int
    new_start_line: int


def _clip(
    first: int, last: int, total: int, context: int = DIFF_CONTEXT_LINES
) -> tuple[int, int]:
    """Expand ``[first, last]`` by ``context`` lines and clip to the file.

    Returns an inclusive 1-based range; an empty file yields ``(1, 0)`` so the
    slice is empty (no padding, no placeholder lines).
    """
    return max(1, first - context), min(total, last + context)


def _side_windows(
    text: str, starts: Iterable[int], length: int, context: int
) -> Iterator[tuple[str, int]]:
    """Yield whole-line windows around match spans in non-decreasing start order."""
    lines = split_lines(text)
    previous, first = 0, 1
    for start in starts:
        if start < previous:
            raise ValueError("match starts must be non-decreasing")
        first += text.count("\n", previous, start)
        previous = start
        # A final newline belongs to the line it terminates. A deletion uses the join point.
        last = first + (text.count("\n", start, start + length - 1) if length else 0)
        lo, hi = _clip(first, last, len(lines), context)
        yield "\n".join(lines[lo - 1 : hi]), lo


def windows_for_replacements(
    old_content: str,
    new_content: str,
    old_len: int,
    new_len: int,
    positions: Sequence[int],
    context: int = DIFF_CONTEXT_LINES,
) -> list[DiffWindow]:
    """One window per match position of the same replacement.

    ``positions`` are match starts in ``old_content``, in ascending order with
    no overlaps. Each earlier replacement shifts the new-side start by
    ``new_len - old_len``. Adjacent deletions can share a new-side start.
    """
    if not positions:
        return []

    delta = new_len - old_len
    old_windows = _side_windows(old_content, positions, old_len, context)
    new_starts = (pos + i * delta for i, pos in enumerate(positions))
    new_windows = _side_windows(new_content, new_starts, new_len, context)
    return [
        DiffWindow(old_text, new_text, old_start, new_start)
        for (old_text, old_start), (new_text, new_start) in zip(
            old_windows, new_windows, strict=True
        )
    ]


def build_diff_events(
    *,
    session_id: str,
    path: str,
    tool_call_id: str,
    old_content: str,
    new_content: str,
    old_len: int,
    new_len: int,
    positions: Sequence[int],
) -> list[DiffContentEvent]:
    """Windowed ``DiffContentEvent`` list for a (possibly repeated) replacement.

    One event per match position, same ``tool_call_id``, left-to-right order —
    the frontend anchors each to the same ToolCall cell, appending after the
    previous diff sibling, so live and replay produce the same cell order.
    """
    return [
        DiffContentEvent(
            session_id=session_id,
            path=path,
            old_text=window.old_text,
            new_text=window.new_text,
            old_start_line=window.old_start_line,
            new_start_line=window.new_start_line,
            tool_call_id=tool_call_id,
        )
        for window in windows_for_replacements(
            old_content, new_content, old_len, new_len, positions
        )
    ]
