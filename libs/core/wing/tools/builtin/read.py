# wing/tools/builtin/read.py
"""Read tool: read a file segment without materializing the whole file.

三个事实决定了这个工具的形态（提案 p-20）：

- **峰值只跟窗口有关**：文件按 ``READ_CHUNK_BYTES``（1 MiB）分块流式扫描，
  只有索引落在请求窗口 ``[start, end)`` 里的行才会被拼出来——窗口外的行只计数
  （``total`` 要照旧报出来），一个字符都不留。于是
  峰值 = O(窗口内行的字节数) + O(``MAX_LINE_BYTES``) + O(读块)，**与文件总大小
  无关**、与**窗口**有关（窗口 ≤ ``limit`` 行 × ``MAX_LINE_BYTES``，再被闸门封顶）。
- **不占事件循环**：整趟扫描经 ``asyncio.to_thread`` 跑在工作线程里。工具执行器是
  ``asyncio.create_task``（agent/tool_executor.py），跑在网关共享的那个 loop 上——
  同步整文件读会把网关整个按住（p-1 的 Grep 是同一个病）。
- **单行也有上限**：单行超过 ``MAX_LINE_BYTES``（1 MiB）的部分丢弃，并在**行内容**
  末尾如实标注 ``… [line truncated: +N chars over MAX_LINE_BYTES]``（行数与 ``total``
  不变）。这一条同时接住了旧行为：一行几十 MB 会被整条物化再交给
  ``tool_result_truncate``（config/models.py，100,000 字符阈值 + 溢写）——模型看到的
  头尾不变，变的是物化与溢写文件的体积。

顺序写死（顺序反了消息会退化，单测逐条钉住）：

1. ``stat`` + 目录判定 → ``open`` + 读前 8 KiB 探 NUL：命中就报 Binary。一张
   100 MB 的 PNG 该拿到 ``use ReadImage`` 指引（而且只读 8 KiB 就够），不是闸门的
   ``sed``/``Grep`` 文本建议；
2. ``st_size > MAX_READ_BYTES``（64 MiB）→ 闸门拒绝，给出可照抄的下一步。
   ``total`` 要数就只能扫完整个文件，5 GB 的日志扫一趟是十几秒的 CPU，而模型从
   ``total`` 里拿到的边际信息近乎为零；
3. 分块流式扫描。

**已知的取舍**（不在本次范围）：

- 负 offset 要先知道 ``total`` 才能算窗口 → 走两趟（先数行、再取窗口），仍是
  O(1) 内存。两趟之间文件若被改（TOCTOU），窗口可能错位：旧实现的单次
  ``f.read()`` 本来也没有快照语义，这里只是把窗口放宽了一趟扫描的时长。
- ``asyncio.to_thread`` 里的那次读在被 ``cancel()`` 之后不会立刻停；闸门把最坏
  情形压到 64 MiB（≈0.3 s），且读本身没有副作用。
"""

from __future__ import annotations

import asyncio
import codecs
import os
import re
import shlex
import stat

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
MAX_LINE_BYTES = 1 << 20

#: ``str.splitlines()`` 的**完整**边界集（``\r\n`` 算一个）。
_LINE_BREAK = re.compile(r"\r\n|\r|\n|\v|\f|\x1c|\x1d|\x1e|\x85|\u2028|\u2029")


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

    Errors: "read_file: PATH: No such file|Is a directory|Permission denied|Binary file"
    """
    limit = min(max(limit, 1), MAX_LINES_TO_READ)
    path = _resolve_path(path, ctx)

    try:
        st = os.stat(path)
    except (FileNotFoundError, PermissionError) as exc:
        raise ToolError(f"read_file: {path}: {reason_of(exc)}")
    if stat.S_ISDIR(st.st_mode):
        raise ToolError(f"read_file: {path}: Is a directory")

    # ① 前 8 KiB 探 NUL：命中就报 Binary（图片附 ReadImage 指引），剩下的一个字节
    #    都不读。这一支必须排在闸门之前——大图片要的是「用 ReadImage」，不是闸门
    #    给出的 sed / Grep 文本建议。
    try:
        with open(path, "rb") as f:
            head = f.read(8192)
    except Exception as e:
        raise ToolError(f"read_file: {path}: {e}")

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

    # ③ 流式扫描（工作线程，不占事件循环）
    if offset < 0:
        # 负 offset 要先知道 total 才能算窗口 → 两趟（先数行、再取窗口）。
        total, encoding, window = await _scan(path, 0, 0)
        start = max(0, total + offset)
    else:
        start = max(offset - 1, 0)
        total, encoding, window = await _scan(path, start, start + limit)

    if total == 0:
        return f"[file: {path} | empty | {encoding}]"

    mtime = int(st.st_mtime)
    if start >= total:
        return (
            f"[file: {path} | offset {offset} beyond EOF ({total} lines)"
            f" | {encoding} | mtime {mtime}]"
        )

    if offset < 0:
        total, encoding, window = await _scan(path, start, min(start + limit, total))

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


async def _scan(path: str, start: int, stop: int) -> tuple[int, str, list[str]]:
    """把一趟同步扫描搬进工作线程（不占事件循环）。"""
    try:
        return await asyncio.to_thread(_scan_stream, path, start, stop)
    except OSError as exc:
        raise ToolError(f"read_file: {path}: {exc}")


def _scan_stream(path: str, start: int, stop: int) -> tuple[int, str, list[str]]:
    """一趟流式扫描：返回 ``(总行数, 编码名, 窗口内各行内容)``。

    先按 ``utf-8-sig`` 解；途中最先出现的 ``UnicodeDecodeError``（含收尾
    ``final=True`` 触发的「末尾被截断的多字节序列」）让整趟回落 ``latin-1``——
    与旧实现「utf-8 不行就 latin-1」同口径，扫描上界被闸门卡住，重来最坏只多一趟。
    """
    try:
        return _scan_once(path, "utf-8-sig", "utf-8", start, stop)
    except UnicodeDecodeError:
        return _scan_once(path, "latin-1", "latin-1", start, stop)


def _scan_once(
    path: str, codec: str, encoding: str, start: int, stop: int
) -> tuple[int, str, list[str]]:
    """一趟扫描（一种编码）。

    只保留索引落在 ``[start, stop)`` 的行；窗口外的行只递行号、**根本不进
    carry**——所以 carry 的封顶对所有行都生效：窗口外哪怕有一行 50 MB，carry
    也不会被撑回 O(文件大小)。窗口内的行由 ``MAX_LINE_BYTES`` 封顶，超出的字符
    只计数丢弃（``line_chars - MAX_LINE_BYTES``），成行时补一行内标注。
    """
    decoder = codecs.getincrementaldecoder(codec)()
    window: list[str] = []
    # 未完成行的碎片用 list 攒、遇到行尾才 join 一次（`carry + seg` 在单行文件上
    # 是 O(n²) 拷贝）。`line_chars` 是这一行到此为止的字符数（含被丢弃的）——
    # 它同时判定「文件末尾没有换行的最后一行」。
    carry: list[str] = []
    line_chars = 0
    index = 0  # 当前正在拼的行（0-based）
    # 上一块以 \r 收尾：下一块开头的 \n 属于同一个 \r\n（被块边界切开的 \r\n
    # 不能数成两行）。
    pending_cr = False

    with open(path, "rb") as f:
        while True:
            raw = f.read(READ_CHUNK_BYTES)
            text = decoder.decode(raw, final=not raw)

            if text:
                if pending_cr and text.startswith("\n"):
                    text = text[1:]
                pending_cr = text.endswith("\r")

                pos = 0
                for match in _LINE_BREAK.finditer(text):
                    edge = match.start()
                    if edge > pos:
                        if start <= index < stop:
                            room = MAX_LINE_BYTES - line_chars
                            if room > 0:
                                carry.append(text[pos:edge][:room])
                        line_chars += edge - pos
                    if start <= index < stop:
                        line = "".join(carry)
                        extra = line_chars - MAX_LINE_BYTES
                        if extra > 0:
                            line += _truncation_marker(extra)
                        window.append(line)
                        carry = []
                    index += 1
                    line_chars = 0
                    pos = match.end()
                if pos < len(text):
                    if start <= index < stop:
                        room = MAX_LINE_BYTES - line_chars
                        if room > 0:
                            carry.append(text[pos:][:room])
                    line_chars += len(text) - pos

            if not raw:
                break

    if line_chars:
        # 文件末尾没有换行的最后一行（空文件 / 以换行结尾的文件走不到这里）。
        if start <= index < stop:
            line = "".join(carry)
            extra = line_chars - MAX_LINE_BYTES
            if extra > 0:
                line += _truncation_marker(extra)
            window.append(line)
        index += 1

    return index, encoding, window
