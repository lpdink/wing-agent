"""Bounded incremental reads of a frozen file history snapshot."""

from __future__ import annotations

import gzip
import hashlib
import json
import os
from dataclasses import dataclass
from typing import Any, BinaryIO

_MAX_LINE_BYTES = 32 * 1024 * 1024
_PREFIX_BLOCK = 64 * 1024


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


class _Prefix:
    """Fixed blocks make the fingerprint independent of read and record boundaries."""

    def __init__(self, blocks: bytes = b"", offset: int = 0) -> None:
        self.blocks = blocks
        self.offset = offset
        self._tail = hashlib.sha256()

    def update(self, data: bytes) -> None:
        rest = memoryview(data)
        while rest:
            size = min(len(rest), _PREFIX_BLOCK - self.offset % _PREFIX_BLOCK)
            self._tail.update(rest[:size])
            rest = rest[size:]
            self.offset += size
            if self.offset % _PREFIX_BLOCK == 0:
                self.blocks = hashlib.sha256(self.blocks + self._tail.digest()).digest()
                self._tail = hashlib.sha256()

    def digest(self) -> bytes:
        return self.blocks.ljust(32, b"\0") + self._tail.digest()


@dataclass(frozen=True)
class HistoryLine:
    end: int
    record: dict[str, Any] | None
    blank: bool
    prefix: bytes


@dataclass(frozen=True)
class HistoryRead:
    lines: list[HistoryLine]
    eof: bool = False
    partial: bool = False
    damaged_tail: bool = False


class HistoryShrank(OSError):
    """The source ends before its durable offset."""


class HistoryChanged(OSError):
    """The source no longer contains the durable history prefix."""


class HistoryTooLarge(ValueError):
    """A single uncommitted unit exceeds the history reader's resource limit."""


def history_file_key(info: os.stat_result) -> str:
    return f"{info.st_dev}:{info.st_ino}:{info.st_size}:{info.st_mtime_ns}:{info.st_ctime_ns}"


class HistoryReader:
    """Read logical records after validating the durable prefix of this version."""

    def __init__(
        self,
        file: BinaryIO,
        key: str,
        *,
        upper: int | None,
        frozen: bool,
        lineage: str | None = None,
    ) -> None:
        self.upper = upper
        self.compressed = upper is None
        self.frozen = frozen or self.compressed
        self.key = f"{int(self.compressed)}:{int(self.frozen)}:{key}"
        self.lineage = lineage
        self._file_key = key
        self._file = file
        self._gzip: gzip.GzipFile | None = None
        self._verified_bytes = 0
        self._position = 0
        self._line = bytearray()
        self._prefix = _Prefix()
        self._offset = 0
        self._expected: bytes | None = None
        self._fast = False
        self._resumed = False

    def resume(
        self, offset: int, expected: bytes | None, key: str | None, lineage: str | None
    ) -> None:
        self._offset = offset
        self._expected = expected
        self._fast = key == self.key or (
            lineage is not None and lineage == self.lineage
        )

    def at_offset(self, offset: int) -> bool:
        return self._resumed and self._position == offset

    def close(self) -> None:
        try:
            if self._gzip is not None:
                self._gzip.close()
        finally:
            self._file.close()

    def _verify_gzip(self, max_bytes: int) -> None:
        # Validate all members before publishing any records, then rewind the same fd.
        if self._gzip is None:
            self._gzip = gzip.GzipFile(fileobj=self._file, mode="rb")
        chunk = self._gzip.read(max_bytes)
        if chunk:
            remaining = self._offset - self._prefix.offset
            if remaining:
                self._prefix.update(chunk[:remaining])
            self._verified_bytes += len(chunk)
            return
        self._check_gzip_version()
        if self._verified_bytes < self._offset:
            raise HistoryShrank
        self._check_prefix()
        self.upper = self._verified_bytes
        if self.upper == self._offset:
            self._position = self.upper
            self._resumed = True
        else:
            self._gzip.rewind()

    def _check_gzip_version(self) -> None:
        if history_file_key(os.fstat(self._file.fileno())) != self._file_key:
            raise OSError("compressed history changed during validation or reading")

    def _check_prefix(self) -> None:
        if self._offset and self._prefix.digest() != self._expected:
            raise HistoryChanged

    def _resume_plain(self, max_bytes: int) -> tuple[bool, int]:
        assert self.upper is not None
        if self._offset > self.upper:
            raise HistoryShrank
        if self._fast and self._expected is not None and self._position == 0:
            start = self._offset - self._offset % _PREFIX_BLOCK
            blocks = self._expected[:32] if start else b""
            self._prefix = _Prefix(blocks, start)
            self._file.seek(start)
            self._position = start
        remaining = self._offset - self._position
        consumed = 0
        if remaining:
            chunk = self._file.read(min(remaining, max_bytes))
            if not chunk:
                raise HistoryShrank
            self._prefix.update(chunk)
            consumed = len(chunk)
            self._position += consumed
        if self._position != self._offset:
            return False, consumed
        self._check_prefix()
        return True, consumed

    def read(self, *, max_bytes: int, max_lines: int) -> HistoryRead:
        if self.upper is None:
            self._verify_gzip(max_bytes)
            return HistoryRead([])
        stream = self._gzip if self._gzip is not None else self._file
        if not self._resumed:
            if self.compressed:
                if self._position < self._offset:
                    chunk = stream.read(min(self._offset - self._position, max_bytes))
                    if not chunk:
                        raise HistoryShrank
                    self._position += len(chunk)
                    return HistoryRead([])
                self._resumed = True
            else:
                self._resumed, consumed = self._resume_plain(max_bytes)
                max_bytes -= consumed
                if not self._resumed or not max_bytes:
                    return HistoryRead([])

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
            self._prefix.update(chunk)
            if chunk.endswith(b"\n"):
                lines.append(self._finish_line())
        eof = self._position == self.upper
        damaged_tail = False
        if eof and self.frozen and self._line:
            final = self._finish_line()
            damaged_tail = final.record is None and not final.blank
            if not damaged_tail:
                lines.append(final)
        if self.compressed:
            self._check_gzip_version()
        return HistoryRead(lines, eof, eof and bool(self._line), damaged_tail)

    def _finish_line(self) -> HistoryLine:
        record, blank = parse_history_line(self._line)
        self._line.clear()
        return HistoryLine(self._position, record, blank, self._prefix.digest())
