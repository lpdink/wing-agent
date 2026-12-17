"""Tests for the Read tool (read_file) — Claude-aligned semantics.

后半段是流式分块改造（提案 p-20）的守门测试：块边界必须与 ``str.splitlines()``
逐字一致、单行上限、闸门与二进制探测的先后、以及「峰值只跟窗口有关」的资源门。
"""

import os
import re
import threading
import tracemalloc
from pathlib import Path
from typing import BinaryIO

import pytest

from wing.schema import ToolError
from wing.tools.builtin import read as read_module
from wing.tools.builtin.read import (
    MAX_LINE_BYTES,
    MAX_LINES_TO_READ,
    MAX_READ_BYTES,
    read_file,
)


@pytest.fixture
def sample_file(tmp_path: Path) -> Path:
    """Create a 10-line sample file."""
    p = tmp_path / "sample.py"
    p.write_text("\n".join(f"line {i}" for i in range(1, 11)))
    return p


@pytest.fixture
def long_file(tmp_path: Path) -> Path:
    """Create a file with 3000 lines."""
    p = tmp_path / "long.py"
    p.write_text("\n".join(f"L{i}" for i in range(1, 3001)))
    return p


class TestReadBasic:
    @pytest.mark.asyncio
    async def test_read_whole_file(self, sample_file: Path):
        result = await read_file(str(sample_file), ctx=None)  # type: ignore[arg-type]
        assert "lines 1-10/10" in result
        assert "line 1" in result
        assert "line 10" in result
        assert "more lines" not in result

    @pytest.mark.asyncio
    async def test_read_empty_file(self, tmp_path: Path):
        p = tmp_path / "empty.txt"
        p.write_text("")
        result = await read_file(str(p), ctx=None)  # type: ignore[arg-type]
        assert "empty" in result

    @pytest.mark.asyncio
    async def test_read_nonexistent(self):
        with pytest.raises(ToolError, match="No such file"):
            await read_file("/nonexistent/file.txt", ctx=None)  # type: ignore[arg-type]

    @pytest.mark.asyncio
    async def test_read_directory(self, tmp_path: Path):
        with pytest.raises(ToolError, match="Is a directory"):
            await read_file(str(tmp_path), ctx=None)  # type: ignore[arg-type]

    @pytest.mark.asyncio
    async def test_read_binary_file(self, tmp_path: Path):
        p = tmp_path / "bin.dat"
        p.write_bytes(b"\x00\x01\x02\x03")
        with pytest.raises(ToolError, match="Binary file"):
            await read_file(str(p), ctx=None)  # type: ignore[arg-type]

    @pytest.mark.skipif(os.name != "posix", reason="uses POSIX symlinks")
    @pytest.mark.asyncio
    async def test_read_symlink_to_regular_file(self, tmp_path: Path):
        target = tmp_path / "target.txt"
        target.write_text("linked\n", encoding="utf-8")
        link = tmp_path / "link.txt"
        link.symlink_to(target)

        result = await read_file(str(link), ctx=None)  # type: ignore[arg-type]
        assert result == (
            f"[file: {link} | lines 1-1/1 | utf-8 | mtime {int(target.stat().st_mtime)}]"
            "\nlinked"
        )

    @pytest.mark.skipif(os.name != "posix", reason="uses a POSIX FIFO")
    @pytest.mark.asyncio
    async def test_read_rejects_fifo_replacement_without_blocking(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        p = tmp_path / "text.txt"
        p.write_text("original\n", encoding="utf-8")
        fifo = tmp_path / "fifo"
        os.mkfifo(fifo)
        real_open = open
        real_os_open = os.open

        def replace_before_open(path, mode, *, opener):
            assert opener is not None
            os.replace(fifo, p)
            return real_open(path, mode, opener=opener)

        def require_nonblocking(path, flags, *args, **kwargs):
            if path == str(p):
                assert flags & os.O_NONBLOCK
            return real_os_open(path, flags, *args, **kwargs)

        monkeypatch.setattr(read_module, "open", replace_before_open, raising=False)
        monkeypatch.setattr(read_module.os, "open", require_nonblocking)
        with pytest.raises(
            ToolError, match=f"^read_file: {re.escape(str(p))}: Not a regular file$"
        ):
            await read_file(str(p), ctx=None)  # type: ignore[arg-type]


class TestReadOffset:
    """offset is 1-based: offset=1 starts at the first line."""

    @pytest.mark.asyncio
    async def test_offset_1_is_first_line(self, sample_file: Path):
        result = await read_file(str(sample_file), ctx=None, offset=1, limit=3)  # type: ignore[arg-type]
        assert "lines 1-3/10" in result
        assert "line 1" in result
        assert "line 3" in result
        assert "line 4" not in result

    @pytest.mark.asyncio
    async def test_offset_5_starts_at_fifth_line(self, sample_file: Path):
        result = await read_file(str(sample_file), ctx=None, offset=5, limit=2)  # type: ignore[arg-type]
        assert "lines 5-6/10" in result
        assert "line 5" in result
        assert "line 6" in result
        assert "line 4" not in result

    @pytest.mark.asyncio
    async def test_negative_offset_counts_from_end(self, sample_file: Path):
        result = await read_file(str(sample_file), ctx=None, offset=-3, limit=10)  # type: ignore[arg-type]
        # -3 means start 3 lines from end → line 8
        assert "lines 8-10/10" in result
        assert "line 8" in result
        assert "line 10" in result

    @pytest.mark.asyncio
    async def test_offset_beyond_file(self, sample_file: Path):
        result = await read_file(str(sample_file), ctx=None, offset=100, limit=5)  # type: ignore[arg-type]
        assert "beyond EOF" in result
        assert "10 lines" in result


class TestReadLimit:
    @pytest.mark.asyncio
    async def test_default_limit_2000(self, long_file: Path):
        result = await read_file(str(long_file), ctx=None)  # type: ignore[arg-type]
        assert f"lines 1-{MAX_LINES_TO_READ}/3000" in result
        assert f"[... {3000 - MAX_LINES_TO_READ} more lines]" in result

    @pytest.mark.asyncio
    async def test_limit_capped_at_max(self, long_file: Path):
        result = await read_file(str(long_file), ctx=None, limit=9999)  # type: ignore[arg-type]
        assert f"lines 1-{MAX_LINES_TO_READ}/3000" in result

    @pytest.mark.asyncio
    async def test_explicit_limit(self, sample_file: Path):
        result = await read_file(str(sample_file), ctx=None, limit=5)  # type: ignore[arg-type]
        assert "lines 1-5/10" in result
        assert "[... 5 more lines]" in result


class TestReadLineNumbers:
    @pytest.mark.asyncio
    async def test_line_numbers_off_by_default(self, sample_file: Path):
        import re

        result = await read_file(str(sample_file), ctx=None, limit=3)  # type: ignore[arg-type]
        # Content lines should not have N→ prefix
        content_lines = result.split("\n")[1:]  # skip header
        for line in content_lines:
            assert not re.match(r"^\d+→", line), (
                f"unexpected line-number prefix: {line!r}"
            )

    @pytest.mark.asyncio
    async def test_line_numbers_on(self, sample_file: Path):
        result = await read_file(
            str(sample_file), ctx=None, offset=3, limit=3, line_numbers=True
        )  # type: ignore[arg-type]
        lines = result.split("\n")
        # Skip header line
        assert lines[1] == "3→line 3"
        assert lines[2] == "4→line 4"
        assert lines[3] == "5→line 5"

    @pytest.mark.asyncio
    async def test_line_numbers_with_negative_offset(self, sample_file: Path):
        result = await read_file(
            str(sample_file), ctx=None, offset=-2, limit=5, line_numbers=True
        )  # type: ignore[arg-type]
        lines = result.split("\n")
        assert lines[1] == "9→line 9"
        assert lines[2] == "10→line 10"


class TestReadEncoding:
    @pytest.mark.asyncio
    async def test_utf8_bom_stripped(self, tmp_path: Path):
        p = tmp_path / "bom.txt"
        p.write_bytes(b"\xef\xbb\xbfhello")
        result = await read_file(str(p), ctx=None)  # type: ignore[arg-type]
        assert "utf-8" in result
        # BOM should be stripped by utf-8-sig decode
        assert "\ufeff" not in result
        assert "hello" in result

    @pytest.mark.asyncio
    async def test_latin1_fallback(self, tmp_path: Path):
        p = tmp_path / "latin.txt"
        p.write_bytes(b"caf\xe9")
        result = await read_file(str(p), ctx=None)  # type: ignore[arg-type]
        assert "latin-1" in result


# ── 流式分块改造（p-20）的守门测试 ──────────────────────────────

#: ``str.splitlines()`` 的边界集逐条摆一遍：`\r\n` 跨块是这里最容易错的一格。
_BOUNDARY_TEXTS = [
    "one\ntwo\nthree",
    "a\r\nb\r\n",
    "a\rb",
    "a\r",
    "a\r\r\nb",
    "a\vb\fc",
    "a\x1cb\x1dc\x1ed",
    "a\x85b",
    "a\u2028b\u2029c",
    "a\r\n\r\n\rb\n\rc",
    "mixed\r\nv\v\x1c\u2028end",
    "no newline at end",
    "",
    "\n",
    "\n\n",
]


async def _peak_of(call) -> tuple[str, int]:
    """跑一次 ``read_file`` 并量 Python 峰值内存（字节）。

    ``tracemalloc`` 只记 Python 侧分配——文件系统页缓存不算在内，正好是这里要量的
    东西（旧实现的 3.3× 文件大小全在 Python 堆上）。
    """
    tracemalloc.start()
    try:
        result = await call
        return result, tracemalloc.get_traced_memory()[1]
    finally:
        tracemalloc.stop()


def _marker(extra: int) -> str:
    return f"… [line truncated: +{extra} chars over MAX_LINE_BYTES]"


def test_streaming_constants_are_the_documented_ones():
    """三条常量的默认值（64 MiB 闸门 / 1 MiB 读块 / 1 MiB 单行上限）钉死在这里。"""
    assert MAX_LINE_BYTES == 1 << 20
    assert MAX_READ_BYTES == 64 << 20
    assert read_module.READ_CHUNK_BYTES == 1 << 20


class TestReadStreamingLines:
    """分块扫描出来的行必须与 ``str.splitlines()`` 逐字一致。"""

    @pytest.mark.asyncio
    async def test_chunk_boundaries_match_splitlines(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """块大小 1–7 字节（把每种边界都从中间切开）下，行数与行内容逐字一致。"""
        p = tmp_path / "boundaries.txt"
        for chunk in (1, 2, 3, 5, 7):
            monkeypatch.setattr(read_module, "READ_CHUNK_BYTES", chunk)
            for text in _BOUNDARY_TEXTS:
                p.write_text(text, encoding="utf-8")
                expected = text.splitlines()
                result = await read_file(str(p), ctx=None)  # type: ignore[arg-type]
                if not expected:
                    assert result == f"[file: {p} | empty | utf-8]", (text, chunk)
                    continue
                lines = result.split("\n")
                assert lines[0].startswith(
                    f"[file: {p} | lines 1-{len(expected)}/{len(expected)} | utf-8 |"
                ), (text, chunk, lines[0])
                assert lines[1:] == expected, (text, chunk)

    @pytest.mark.asyncio
    async def test_latin1_fallback_from_the_third_chunk(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """坏字节落在第 3 块：整趟回落 latin-1，行数仍按同一组边界数。"""
        p = tmp_path / "latin-chunk3.txt"
        p.write_bytes(b"line one\nline two\ncaf\xe9\n")  # 18 字节，坏字节在 [16, 24)
        monkeypatch.setattr(read_module, "READ_CHUNK_BYTES", 8)
        result = await read_file(str(p), ctx=None)  # type: ignore[arg-type]
        assert "| latin-1 |" in result.split("\n")[0]
        assert result.split("\n")[1:] == ["line one", "line two", "caf\u00e9"]

    @pytest.mark.asyncio
    async def test_truncated_multibyte_tail_falls_back_via_final_decode(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """文件末尾被截断的多字节序列：收尾 ``final=True`` 触发回落，不静默丢字节。"""
        p = tmp_path / "cut-tail.txt"
        p.write_bytes(b"ok\nsplit\xe4\xb8")  # 末尾是不完整的三字节序列
        monkeypatch.setattr(read_module, "READ_CHUNK_BYTES", 8)
        result = await read_file(str(p), ctx=None)  # type: ignore[arg-type]
        assert "| latin-1 |" in result, result.split("\n")[0]
        assert result.split("\n")[1:] == ["ok", "split\u00e4\u00b8"]


class TestReadLineCap:
    """单行上限 ``MAX_LINE_BYTES``：截断 + 行内标注，行数与 ``total`` 不变。"""

    @pytest.mark.asyncio
    async def test_single_huge_line_is_capped_and_marked(self, tmp_path: Path):
        """20 MB 无换行的文件：total 仍是 1，行被截到 1 MiB + 标注，峰值 < 16 MB。"""
        size = 20 * 1024 * 1024
        p = tmp_path / "one-line.log"
        p.write_bytes(b"x" * size)

        result, peak = await _peak_of(read_file(str(p), ctx=None))  # type: ignore[arg-type]

        header, line = result.split("\n", 1)
        assert header.startswith(f"[file: {p} | lines 1-1/1 | utf-8 |"), (
            header
        )  # total 不变
        assert line == "x" * MAX_LINE_BYTES + _marker(size - MAX_LINE_BYTES)
        assert peak < 16 * 1024 * 1024, f"peak {peak / 1e6:.1f} MB（闸门内应 < 16 MB）"

    @pytest.mark.asyncio
    async def test_mixed_short_and_long_lines(self, tmp_path: Path):
        """混合文件：一行 2 MiB 夹在短行中间——短行原样、长行带标注、total 正确。"""
        long_line = "y" * (2 * 1024 * 1024)
        lines = ["short one", long_line, "short two"]
        p = tmp_path / "mixed.log"
        p.write_text("\n".join(lines) + "\n", encoding="utf-8")

        result, peak = await _peak_of(read_file(str(p), ctx=None, limit=20))  # type: ignore[arg-type]

        header, body = result.split("\n", 1)
        assert header.startswith(f"[file: {p} | lines 1-3/3 | utf-8 |"), header
        out = body.split("\n")
        assert out[0] == "short one"
        assert out[1] == "y" * MAX_LINE_BYTES + _marker(len(long_line) - MAX_LINE_BYTES)
        assert out[2] == "short two"
        assert peak < 16 * 1024 * 1024, f"peak {peak / 1e6:.1f} MB（闸门内应 < 16 MB）"

    @pytest.mark.asyncio
    async def test_marker_lands_on_the_line_content_before_line_numbers(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """`N→` 在截断标注之前：`N→正文… [line truncated: …]`，total 仍是真实行数。"""
        monkeypatch.setattr(read_module, "MAX_LINE_BYTES", 8)
        p = tmp_path / "capped.txt"
        p.write_text("0123456789abcdef\nshort\n", encoding="utf-8")

        result = await read_file(str(p), ctx=None, line_numbers=True)  # type: ignore[arg-type]

        header, body = result.split("\n", 1)
        assert header.startswith(f"[file: {p} | lines 1-2/2 | utf-8 |"), header
        assert body.split("\n") == [
            "1→01234567" + _marker(8),
            "2→short",
        ]

    @pytest.mark.asyncio
    async def test_long_line_outside_the_window_stays_out_of_memory(
        self, tmp_path: Path
    ):
        """窗口外的一行 32 MB 既不截断也不留：峰值仍 < 16 MB，行数照旧数对。

        （只断言回执文本的话，把窗口判断删掉这条照样绿——不变量在内存上，就在内存上量。）
        """
        p = tmp_path / "outside.txt"
        p.write_text("head\n" + "z" * (32 * 1024 * 1024) + "\ntail\n", encoding="utf-8")

        result, peak = await _peak_of(
            read_file(str(p), ctx=None, offset=1, limit=1)  # type: ignore[arg-type]
        )

        header, body = result.split("\n", 1)
        assert header.startswith(f"[file: {p} | lines 1-1/3 | utf-8 |"), header
        assert body == "head\n[... 2 more lines]"
        assert peak < 16 * 1024 * 1024, f"peak {peak / 1e6:.1f} MB（窗口外不该留内容）"


class TestReadGateAndProbeOrder:
    """闸门（``MAX_READ_BYTES``）与二进制探测的先后：① 探二进制 → ② 闸门 → ③ 扫描。"""

    @pytest.mark.asyncio
    async def test_text_over_the_gate_is_refused_with_a_copyable_next_step(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setattr(read_module, "MAX_READ_BYTES", 4096)
        p = tmp_path / "big log.txt"
        p.write_text("line\n" * 2048, encoding="utf-8")  # 10 KB > 4 KiB

        with pytest.raises(ToolError) as excinfo:
            await read_file(str(p), ctx=None)  # type: ignore[arg-type]

        assert str(excinfo.value) == (
            f"read_file: {p}: 10.0 KB exceeds the 4.0 KB read gate (MAX_READ_BYTES).\n"
            f"Read a slice instead, e.g.: sed -n '1,20p' '{p}'\n"
            f"or grep it: Grep with pattern=... path='{p}'"
        )

    @pytest.mark.asyncio
    async def test_binary_over_the_gate_still_gets_the_read_image_hint(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """大图片走 ReadImage 指引（不是闸门的 sed/Grep 建议）——顺序反了这条会红。"""
        monkeypatch.setattr(read_module, "MAX_READ_BYTES", 4096)
        p = tmp_path / "shot.png"
        p.write_bytes(b"\x89PNG\r\n\x1a\n" + b"\x00" * 8192)

        with pytest.raises(ToolError) as excinfo:
            await read_file(str(p), ctx=None)  # type: ignore[arg-type]

        assert str(excinfo.value) == (
            f"read_file: {p}: Binary file (image/png) — use ReadImage to view images"
        )

    @pytest.mark.asyncio
    async def test_file_that_grows_past_the_gate_after_fstat_is_refused(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """`st_size` 只是扫描之前的事实：扫描途中读过的字节超限同样拒绝（TOCTOU）。"""
        monkeypatch.setattr(read_module, "MAX_READ_BYTES", 4096)
        p = tmp_path / "growing.log"
        p.write_text("line\n" * 2048, encoding="utf-8")  # 实际 10 KB
        target_stat = p.stat()
        real_fstat = os.fstat

        def lying_fstat(fd: int) -> os.stat_result:
            st = real_fstat(fd)
            if not os.path.samestat(st, target_stat):
                return st
            # fstat 说 10 字节（闸门内），实际文件是 10 KB
            return os.stat_result((*tuple(st)[:6], 10, *tuple(st)[7:10]))

        monkeypatch.setattr(read_module.os, "fstat", lying_fstat)

        with pytest.raises(ToolError) as excinfo:
            await read_file(str(p), ctx=None)  # type: ignore[arg-type]

        assert str(excinfo.value).startswith(
            f"read_file: {p}: 10.0 KB exceeds the 4.0 KB read gate (MAX_READ_BYTES)."
        ), str(excinfo.value)

    @pytest.mark.asyncio
    async def test_binary_probe_reads_only_the_head(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """二进制探测只读前 8 KiB：剩下的一个字节都不读（大二进制反而比旧实现快）。"""
        p = tmp_path / "blob.bin"
        p.write_bytes(b"\x00" * (4 * 1024 * 1024))
        reads: list[int] = []
        real_open = open

        class CountingFile:
            def __init__(self, f):
                self._f = f

            def fileno(self):
                return self._f.fileno()

            def read(self, n=-1):
                reads.append(n)
                return self._f.read(n)

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return self._f.__exit__(*exc)

        def fake_open(*args, **kwargs):
            return CountingFile(real_open(*args, **kwargs))

        monkeypatch.setattr(read_module, "open", fake_open, raising=False)
        with pytest.raises(ToolError, match="Binary file"):
            await read_file(str(p), ctx=None)  # type: ignore[arg-type]
        assert reads == [8192]


class TestReadOffTheEventLoop:
    """扫描不在事件循环线程上：专用扫描线程池（`wing-read-*`）。"""

    @pytest.mark.asyncio
    async def test_scan_runs_in_the_scan_pool(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        p = tmp_path / "x.txt"
        p.write_text("a\nb\nc\n", encoding="utf-8")
        seen: list[str] = []
        real = read_module._scan_stream

        def spy(f: BinaryIO, start: int, stop: int) -> tuple[int, str, list[str]]:
            seen.append(threading.current_thread().name)
            return real(f, start, stop)

        monkeypatch.setattr(read_module, "_scan_stream", spy)
        result = await read_file(str(p), ctx=None)  # type: ignore[arg-type]

        assert result.split("\n")[1:] == ["a", "b", "c"]
        assert seen and all(name.startswith("wing-read") for name in seen), seen

    @pytest.mark.asyncio
    async def test_negative_offset_with_latin1_opens_once_in_the_scan_pool(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        p = tmp_path / "latin.txt"
        p.write_bytes(b"one\ntwo\ncaf\xe9\n")
        threads: list[str] = []
        real_open = open

        def spy(*args, **kwargs):
            threads.append(threading.current_thread().name)
            return real_open(*args, **kwargs)

        monkeypatch.setattr(read_module, "open", spy, raising=False)
        result = await read_file(str(p), ctx=None, offset=-2)  # type: ignore[arg-type]

        assert result == (
            f"[file: {p} | lines 2-3/3 | latin-1 | mtime {int(p.stat().st_mtime)}]"
            "\ntwo\ncafé"
        )
        assert len(threads) == 1 and threads[0].startswith("wing-read"), threads


class TestReadHeaderContract:
    """对外 header 逐字不动（空文件 / offset 越界 / 常规窗口）。"""

    @pytest.mark.asyncio
    async def test_empty_header_is_verbatim(self, tmp_path: Path):
        p = tmp_path / "empty.txt"
        p.write_text("", encoding="utf-8")
        result = await read_file(str(p), ctx=None)  # type: ignore[arg-type]
        assert result == f"[file: {p} | empty | utf-8]"

    @pytest.mark.asyncio
    async def test_beyond_eof_header_is_verbatim(self, tmp_path: Path):
        p = tmp_path / "three.txt"
        p.write_text("a\nb\nc\n", encoding="utf-8")
        result = await read_file(str(p), ctx=None, offset=9)  # type: ignore[arg-type]
        assert re.fullmatch(
            rf"\[file: {re.escape(str(p))} \| offset 9 beyond EOF \(3 lines\) "
            rf"\| utf-8 \| mtime \d+\]",
            result,
        ), result

    @pytest.mark.asyncio
    async def test_window_header_and_trailer_are_verbatim(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setattr(read_module, "READ_CHUNK_BYTES", 3)
        p = tmp_path / "five.txt"
        p.write_text("a\nb\nc\nd\ne\n", encoding="utf-8")
        result = await read_file(str(p), ctx=None, offset=2, limit=2)  # type: ignore[arg-type]
        assert re.fullmatch(
            rf"\[file: {re.escape(str(p))} \| lines 2-3/5 \| utf-8 \| mtime \d+\]"
            rf"\nb\nc\n\[\.\.\. 2 more lines\]",
            result,
        ), result

    @pytest.mark.asyncio
    async def test_negative_offset_reads_the_tail_across_two_passes(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setattr(read_module, "READ_CHUNK_BYTES", 5)
        p = tmp_path / "tail.txt"
        p.write_text("1\n2\n3\n4\n5\n6\n", encoding="utf-8")
        result = await read_file(str(p), ctx=None, offset=-2, limit=10)  # type: ignore[arg-type]
        assert result.split("\n")[0].startswith(
            f"[file: {p} | lines 5-6/6 | utf-8 |"
        ), result
        assert result.split("\n")[1:] == ["5", "6"]

    @pytest.mark.skipif(os.name != "posix", reason="replaces an open file on POSIX")
    @pytest.mark.asyncio
    async def test_negative_offset_survives_atomic_replacement(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        p = tmp_path / "tail.txt"
        replacement = tmp_path / "replacement.txt"
        p.write_text("A1\nA2\nA3\nA4\nA5\nA6\n", encoding="utf-8")
        replacement.write_text("B1\nB2\n", encoding="utf-8")
        os.utime(p, (1700000000, 1700000000))
        os.utime(replacement, (1700000001, 1700000001))
        real_scan = read_module._scan_stream

        def replace_after_count(
            f: BinaryIO, start: int, stop: int
        ) -> tuple[int, str, list[str]]:
            scanned = real_scan(f, start, stop)
            if (start, stop) == (0, 0) and replacement.exists():
                os.replace(replacement, p)
            return scanned

        monkeypatch.setattr(read_module, "_scan_stream", replace_after_count)

        first = await read_file(str(p), ctx=None, offset=-2)  # type: ignore[arg-type]
        assert first == f"[file: {p} | lines 5-6/6 | utf-8 | mtime 1700000000]\nA5\nA6"
        second = await read_file(str(p), ctx=None, offset=-2)  # type: ignore[arg-type]
        assert second == f"[file: {p} | lines 1-2/2 | utf-8 | mtime 1700000001]\nB1\nB2"


class TestReadMemory:
    """资源门：峰值只跟「窗口」有关，与文件总大小无关。"""

    @staticmethod
    def _write_log(path: Path, size_mb: int) -> None:
        line = (
            "2026-12-15 00:00:00 - INFO - [sid] - wing/agent/react_loop.py:314 - "
            "run with uuid='xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx' "
            "role='user' ts='2026-12-15T00:00:00.000000' \n"
        )
        block = line * 512
        with open(path, "w", encoding="utf-8") as f:
            written = 0
            while written < size_mb * 1024 * 1024:
                f.write(block)
                written += len(block)

    @pytest.mark.asyncio
    async def test_peak_memory_is_bounded_by_the_window_not_the_file(
        self, tmp_path: Path
    ):
        """32 MB 文件：``limit=20`` 与默认 ``limit=2000`` 的峰值都 < 16 MB（旧实现 ~105 MB）。"""
        p = tmp_path / "big.log"
        self._write_log(p, 32)

        result, peak_20 = await _peak_of(
            read_file(str(p), ctx=None, offset=1, limit=20)  # type: ignore[arg-type]
        )
        assert result.split("\n")[0].split(" | ")[1].startswith("lines 1-20/")
        assert peak_20 < 16 * 1024 * 1024, f"limit=20 peak {peak_20 / 1e6:.1f} MB"

        result, peak_2000 = await _peak_of(read_file(str(p), ctx=None))  # type: ignore[arg-type]
        assert (
            result.split("\n")[0]
            .split(" | ")[1]
            .startswith(f"lines 1-{MAX_LINES_TO_READ}/")
        )
        assert peak_2000 < 16 * 1024 * 1024, f"limit=2000 peak {peak_2000 / 1e6:.1f} MB"

    @pytest.mark.asyncio
    async def test_peak_memory_when_the_window_is_the_whole_file(self, tmp_path: Path):
        """窗口 = 整个文件：峰值 ≈ 2× 窗口（行表 + 输出串），仍远低于旧的 3.3× 文件。"""
        p = tmp_path / "wide.log"
        p.write_text(("y" * 20479 + "\n") * 200, encoding="utf-8")  # 200 × 20 KB ≈ 4 MB

        result, peak = await _peak_of(
            read_file(str(p), ctx=None, limit=200)  # type: ignore[arg-type]
        )

        assert result.split("\n")[0].split(" | ")[1] == "lines 1-200/200"
        assert peak < 2.5 * p.stat().st_size, (
            f"peak {peak / 1e6:.1f} MB vs file {p.stat().st_size / 1e6:.1f} MB"
        )
        assert MAX_LINE_BYTES > 20479  # 这些行不该被单行上限截断
