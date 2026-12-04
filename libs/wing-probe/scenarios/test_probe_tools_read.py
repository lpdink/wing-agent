"""Read 工具场景：分段读取 / 编码 / 二进制 / 错误面。

被守的语义（`tools/builtin/read.py`）：

- 回执**头部**是结构化事实：``[file: PATH | lines START-END/TOTAL | ENCODING | mtime N]``，
  截断时尾部追加 ``[... N more lines]``，空文件是 ``[file: PATH | empty | ENCODING]``，
  offset 越界是 ``[file: PATH | offset N beyond EOF (M lines) | ...]``；
- 行号选项 ``line_numbers`` 产出 ``N→正文``（前端/模型都不再自行编号）；
- **编码**：BOM 走 ``utf-8-sig``（ENCODING 报 ``utf-8``）、不是 UTF-8 时回落 ``latin-1``
  并如实报出编码（二进制不可读时不假装是文本）；
- **二进制**：前 8 KiB 有 NUL 即拒绝；能按扩展名认成支持格式的图片时附
  ``use ReadImage to view images`` 指引，其它保持 ``Binary file (<mime>)``；
- **错误面**：缺文件 / 目录 / 打开期权限被拒各有独立文案（reason_of 的三种原因串），
  都不是异常逃逸；
- 相对路径按会话 workspace 解析，绝对路径原样使用。

断言面：事件时间线（`tool_call_result` 的模型可见回执 + success 标记）、workspace 文件。
"""

from __future__ import annotations

import os
import re

import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
READ_MODEL = "probe/tools-read"

LINES = "one\ntwo\nthree\nfour\nfive\n"
BOM_TEXT = "\ufefffirst\nsecond\n"
LATIN1_BYTES = b"caf\xe9\n"
#: PNG 签名 + NUL：走"二进制 + 图片指引"分支（扩展名与 magic bytes 都说它是图片）。
PNG_WITH_NUL = b"\x89PNG\r\n\x1a\n" + b"\x00" * 12
#: 无扩展名的二进制：mime 猜不出 → ``Binary file (unknown)``。
BLOB_WITH_NUL = b"\x00\x01\x02binary"

DTYPE = r"mtime \d+"


def _result(session: Session, call_id: str) -> Event:
    matches = [
        event
        for event in session.watch.events(type="tool_call_result")
        if event.data["tool_call_id"] == call_id
    ]
    assert len(matches) == 1, [event.data for event in matches]
    return matches[0]


def _text(session: Session, call_id: str) -> str:
    result = _result(session, call_id)
    assert result.data["tool_success"] is True, result.data
    return str(result.data["tool_result"])


def _error(session: Session, call_id: str) -> str:
    result = _result(session, call_id)
    assert result.data["tool_success"] is False, result.data
    return str(result.data["tool_result"])


@pytest.mark.probe_env(models=[READ_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_segments_encodings_and_binary_guard(probe: Probe) -> None:
    """一轮里把 Read 的分段 / 编码 / 二进制 / 错误面全走一遍。

    WHEN workspace 预置文本、BOM、latin-1、图片字节、无扩展名二进制、空文件、目录与
    权限被拒的文件，剧本一次发出十余个 Read 调用
    THEN 每个回执的头部与正文都对上结构化事实：分段区间 / 总行数 / 编码 / 截断标记 /
    越界文案；二进制两条分支（图片指引 / unknown）与三种错误原因串各自成立。
    """
    probe.register(
        READ_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Read", {"path": "missing.txt"}, id="read_missing"),
                ToolCall("Read", {"path": "adir"}, id="read_dir"),
                ToolCall("Read", {"path": "empty.txt"}, id="read_empty"),
                ToolCall(
                    "Read", {"path": "lines.txt", "offset": 10}, id="read_past_eof"
                ),
                ToolCall("Read", {"path": "lines.txt", "offset": -2}, id="read_tail"),
                ToolCall("Read", {"path": "lines.txt", "limit": 2}, id="read_head"),
                ToolCall(
                    "Read",
                    {"path": "lines.txt", "limit": 2, "line_numbers": True},
                    id="read_numbered",
                ),
                ToolCall(
                    "Read", {"path": "lines.txt", "offset": 0}, id="read_offset_zero"
                ),
                ToolCall(
                    "Read", {"path": "lines.txt", "limit": 0}, id="read_limit_zero"
                ),
                ToolCall("Read", {"path": "bom.txt"}, id="read_bom"),
                ToolCall("Read", {"path": "latin1.txt"}, id="read_latin1"),
                ToolCall("Read", {"path": "pic.png"}, id="read_png_bytes"),
                ToolCall("Read", {"path": "blob"}, id="read_blob"),
                ToolCall("Read", {"path": "locked.txt"}, id="read_locked"),
            ]
        ),
        Turn.of(text="read batch"),
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Read",
                    {"path": str(probe.workspace / "lines.txt"), "limit": 1},
                    id="read_absolute",
                )
            ]
        ),
        Turn.of(text="read absolute"),
    )

    (probe.workspace / "adir").mkdir()
    (probe.workspace / "lines.txt").write_text(LINES, encoding="utf-8")
    (probe.workspace / "empty.txt").write_text("", encoding="utf-8")
    (probe.workspace / "bom.txt").write_bytes(BOM_TEXT.encode("utf-8"))
    (probe.workspace / "latin1.txt").write_bytes(LATIN1_BYTES)
    (probe.workspace / "pic.png").write_bytes(PNG_WITH_NUL)
    (probe.workspace / "blob").write_bytes(BLOB_WITH_NUL)
    locked = probe.workspace / "locked.txt"
    locked.write_text("secret\n", encoding="utf-8")
    locked.chmod(0o444 if os.geteuid() == 0 else 0o000)

    session = await probe.session(model=READ_MODEL, tools=["Read"])
    await session.chat("read everything")

    root = str(probe.workspace)
    # ── 错误面：缺文件 / 目录 / 打开期权限被拒 ──
    assert _error(session, "read_missing") == (
        f"read_file: {root}/missing.txt: No such file"
    )
    assert _error(session, "read_dir") == f"read_file: {root}/adir: Is a directory"
    # root 不受权限位约束（容器里跑测试时这一支会真的读到内容）。
    if os.geteuid() != 0:
        locked_error = _error(session, "read_locked")
        assert locked_error.startswith(f"read_file: {root}/locked.txt: "), locked_error
        assert "Permission denied" in locked_error, locked_error

    # ── 空文件 / 越界 / 尾部 / 截断 ──
    assert _text(session, "read_empty") == f"[file: {root}/empty.txt | empty | utf-8]"
    past_eof = _text(session, "read_past_eof")
    assert re.fullmatch(
        rf"\[file: {re.escape(root)}/lines\.txt \| offset 10 beyond EOF \(5 lines\) "
        rf"\| utf-8 \| {DTYPE}\]",
        past_eof,
    ), past_eof
    assert re.fullmatch(
        rf"\[file: {re.escape(root)}/lines\.txt \| lines 4-5/5 \| utf-8 \| {DTYPE}\]"
        rf"\nfour\nfive",
        _text(session, "read_tail"),
    ), _text(session, "read_tail")
    assert re.fullmatch(
        rf"\[file: {re.escape(root)}/lines\.txt \| lines 1-2/5 \| utf-8 \| {DTYPE}\]"
        rf"\none\ntwo\n\[\.\.\. 3 more lines\]",
        _text(session, "read_head"),
    ), _text(session, "read_head")
    assert re.fullmatch(
        rf"\[file: {re.escape(root)}/lines\.txt \| lines 1-2/5 \| utf-8 \| {DTYPE}\]"
        rf"\n1→one\n2→two\n\[\.\.\. 3 more lines\]",
        _text(session, "read_numbered"),
    ), _text(session, "read_numbered")
    assert "| lines 1-5/5 |" in _text(session, "read_offset_zero"), _text(
        session, "read_offset_zero"
    )
    assert re.fullmatch(
        rf"\[file: {re.escape(root)}/lines\.txt \| lines 1-1/5 \| utf-8 \| {DTYPE}\]"
        rf"\none\n\[\.\.\. 4 more lines\]",
        _text(session, "read_limit_zero"),
    ), _text(session, "read_limit_zero")

    # ── 编码：BOM 剥掉但仍报 utf-8；latin-1 回落并如实报出 ──
    bom = _text(session, "read_bom")
    assert "| utf-8 |" in bom, bom
    assert bom.splitlines()[1] == "first", bom
    latin1 = _text(session, "read_latin1")
    assert "| latin-1 |" in latin1, latin1
    assert latin1.splitlines()[1] == "caf\u00e9", latin1

    # ── 二进制：图片指引 vs unknown ──
    assert _error(session, "read_png_bytes") == (
        f"read_file: {root}/pic.png: Binary file (image/png) — "
        "use ReadImage to view images"
    )
    assert _error(session, "read_blob") == (
        f"read_file: {root}/blob: Binary file (unknown)"
    )

    # ── 绝对路径：与相对路径同一套解析 ──
    await session.chat("read one line by absolute path")
    absolute = _text(session, "read_absolute")
    assert re.fullmatch(
        rf"\[file: {re.escape(root)}/lines\.txt \| lines 1-1/5 \| utf-8 \| {DTYPE}\]"
        rf"\none\n\[\.\.\. 4 more lines\]",
        absolute,
    ), absolute
    session.watch.assert_never("error")
    locked.chmod(0o600)


@pytest.mark.probe_env(models=[READ_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_without_a_workspace_resolves_against_the_gateway_cwd(
    probe: Probe,
) -> None:
    """没有 workspace 的会话：相对路径回落到网关进程的 cwd（不是会话目录）。

    WHEN 一个**不带 workspace** 的会话读取相对路径 ``marker.txt``（文件摆在网关进程
    的 cwd 里）
    THEN 读到的正是那份文件——`resolve_path` 的回落语义（工作目录缺席时不硬塞一个
    不存在的会话目录）。
    """
    (probe.env.root / "marker.txt").write_text("from gateway cwd\n", encoding="utf-8")
    probe.register(
        READ_MODEL,
        Turn.of(tool_calls=[ToolCall("Read", {"path": "marker.txt"}, id="r_cwd")]),
        Turn.of(text="read it"),
    )
    # 直接走 driver：`probe.session()` 总会带上默认 workspace。
    session = await probe.driver_required.session(model=READ_MODEL, tools=["Read"])
    assert session.workspace is None, session.workspace

    await session.chat("read the marker")
    result = _result(session, "r_cwd")
    assert result.data["tool_success"] is True, result.data
    assert str(result.data["tool_result"]).endswith("\nfrom gateway cwd"), result.data
    assert str(probe.env.root / "marker.txt") in str(result.data["tool_result"]), (
        result.data
    )
