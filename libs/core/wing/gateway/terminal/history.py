"""Bounded byte history for a detached or newly attached terminal."""

MAX_BYTES = 8 * 1024 * 1024
MAX_LINES = 5_000
RESET = b"\x1b[0m\x1b[2J\x1b[H"
TRUNCATED = "\x1b[2m—— 更早的历史已滚出 ——\x1b[0m\r\n".encode()


class TerminalHistory:
    def __init__(self, max_bytes: int = MAX_BYTES, max_lines: int = MAX_LINES) -> None:
        self._max_bytes = max_bytes
        self._max_lines = max_lines
        self._bytes = bytearray()
        self._newlines = 0
        self.truncated = False

    def append(self, data: bytes) -> None:
        self._bytes.extend(data)
        self._newlines += data.count(b"\n")
        start = len(self._bytes) - self._max_bytes
        if start > 0 and self._bytes[start - 1] != 10:
            boundary = self._bytes.find(b"\n", start)
            if boundary >= 0:
                start = boundary + 1
        start = max(0, start)
        removed_lines = self._bytes.count(b"\n", 0, start)
        partial_line = bool(self._bytes) and self._bytes[-1] != 10
        for _ in range(self._newlines + partial_line - removed_lines - self._max_lines):
            start = self._bytes.index(b"\n", start) + 1
            removed_lines += 1
        # A single line longer than the byte budget can only be cut within the line.
        while (
            (start or self.truncated)
            and start < len(self._bytes)
            and self._bytes[start] & 0xC0 == 0x80
        ):
            start += 1
        if start:
            del self._bytes[:start]
            self._newlines -= removed_lines
            self.truncated = True

    def replay(self) -> bytes:
        prefix = RESET + TRUNCATED if self.truncated else RESET
        return prefix + self._bytes
