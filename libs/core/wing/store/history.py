"""Bounded incremental reads of a frozen file history snapshot."""

from __future__ import annotations

import gzip
import json
import os
from dataclasses import dataclass
from tempfile import TemporaryFile
from typing import Any, BinaryIO

_MAX_LINE_BYTES = 32 * 1024 * 1024


def parse_history_line(line: bytes | bytearray) -> tuple[dict[str, Any] | None, bool]:
    """Decode one record and distinguish whitespace from malformed history."""
    line = line.strip()
    if not line:
        return None, True
    try:
        record = json.loads(line)
    except (ValueError, RecursionError):
        return None, False
    return (record if isinstance(record, dict) else None), False


@dataclass(frozen=True)
class HistoryLine:
    end: int
    record: dict[str, Any] | None
    blank: bool = False


@dataclass(frozen=True)
class HistoryRead:
    lines: list[HistoryLine]
    eof: bool = False
    partial: bool = False


class HistoryShrank(OSError):
    """The source ends before its durable offset."""


class HistoryTooLarge(ValueError):
    """A single uncommitted unit exceeds the history reader's resource limit."""


def history_file_key(file: BinaryIO) -> str:
    info = os.fstat(file.fileno())
    return f"{info.st_dev}:{info.st_ino}:{info.st_size}:{info.st_mtime_ns}:{info.st_ctime_ns}"


class HistoryReader:
    """Read complete lines and report their logical (uncompressed) byte offsets."""

    def __init__(self, file: BinaryIO, key: str, *, upper: int | None = None) -> None:
        self.upper = upper
        self.key = key
        self.gzip_key = key if upper is None else None
        self._file = file
        self._staged: BinaryIO | None = None
        self._gzip: gzip.GzipFile | None = None
        self._position = 0
        self._line = bytearray()

    def at_offset(self, offset: int) -> bool:
        return self._position == offset

    def close(self) -> None:
        try:
            if self._gzip is not None:
                self._gzip.close()
        finally:
            try:
                if self._staged is not None:
                    self._staged.close()
            finally:
                self._file.close()

    def _verify_gzip(self, max_bytes: int) -> None:
        # Gzip verifies CRC at EOF. Keep unverified bytes private, with bounded memory.
        if self._gzip is None or self._staged is None:
            self._gzip = gzip.GzipFile(fileobj=self._file, mode="rb")
            self._staged = TemporaryFile(mode="w+b")
        chunk = self._gzip.read(max_bytes)
        if chunk:
            self._staged.write(chunk)
            return
        if history_file_key(self._file) != self.gzip_key:
            raise OSError("compressed history changed during validation")
        self.upper = self._staged.tell()
        self._staged.seek(0)
        self._gzip.close()
        self._gzip = None

    def read(self, offset: int, *, max_bytes: int, max_lines: int) -> HistoryRead:
        if self.upper is None:
            self._verify_gzip(max_bytes)
            return HistoryRead([])
        if offset > self.upper:
            raise HistoryShrank
        stream = self._staged if self._staged is not None else self._file
        if self._position < offset:
            stream.seek(offset)
            self._position = offset

        lines: list[HistoryLine] = []
        while max_bytes and len(lines) < max_lines and self._position < self.upper:
            remaining = min(self.upper - self._position, max_bytes)
            chunk = stream.readline(remaining)
            if not chunk:
                raise OSError("history shrank during a snapshot read")
            self._position += len(chunk)
            max_bytes -= len(chunk)
            if len(self._line) + len(chunk) > _MAX_LINE_BYTES:
                raise HistoryTooLarge("JSONL record exceeds trace reader limit")
            self._line.extend(chunk)
            if chunk.endswith(b"\n"):
                record, blank = parse_history_line(self._line)
                lines.append(HistoryLine(self._position, record, blank))
                self._line.clear()
        eof = self._position == self.upper
        return HistoryRead(lines, eof, eof and bool(self._line))
