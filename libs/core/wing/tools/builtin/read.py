# wing/tools/builtin/read.py
"""Read tool: read a file segment without materializing the whole file.

三个事实决定了这个工具的形态（提案 p-20）：

- **峰值只跟窗口有关**：文件按 ``READ_CHUNK_BYTES``（1 MiB）分块流式扫描，
  只有索引落在请求窗口 ``[start, end)`` 里的行才会被拼出来——窗口外的行只计数
  （``total`` 要照旧报出来），一个字符都不留。于是
  峰值 = O(窗口内行的字节数) + O(``MAX_LINE_BYTES``) + O(读块)，**与文件总大小
  无关**、与**窗口**有关（窗口 ≤ ``limit`` 行 × ``MAX_LINE_BYTES``，再被闸门封顶）。
- **不占事件循环**：整趟扫描跑在专用的扫描线程池里（``_scan_pool``，上限
  ``MAX_CONCURRENT_SCANS``）。工具执行器是 ``asyncio.create_task``
  （agent/tool_executor.py），跑在网关共享的那个 loop 上——同步整文件读会把网关
  整个按住（p-1 的 Grep 是同一个病）。
- **单行也有上限**：单行超过 ``MAX_LINE_BYTES``（1 MiB）的部分丢弃，并在**行内容**
  末尾如实标注 ``… [line truncated: +N chars over MAX_LINE_BYTES]``（行数与 ``total``
  不变）。这一条同时接住了旧行为：一行几十 MB 会被整条物化再交给
  ``tool_result_truncate``（config/models.py，100,000 字符阈值 + 溢写）——模型看到的
  头尾不变，变的是物化与溢写文件的体积。

顺序写死（顺序反了消息会退化，单测逐条钉住）：

1. ``stat`` 预检 → ``open`` + ``fstat`` 复核常规文件 → 读前 8 KiB 探 NUL：命中就报 Binary。一张
   100 MB 的 PNG 该拿到 ``use ReadImage`` 指引（而且只读 8 KiB 就够），不是闸门的
   ``sed``/``Grep`` 文本建议；
2. ``st_size > MAX_READ_BYTES``（64 MiB）→ 闸门拒绝，给出可照抄的下一步。
   ``total`` 要数就只能扫完整个文件，5 GB 的日志扫一趟是十几秒的 CPU，而模型从
   ``total`` 里拿到的边际信息近乎为零；
3. 分块流式扫描。

**已知的取舍**：

- 负 offset 先数行、再取窗口。探测、扫描和编码回退共用一个文件描述符，路径被原子替换时
  仍读取打开的版本。同一文件被原地截短、追加或改写时，两趟可能看到不同内容。
- 等待被 ``cancel()`` 后，已开始的读取可以继续完成，文件由工作线程关闭。
  字节闸门仍约束每趟扫描。
"""

from __future__ import annotations

import asyncio
import codecs
import os
import shlex
import stat
from concurrent.futures import ThreadPoolExecutor
from typing import BinaryIO

from wing.agent import ToolContext
from wing.media import format_size
from wing.schema import ToolError
from wing.tool_registry import tool_registry
from wing.tools.internal.io_errors import reason_of
from wing.tools.internal.utils import resolve_path as _resolve_path

MAX_LINES_TO_READ = 2000
#: 流式扫描的读块（单测里 monkeypatch 到 1–8 字节，把块边界钉死）。
READ_CHUNK_BYTES = 1 << 20
#: 字节闸门：文件超过它就拒绝（不再扫 ``total``）。
MAX_READ_BYTES = 64 << 20
#: 单行上限：超出的部分丢弃并在行内标注（行数与 ``total`` 不变）。
#: 计数口径是**字符**（``str`` 的切片单位）：ASCII 下即字节，UCS-4 最坏 4×——
#: 上界仍是常数。
MAX_LINE_BYTES = 1 << 20
#: 同时在跑的扫描任务上限。扫描是 CPU 密集（GIL）+ 每趟最多 ``MAX_READ_BYTES``，
#: 用一个自有上限的线程池：既不挤占默认 executor（会话路由 / db / metrics 也在用
#: 那条 ``asyncio.to_thread`` 池），也让「N 个并发大 Read」的内存有上界。
MAX_CONCURRENT_SCANS = 4

#: ``str.splitlines()`` 的边界字符。``\r`` 也在其中——但它可能只是 ``\r\n`` 的前半，
#: 所以「以孤 ``\r`` 收尾的尾段」要留到下一块再判（见 ``_ends_a_line``）。
_LINE_TAILS = "\n\r\v\f\x1c\x1d\x1e\x85\u2028\u2029"


def _ends_a_line(part: str) -> bool:
    """这一段是不是一个带行尾的行（``splitlines`` 的每段至多一个行尾）。

    以孤 ``\r`` 收尾的也算——``\r`` 就是行尾；被块边界切开的 ``\r\n`` 由调用方的
    ``pending_cr`` 接住（下一块开头的 ``\n`` 不能数成新的一行）。
    """
    return part[-1] in _LINE_TAILS


class _GateExceeded(Exception):
    """扫描途中读到的字节数越过闸门（``fstat`` 与扫描之间文件长大）。"""

    def __init__(self, nbytes: int) -> None:
        super().__init__(nbytes)
        self.nbytes = nbytes


def _truncation_marker(extra: int) -> str:
    """单行被 ``MAX_LINE_BYTES`` 截断后的行内标注（落在行内容上）。"""
    return f"… [line truncated: +{extra} chars over MAX_LINE_BYTES]"


def _too_large_error(path: str, nbytes: int, max_bytes: int) -> ToolError:
    """闸门文案：实际大小 / 上限 / 可照抄的下一步（路径走 ``shlex.quote``）。

    与 ``read_image._too_large_error`` 同一模板：当场拒绝 + 给出能直接执行的替代
    动作（``sed -n`` 取一段 / ``Grep`` 找模式），而不是只说「太大了」。
    """
    quoted = shlex.quote(path)
    return ToolError(
        f"read_file: {path}: {format_size(nbytes)} exceeds the "
        f"{format_size(max_bytes)} read gate (MAX_READ_BYTES).\n"
        f"Read a slice instead, e.g.: sed -n '1,20p' {quoted}\n"
        f"or grep it: Grep with pattern=... path={quoted}"
    )


_SCAN_POOL: ThreadPoolExecutor | None = None


def _scan_pool() -> ThreadPoolExecutor:
    """惰性创建扫描线程池（首次调用在事件循环线程上，不需要加锁）。"""
    global _SCAN_POOL
    if _SCAN_POOL is None:
        _SCAN_POOL = ThreadPoolExecutor(
            max_workers=MAX_CONCURRENT_SCANS, thread_name_prefix="wing-read"
        )
    return _SCAN_POOL


@tool_registry.register(name="Read")
async def read_file(
    path: str,
    ctx: ToolContext,
    offset: int = 1,
    limit: int = MAX_LINES_TO_READ,
    line_numbers: bool = False,
) -> str:
    """Read file segment.

    Args:
        path: File to read.
        offset: Line number to start from (1-based). Negative counts from end (-1 = last line).
        limit: Number of lines to read (capped at 2000).
        line_numbers: Prefix each line with its line number.

    Returns:
        [file: PATH | lines START-END/TOTAL | ENCODING | mtime MTIME]
        Content...
        [... N more lines]  # if truncated

    Files larger than 64 MiB are refused (use sed or Grep for a slice instead); a
    single line longer than 1 MiB is cut in place and marked
    `… [line truncated: +N chars over MAX_LINE_BYTES]` (line count and TOTAL are
    unaffected). Result-level truncation still applies on top: a reply over the
    tool-result budget is reduced to head + tail with the full text saved to a
    temp file. Only the requested window is held in memory, and the scan runs off
    the event loop.

    Errors: "read_file: PATH: No such file|Is a directory|Permission denied|Not a regular file|Binary file"
    """
    limit = min(max(limit, 1), MAX_LINES_TO_READ)
    path = _resolve_path(path, ctx)

    return await asyncio.get_running_loop().run_in_executor(
        _scan_pool(), _read, path, offset, limit, line_numbers
    )


def _require_regular_file(path: str, mode: int) -> None:
    if stat.S_ISDIR(mode):
        raise ToolError(f"read_file: {path}: Is a directory")
    if not stat.S_ISREG(mode):
        raise ToolError(f"read_file: {path}: Not a regular file")


def _read(path: str, offset: int, limit: int, line_numbers: bool) -> str:
    try:
        _require_regular_file(path, os.stat(path).st_mode)
    except (FileNotFoundError, PermissionError) as exc:
        raise ToolError(f"read_file: {path}: {reason_of(exc)}") from exc

    try:
        with open(
            path,
            "rb",
            opener=lambda name, flags: os.open(
                name, flags | getattr(os, "O_NONBLOCK", 0)
            ),
        ) as f:
            return _read_open_file(f, path, offset, limit, line_numbers)
    except _GateExceeded as exc:
        raise _too_large_error(path, exc.nbytes, MAX_READ_BYTES) from exc
    except OSError as exc:
        raise ToolError(f"read_file: {path}: {exc}") from exc


def _read_open_file(
    f: BinaryIO, path: str, offset: int, limit: int, line_numbers: bool
) -> str:
    st = os.fstat(f.fileno())
    _require_regular_file(path, st.st_mode)

    # 大图片优先拿到 ReadImage 指引，因此先探 NUL，再检查大小。
    head = f.read(8192)
    if b"\x00" in head:
        import mimetypes

        from wing.media import SUPPORTED_IMAGE_MIMES, sniff_image_mime

        mime, _ = mimetypes.guess_type(path)
        # 指引只给"确实是支持格式的图片"：以内容 magic bytes 为准；扩展名
        # 猜出的 mime 命中支持集合时也认（内容判不出但扩展名说是图片，
        # 让模型去 ReadImage 拿到明确的格式判定）。其它二进制保持原文案。
        is_image = sniff_image_mime(head[:64]) is not None or (
            mime is not None and mime in SUPPORTED_IMAGE_MIMES
        )
        hint = " — use ReadImage to view images" if is_image else ""
        raise ToolError(f"read_file: {path}: Binary file ({mime or 'unknown'}){hint}")

    # ② 字节闸门：`total` 要数就只能扫完整个文件，超过上限当场拒绝。
    if st.st_size > MAX_READ_BYTES:
        raise _too_large_error(path, st.st_size, MAX_READ_BYTES)

    # ③ 流式扫描
    if offset < 0:
        # 负 offset 要先知道 total 才能算窗口 → 两趟（先数行、再取窗口）。
        total, encoding, window = _scan_stream(f, 0, 0)
        start = max(0, total + offset)
    else:
        start = max(offset - 1, 0)
        total, encoding, window = _scan_stream(f, start, start + limit)

    if total == 0:
        return f"[file: {path} | empty | {encoding}]"

    mtime = int(st.st_mtime)
    if start >= total:
        return (
            f"[file: {path} | offset {offset} beyond EOF ({total} lines)"
            f" | {encoding} | mtime {mtime}]"
        )

    if offset < 0:
        total, encoding, window = _scan_stream(f, start, min(start + limit, total))

    end = start + len(window)

    if line_numbers:
        # 行号前缀在行内容（含上面的截断标注）之前拼装：`N→正文… [line truncated: …]`
        window = [f"{start + i + 1}→{line}" for i, line in enumerate(window)]

    # Include mtime for change tracking
    header = (
        f"[file: {path} | lines {start + 1}-{end}/{total} | {encoding} | mtime {mtime}]"
    )
    # 一次 join 装完（头 + 行 + 尾）：`header + "\n".join(window) + trailer` 会多出
    # 两份整窗拷贝——窗口 = 整个文件时那正好是峰值记忆体的两倍（40 MB 窗口实测
    # 123 MB → 82 MB）。
    tail = [f"[... {total - end} more lines]"] if end < total else []

    return "\n".join([header, *window, *tail])


def _scan_stream(f: BinaryIO, start: int, stop: int) -> tuple[int, str, list[str]]:
    """一趟流式扫描：返回 ``(总行数, 编码名, 窗口内各行内容)``。

    先按 ``utf-8-sig`` 解；途中最先出现的 ``UnicodeDecodeError``（含收尾
    ``final=True`` 触发的「末尾被截断的多字节序列」）让整趟回落 ``latin-1``——
    与旧实现「utf-8 不行就 latin-1」同口径，扫描上界被闸门卡住，重来最坏只多一趟。
    """
    try:
        return _scan_once(f, "utf-8-sig", "utf-8", start, stop)
    except UnicodeDecodeError:
        return _scan_once(f, "latin-1", "latin-1", start, stop)


def _scan_once(
    f: BinaryIO, codec: str, encoding: str, start: int, stop: int
) -> tuple[int, str, list[str]]:
    """一趟扫描（一种编码）。

    切行走 C 层的 ``str.splitlines(keepends=True)``（边界集与 ``str.splitlines()``
    逐字一致）：整块里带行尾的段直接就是完整的行，只有块尾那一段没有行尾的残片
    留到下一块。**孤 ``\r`` 收尾算完整的行**（``\r`` 就是行尾）——只是要记住它，
    下一块开头的 ``\n`` 属于同一个 ``\r\n``（被块边界切开的 ``\r\n`` 不能数成两行）。

    只保留索引落在 ``[start, stop)`` 的行；整块都在窗口外时只 ``index += len(parts)``
    ——一行内容都不拼，也不进 ``pending``。于是「未完成行的封顶」对所有行都生效：
    窗口外哪怕有一行 50 MB，也不会撑大内存。窗口内的行由 ``MAX_LINE_BYTES`` 封顶，
    超出的字符只计数丢弃（``pending_extra`` / ``line_len - MAX_LINE_BYTES``），
    成行时补一行内标注。

    字节数也在这里复核（``st_size`` 只是扫描**之前**的事实）：扫过的字节超过
    ``MAX_READ_BYTES`` 就抛 ``_GateExceeded``——文件在 fstat 与扫描之间长大也过不去。
    """
    f.seek(0)
    decoder = codecs.getincrementaldecoder(codec)()
    window: list[str] = []
    index = 0  # 当前正在拼的行（0-based）
    # 上一块残留的半行（块尾没有行尾的残片）。只留前 MAX_LINE_BYTES 个字符，多出来
    # 的只计数：单行上限因此是常数内存。
    pending = ""
    pending_extra = 0
    # 上一块以孤 \r 收尾：下一块开头的 \n 属于同一个 \r\n。
    pending_cr = False
    nbytes = 0

    while True:
        raw = f.read(READ_CHUNK_BYTES)
        nbytes += len(raw)
        if nbytes > MAX_READ_BYTES:
            raise _GateExceeded(nbytes)

        text = decoder.decode(raw, final=not raw)
        if text:
            if pending_cr and text.startswith("\n"):
                text = text[1:]
            pending_cr = text.endswith("\r")

        if text:
            if pending:
                text = pending + text
                pending = ""
            extra = pending_extra  # 这一行在 pending 阶段已经丢掉的字符数
            pending_extra = 0

            parts = text.splitlines(keepends=True)
            if not _ends_a_line(parts[-1]):
                tail = parts.pop()
                # pending 的 extra 归「pending 的续文落在哪一段」：有完整行时归
                # 第一个完整行，否则归这个还没结束的尾段。
                tail_extra = 0 if parts else extra
                if tail_extra:
                    extra = 0
                if len(tail) > MAX_LINE_BYTES:
                    pending = tail[:MAX_LINE_BYTES]
                    pending_extra = tail_extra + len(tail) - MAX_LINE_BYTES
                else:
                    pending = tail
                    pending_extra = tail_extra

            if index + len(parts) <= start or index >= stop:
                # 整块都在窗口之外：只数行数（`total` 要照旧报出来）。
                index += len(parts)
            else:
                for part in parts:
                    if start <= index < stop:
                        content = part[:-2] if part.endswith("\r\n") else part[:-1]
                        line_len = len(content) + extra
                        if line_len > MAX_LINE_BYTES:
                            content = content[:MAX_LINE_BYTES] + _truncation_marker(
                                line_len - MAX_LINE_BYTES
                            )
                        window.append(content)
                    extra = 0
                    index += 1

        if not raw:
            break

    if pending:
        # 文件末尾没有换行的最后一行（空文件 / 以行尾结尾的文件走不到这里）。
        if start <= index < stop:
            line_len = len(pending) + pending_extra
            content = pending
            if line_len > MAX_LINE_BYTES:
                content = content[:MAX_LINE_BYTES] + _truncation_marker(
                    line_len - MAX_LINE_BYTES
                )
            window.append(content)
        index += 1

    return index, encoding, window
