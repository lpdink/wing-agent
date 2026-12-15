"""Bounded byte history for a detached or newly attached terminal."""

import re
from collections import deque

MAX_BYTES = 8 * 1024 * 1024
MAX_LINES = 5_000
RESET = b"\x1b[0m\x1b[2J\x1b[H"
TRUNCATED = "\x1b[2m—— 更早的历史已滚出 ——\x1b[0m\r\n".encode()
_BLOCK_BYTES = 8 * 1024
_LF = re.compile(rb"\n")


class TerminalHistory:
    def __init__(self, max_bytes: int = MAX_BYTES, max_lines: int = MAX_LINES) -> None:
        self._max_bytes = max_bytes
        self._max_lines = max(1, max_lines)
        self._chunks: deque[bytes | bytearray] = deque()
        self._newlines: deque[int] = deque()
        # Absolute offsets keep both deques independent of prefix eviction.
        self._head = self._start = self._end = 0
        self.truncated = False

    def append(self, data: bytes) -> None:
        if not data:
            return
        size = len(data)
        if size >= _BLOCK_BYTES:
            self._chunks.append(data)
        elif self._chunks and len(self._chunks[-1]) + size <= _BLOCK_BYTES:
            tail = self._chunks[-1]
            # Immutable blocks are already at least _BLOCK_BYTES long.
            assert isinstance(tail, bytearray)
            tail.extend(data)
        else:
            self._chunks.append(bytearray(data))
        if data.find(b"\n") >= 0:
            self._newlines.extend(
                self._end + match.start() for match in _LF.finditer(data)
            )
        self._end += size

        start = max(self._start, self._end - self._max_bytes)
        last_removed_newline = -1
        while self._newlines and self._newlines[0] < start:
            last_removed_newline = self._newlines.popleft()
        if start > self._start and last_removed_newline != start - 1 and self._newlines:
            start = self._newlines.popleft() + 1
        partial_line = start < self._end and data[-1] != 10
        for _ in range(len(self._newlines) + partial_line - self._max_lines):
            start = self._newlines.popleft() + 1

        while self._chunks:
            chunk = self._chunks[0]
            end = self._head + len(chunk)
            # A long line can be cut within a UTF-8 character, across chunks.
            while 0 < start < end and chunk[start - self._head] & 0xC0 == 0x80:
                start += 1
            if start < end:
                break
            self._head += len(self._chunks.popleft())
        self.truncated |= start > self._start
        self._start = start

    def replay(self) -> bytes:
        prefix = RESET + TRUNCATED if self.truncated else RESET
        chunks = iter(self._chunks)
        first = next(chunks, b"")
        return b"".join((prefix, first[self._start - self._head :], *chunks))
