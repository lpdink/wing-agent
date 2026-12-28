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
- **错误面**：缺文件、目录、非常规文件和打开期权限被拒各有独立文案；
- **原子替换**：同轮 Read / Write 的 Read 回执来自一个完整版本，下一轮读到写入结果；
- 相对路径按会话 workspace 解析，绝对路径原样使用；
- **大文件不冻结网关**：``Read`` 的扫描跑在扫描线程池里（不在事件循环线程上），
  另一会话的流式帧在 Read 窗口内照常到达（见文件末尾的 stall 场景：断言口径是
  帧计数，不是毫秒比值）；
- **两条模型可见的上限**：> 64 MiB 的文件被字节闸门拒绝（逐字文案 + 可照抄的
  ``sed -n`` / ``Grep`` 指引），> 1 MiB 的单行在行内标注截断（行数与 ``total`` 仍
  是真实值）。

断言面：事件时间线（`tool_call_result` 的模型可见回执 + success 标记）、workspace 文件。
"""

from __future__ import annotations

import asyncio
import os
import re
import shlex
from datetime import datetime
from pathlib import Path

import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
READ_MODEL = "probe/tools-read"
READ_STALL_MODEL = "probe/tools-read-stall"
READ_STREAM_MODEL = "probe/tools-read-stream"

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
    权限被拒的文件，剧本一次发出十余个 Read 调用，另读一个设备文件
    THEN 每个文本回执都对上分段区间、总行数、编码和截断标记；越界、二进制、缺文件、
    目录、非常规文件和打开期权限被拒均有对应回执。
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
                ToolCall(
                    "Read",
                    {
                        "path": "boundary.txt",
                        "offset": 2,
                        "limit": 2,
                        "line_numbers": True,
                    },
                    id="read_boundary",
                ),
                ToolCall("Read", {"path": "pic.png"}, id="read_png_bytes"),
                ToolCall("Read", {"path": "blob"}, id="read_blob"),
                ToolCall("Read", {"path": "locked.txt"}, id="read_locked"),
                ToolCall("Read", {"path": "/dev/null"}, id="read_device"),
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
    # U+2028 starts at the last byte of a scan block in both Go (64 KiB) and Python (1 MiB).
    (probe.workspace / "boundary.txt").write_bytes(
        b"x" * ((1 << 20) - 1) + "\u2028café\r\ntail\nlast".encode("utf-8")
    )
    (probe.workspace / "pic.png").write_bytes(PNG_WITH_NUL)
    (probe.workspace / "blob").write_bytes(BLOB_WITH_NUL)
    locked = probe.workspace / "locked.txt"
    locked.write_text("secret\n", encoding="utf-8")
    locked.chmod(0o444 if os.geteuid() == 0 else 0o000)

    session = await probe.session(model=READ_MODEL, tools=["Read"])
    await session.chat("read everything")

    root = str(probe.workspace)
    # ── 错误面：缺文件 / 目录 / 非常规文件 / 打开期权限被拒 ──
    assert _error(session, "read_missing") == (
        f"read_file: {root}/missing.txt: No such file"
    )
    assert _error(session, "read_dir") == f"read_file: {root}/adir: Is a directory"
    assert _error(session, "read_device") == "read_file: /dev/null: Not a regular file"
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
    boundary = _text(session, "read_boundary")
    assert re.fullmatch(
        rf"\[file: {re.escape(root)}/boundary\.txt \| lines 2-3/4 \| utf-8 \| {DTYPE}\]"
        rf"\n2→café\n3→tail\n\[\.\.\. 1 more lines\]",
        boundary,
    ), boundary[:120]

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


@pytest.mark.skipif(
    os.name != "posix", reason="atomic replacement of open files on POSIX"
)
@pytest.mark.probe_env(models=[READ_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_and_write_in_the_same_turn_return_complete_versions(
    probe: Probe,
) -> None:
    path = probe.workspace / "tail.txt"
    path.write_text("A1\nA2\nA3\nA4\nA5\nA6\n", encoding="utf-8")
    os.utime(path, (1700000000, 1700000000))
    new_text = "B1\nB2\n"
    read_args = {"path": path.name, "offset": -2}
    probe.register(
        READ_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Read", read_args, id="read_same_turn"),
                ToolCall("Write", {"path": path.name, "content": new_text}, id="write"),
            ]
        ),
        Turn.of(text="read and write"),
        Turn.of(tool_calls=[ToolCall("Read", read_args, id="read_next_turn")]),
        Turn.of(text="read the result"),
    )

    session = await probe.session(model=READ_MODEL, tools=["Read", "Write"])
    await session.chat("read the tail and replace the file")
    assert _text(session, "write") == "write: ok (overwritten)\n  6 → 2 lines, 6 bytes"
    assert path.read_text(encoding="utf-8") == new_text
    old_receipt = f"[file: {path} | lines 5-6/6 | utf-8 | mtime 1700000000]\nA5\nA6"
    new_receipt = f"[file: {path} | lines 1-2/2 | utf-8 | mtime {int(path.stat().st_mtime)}]\nB1\nB2"
    assert _text(session, "read_same_turn") in (old_receipt, new_receipt)

    await session.chat("read the tail after replacement")
    assert _text(session, "read_next_turn") == new_receipt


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


#: 大文件语料：32 MB、~180 字节一行（≈ 180k 行）—— Read 只取前 20 行。
#: 32 MB 而不是 12 MB：流式扫描很快（本机 ~2 MB/ms），文件小了窗口就只有几毫秒，
#: 三次窗口的帧计数会被 CI 的调度间隙吃掉。
BIG_LINE = (
    "2026-12-15 00:00:00 - INFO - [sid] - wing/agent/react_loop.py:314 - "
    "run with uuid='xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx' parent_uuid=None "
    "role='user' ts='2026-12-15T00:00:00.000000' \n"
)
BIG_BYTES = 32 * 1024 * 1024
BIG_LINES_PER_BLOCK = 512
READ_ROUNDS = 3

#: 3000 帧至少持续约 6 s，给 CI 上三次 Read 和轮间调度留足余量。
STREAM_CHUNK = 4
STREAM_TEXT = "x" * (3000 * STREAM_CHUNK)
STREAM_DELAY = 0.002

#: 发第一轮 Read 之前先让 B 流这么久：窗口要落在流的中间，不能踩在流的起点上。
SETTLE_SECONDS = 0.2


def _write_big_log(workspace: Path) -> int:
    """在 workspace 里铺 32 MB 日志，返回真实行数。"""
    block = BIG_LINE * BIG_LINES_PER_BLOCK
    with open(workspace / "big.log", "w", encoding="utf-8") as f:
        written = 0
        while written < BIG_BYTES:
            f.write(block)
            written += len(block)
    return written // len(BIG_LINE)


def _ts(event: Event) -> datetime:
    """网关侧的事件创建时刻（本地 naive ISO，µs 精度）。"""
    return datetime.fromisoformat(event.data["created_at"])


def _texts_between(events: list[Event], start: datetime, end: datetime) -> int:
    """``created_at`` 落在 ``[start, end]`` 里的帧数。"""
    return sum(start <= _ts(event) <= end for event in events)


def _read_windows(reader: Session, total_lines: int) -> list[tuple[datetime, datetime]]:
    """每一轮 Read 的窗口（``tool_call.created_at`` → ``tool_call_result.created_at``）。

    顺带逐轮核对回执：头部 ``lines 1-20/TOTAL`` 是真实行数、正文正好 20 行。
    """
    calls = {
        str(event.data["tool_call_id"]): event
        for event in reader.watch.events("tool_call")
        if event.data["tool_name"] == "Read"
    }
    results = {
        str(event.data["tool_call_id"]): event
        for event in reader.watch.events("tool_call_result")
        if event.data["tool_name"] == "Read"
    }
    assert calls.keys() == results.keys(), (sorted(calls), sorted(results))
    windows: list[tuple[datetime, datetime]] = []
    for call_id, call in calls.items():
        result = results[call_id]
        assert result.data["tool_success"] is True, result.data
        text = str(result.data["tool_result"])
        lines = text.split("\n")
        assert f"| lines 1-20/{total_lines} |" in lines[0], lines[0]
        assert len(lines) == 1 + 20 + 1, len(lines)
        # 截断标记的计数同样是真实总行数（`total` 与窗口无关）。
        assert lines[-1] == f"[... {total_lines - 20} more lines]", lines[-1]
        windows.append((_ts(call), _ts(result)))
    return sorted(windows)


@pytest.mark.probe_env(models=[READ_STALL_MODEL, READ_STREAM_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_large_read_window_keeps_another_session_streaming(
    probe: Probe,
) -> None:
    """A 连读三次 32 MB 文件的前 20 行期间，B 的流式帧照常到达（破坏态恒为 0 帧）。

    WHEN 会话 B 每 2 ms 吐一帧 ``text``，会话 A 在 B 流到中途时发三次
    ``Read(offset=1, limit=20)``（每次扫完 32 MB、回执 20 行）
    THEN 三次 Read 窗口内 B 的帧数合计不少于「整条流平均帧率 × 窗口总时长」的
    四分之一（且至少 1 帧），且每次回执的头部 ``lines 1-20/TOTAL`` 都是真实行数。

    **断言口径是计数，不是毫秒比值**（与 `test_search_does_not_stall_streaming.py`
    同一条 CI 教训：对上百个间隔取极值再比中位数是极值统计，CI 的 CPU 争用会把
    它放大成误报）。破坏态（把整趟扫描放回事件循环）的 0 是结构性的：循环被按住
    时没有任何 ``await`` 能回来，网关根本发不出 ``text`` 事件。
    """
    total_lines = _write_big_log(probe.workspace)
    probe.register(
        READ_STALL_MODEL,
        *[
            turn
            for round_index in range(READ_ROUNDS)
            for turn in (
                Turn.of(
                    tool_calls=[
                        ToolCall(
                            "Read",
                            {"path": "big.log", "offset": 1, "limit": 20},
                            id=f"read_big_{round_index}",
                        )
                    ]
                ),
                Turn.of(text=f"read {round_index}"),
            )
        ],
    )
    probe.register(
        READ_STREAM_MODEL,
        Turn.of(text=STREAM_TEXT, chunk=STREAM_CHUNK, delay=STREAM_DELAY),
    )

    streamer = await probe.session(model=READ_STREAM_MODEL)
    reader = await probe.session(model=READ_STALL_MODEL, tools=["Read"])

    # B 先起流：等到第一帧 text 真的到了再往下走（窗口不能是空转）。
    stream_turn = asyncio.create_task(streamer.chat("stream something"))
    await streamer.watch.expect("text", within=15)
    await asyncio.sleep(SETTLE_SECONDS)

    for round_index in range(READ_ROUNDS):
        await reader.chat(f"read the big log ({round_index})", within=60)
    assert (await stream_turn).data["subtype"] == "success"

    windows = _read_windows(reader, total_lines)
    assert len(windows) == READ_ROUNDS, windows

    texts = streamer.watch.events("text")
    assert texts, "夹具自检失败：B 一帧 text 都没有"
    first, last = _ts(texts[0]), _ts(texts[-1])
    # 夹具自检：B 的流必须盖住全部窗口——窗口落在流的起点之前 / 流尾之后时，
    # 窗口里的 0 帧说明不了任何事。
    assert first <= windows[0][0] and last >= windows[-1][1], (
        "夹具自检失败：B 的流没有盖住全部 Read 窗口"
        f"（流 {first.isoformat()} → {last.isoformat()}，"
        f"窗口 {windows[0][0].isoformat()} → {windows[-1][1].isoformat()}）"
    )

    span_ms = (last - first).total_seconds() * 1000
    rate = len(texts) / span_ms
    window_ms = sum((end - start).total_seconds() * 1000 for start, end in windows)
    expected = rate * window_ms
    counted = [_texts_between(texts, start, end) for start, end in windows]
    inside = sum(counted)

    print(
        f"DEBUG inside={inside} expected={expected:.1f} window_ms={window_ms:.1f} counted={counted} rate={rate:.3f}"
    )
    assert inside >= max(1, expected / 4), (
        f"Read 期间另一会话停流了：{window_ms:.1f} ms 的窗口（{len(windows)} 次）里"
        f" B 只有 {inside} 帧 text（逐次 {counted}；整条流的平均帧率 {rate:.3f} 帧/ms"
        f" → 窗口内应有 ~{expected:.1f} 帧）"
    )


#: 单行上限（1 MiB）——模型可见的两条行为变更之一（另一条是 64 MiB 闸门）。
MAX_LINE_BYTES = 1 << 20
LONG_LINE_CHARS = 2 * MAX_LINE_BYTES


def _write_over_gate_log(workspace: Path) -> Path:
    """铺一个**恰好** 65 MiB 的文本日志（8 字节一行，整除闸门上限）。"""
    path = workspace / "over-gate.log"
    block = "line123\n" * 65536  # 512 KiB
    with open(path, "w", encoding="utf-8") as f:
        for _ in range(65 * 1024 * 1024 // len(block)):
            f.write(block)
    assert path.stat().st_size == 65 * 1024 * 1024, path.stat().st_size
    return path


@pytest.mark.probe_env(models=[READ_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_gate_and_line_cap_are_model_visible(probe: Probe) -> None:
    """闸门与单行上限的**模型可见**文案在真网关上逐字对得上。

    WHEN workspace 里有一个 65 MiB 的文本日志（> 64 MiB 闸门）和一个 2 MiB 单行的
    文件（> 1 MiB 单行上限）
    THEN 前者以闸门文案失败（实际大小 / 上限 / ``sed -n`` 与 ``Grep`` 指引，路径
    按 shell 引用），后者只回一行、行尾带 ``… [line truncated: +N chars over
    MAX_LINE_BYTES]``，且 ``lines 1-2/2`` 的 ``total`` 仍是真实行数。
    """
    probe.register(
        READ_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Read", {"path": "over-gate.log"}, id="read_over_gate"),
                ToolCall(
                    "Read", {"path": "long-line.log", "limit": 5}, id="read_long_line"
                ),
            ]
        ),
        Turn.of(text="read limits"),
    )
    _write_over_gate_log(probe.workspace)
    (probe.workspace / "long-line.log").write_text(
        "y" * LONG_LINE_CHARS + "\ntail\n", encoding="utf-8"
    )

    session = await probe.session(model=READ_MODEL, tools=["Read"])
    await session.chat("read the big ones")

    over_gate = probe.workspace / "over-gate.log"
    quoted = shlex.quote(str(over_gate))
    assert _error(session, "read_over_gate") == (
        f"read_file: {over_gate}: 65.0 MB exceeds the 64.0 MB read gate "
        f"(MAX_READ_BYTES).\n"
        f"Read a slice instead, e.g.: sed -n '1,20p' {quoted}\n"
        f"or grep it: Grep with pattern=... path={quoted}"
    )

    long_line = _text(session, "read_long_line")
    header, body = long_line.split("\n", 1)
    assert header.split(" | ")[1] == "lines 1-2/2", header
    assert body.split("\n") == [
        "y"
        * MAX_LINE_BYTES
        + f"… [line truncated: +{LONG_LINE_CHARS - MAX_LINE_BYTES} chars "
        "over MAX_LINE_BYTES]",
        "tail",
    ], body[:120]
    session.watch.assert_never("error")
