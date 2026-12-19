"""Bounded incremental reads of a frozen file history snapshot."""

from __future__ import annotations

import gzip
import json
from dataclasses import dataclass
from typing import Any, BinaryIO

_MAX_LINE_BYTES = 8 * 1024 * 1024


def _parse_record(line: bytes | bytearray) -> dict[str, Any] | None:
    try:
        record = json.loads(line)
    except (ValueError, RecursionError):
        return None
    return record if isinstance(record, dict) else None


@dataclass(frozen=True)
class HistoryLine:
    end: int
    record: dict[str, Any] | None


@dataclass(frozen=True)
class HistoryRead:
    lines: list[HistoryLine]
    eof: bool
    partial: bool


class HistoryShrank(OSError):
    """The source ends before its durable offset."""


class HistoryReader:
    """Read complete lines and report their logical (uncompressed) byte offsets."""

    def __init__(
        self, file: BinaryIO, *, upper: int | None = None, gzip_key: str | None = None
    ) -> None:
        self.upper = upper
        self.gzip_key = gzip_key
        self._file = file
        self._stream: BinaryIO | gzip.GzipFile = file
        self._position = 0
        self._line = bytearray()
        self._oversized = False

    def close(self) -> None:
        try:
            if self._stream is not self._file:
                self._stream.close()
        finally:
            self._file.close()

    def read(self, offset: int, *, max_bytes: int, max_lines: int) -> HistoryRead:
        if self.gzip_key is not None and self._stream is self._file:
            self._stream = gzip.GzipFile(fileobj=self._file, mode="rb")
        if self.upper is not None:
            if offset > self.upper:
                raise HistoryShrank
            if self._position < offset:
                self._stream.seek(offset)
                self._position = offset
        while self._position < offset and max_bytes:
            # Seeking in gzip can decompress the entire prefix in one call.
            chunk = self._stream.read(min(offset - self._position, max_bytes))
            if not chunk:
                raise HistoryShrank
            self._position += len(chunk)
            max_bytes -= len(chunk)

        lines: list[HistoryLine] = []
        while max_bytes and len(lines) < max_lines:
            remaining = (
                max_bytes
                if self.upper is None
                else min(self.upper - self._position, max_bytes)
            )
            if not remaining:
                return HistoryRead(lines, True, bool(self._line or self._oversized))
            chunk = self._stream.readline(remaining)
            if not chunk:
                if self.upper is not None:
                    raise OSError("history shrank during a snapshot read")
                return HistoryRead(lines, True, bool(self._line or self._oversized))
            self._position += len(chunk)
            max_bytes -= len(chunk)
            if len(self._line) + len(chunk) > _MAX_LINE_BYTES:
                self._oversized = True
                self._line.clear()
            if not self._oversized:
                self._line.extend(chunk)
            if chunk.endswith(b"\n"):
                if self._oversized or self._line.strip():
                    record = None if self._oversized else _parse_record(self._line)
                else:
                    record = {}
                lines.append(HistoryLine(self._position, record))
                self._line.clear()
                self._oversized = False
        return HistoryRead(lines, False, False)
