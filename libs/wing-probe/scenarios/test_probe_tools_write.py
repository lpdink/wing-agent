"""Write 工具场景：写入目标政策、旧内容读取失败、错误面与无残留。

被守的语义（`tools/builtin/write.py` + `tools/internal/write_target.py` +
`tools/internal/io_errors.py`）：

- **覆盖**既有文件的旧内容读不出来时（二进制 / 非法 UTF-8）不失败：``old_text=None``
  （前端按"全新增"渲染）、行数按 0 计——"旧内容读不出"不是"写不进去"；
- **写入目标政策**（与 Edit 共用 `resolve_write_target`）：符号链接写穿到真实目标
  （链接目标父目录不存在 → ``No such file or directory``）、非常规文件**就地写**
  （原子替换会把设备节点换掉）、既有但不可写的常规文件拒绝（只读位拦不住 rename）；
- **错误面**逐类独立：只读 → ``Permission denied``、目录 → ``Is a directory``、
  父路径是文件 → ``Not a directory``、路径含 NUL 字节 → ``write: error writing …``
  （非 OSError 也不逃逸成异常）；失败时**目标目录零残留**（tmp 被丢弃）；
- 父目录自动创建（新建深路径不需要先 mkdir）；
- 绝对路径与相对路径同一套解析。

断言面：事件时间线（工具回执 + `diff_content` 的 old/new）、workspace 文件清单与内容、
权限位。
"""

from __future__ import annotations

import stat

import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
WRITE_MODEL = "probe/tools-write-policy"

NEW_TEXT = "replacement line\n"

#: 二进制旧内容（非法 UTF-8）：覆盖时旧内容读不出，但写入必须成功。
BINARY_OLD = b"\xff\xfe\x00\x01binary"

#: 落盘清单里不该出现的中间文件（原子写的 tmp 形态）。
TMP_MARKER = ".tmp."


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


@pytest.mark.probe_env(models=[WRITE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_write_target_policy_and_error_wording(probe: Probe) -> None:
    """七个 Write：二进制覆盖、就地写、链接悬空、只读 / 目录 / 父路径是文件的拒绝、深路径新建。

    WHEN workspace 预置二进制文件、只读文件、目录、`/dev/null` 指向的设备节点、
    悬空符号链接与"父路径是文件"的路径，剧本一次发出这些 Write
    THEN 成功项内容/回执/diff 对上（二进制覆盖的 `old_text=None`、设备节点与原目标
    都被真的写入）；失败项文案逐类对得上（Permission denied / Is a directory /
    No such file or directory / Not a directory），且 workspace 清单里没有任何
    `.tmp.` 残留、只读文件与符号链接形态原样。
    """
    probe.register(
        WRITE_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Write", {"path": "binary.bin", "content": NEW_TEXT}, id="w_binary"
                ),
                ToolCall(
                    "Write", {"path": "/dev/null", "content": NEW_TEXT}, id="w_dev"
                ),
                ToolCall(
                    "Write", {"path": "gone.txt", "content": NEW_TEXT}, id="w_dangling"
                ),
                ToolCall("Write", {"path": "readonly.txt", "content": "x"}, id="w_ro"),
                ToolCall("Write", {"path": "adir", "content": "x"}, id="w_dir"),
                ToolCall(
                    "Write",
                    {"path": "plain.txt/child.txt", "content": "x"},
                    id="w_under_file",
                ),
                ToolCall(
                    "Write",
                    {"path": "nested/deep/note.txt", "content": "deep\n"},
                    id="w_nested",
                ),
                ToolCall(
                    "Write",
                    {"path": str(probe.workspace / "absolute.txt"), "content": "abs\n"},
                    id="w_absolute",
                ),
                ToolCall(
                    "Write", {"path": "bad\u0000name.txt", "content": "x"}, id="w_nul"
                ),
                ToolCall("Write", {"path": "/", "content": "x"}, id="w_root"),
                ToolCall(
                    "Write", {"path": "sealed/new.txt", "content": "x"}, id="w_sealed"
                ),
            ]
        ),
        Turn.of(text="write batch"),
    )

    (probe.workspace / "binary.bin").write_bytes(BINARY_OLD)
    readonly = probe.workspace / "readonly.txt"
    readonly.write_text("keep me\n", encoding="utf-8")
    readonly.chmod(0o444)
    (probe.workspace / "adir").mkdir()
    (probe.workspace / "plain.txt").write_text("i am a file\n", encoding="utf-8")
    (probe.workspace / "gone.txt").symlink_to(probe.workspace / "missing-dir" / "t.txt")
    sealed = probe.workspace / "sealed"
    sealed.mkdir()
    sealed.chmod(0o500)

    session = await probe.session(model=WRITE_MODEL, tools=["Write"])
    await session.chat("write all the things")

    root = str(probe.workspace)
    # ── 二进制旧内容：覆盖成功、old_text=None、行数按 0 计 ──
    assert _text(session, "w_binary") == (
        f"write: ok (overwritten)\n  0 → 1 lines, {len(NEW_TEXT.encode())} bytes"
    ), _text(session, "w_binary")
    assert (probe.workspace / "binary.bin").read_text(encoding="utf-8") == NEW_TEXT
    binary_diffs = [
        event
        for event in session.watch.events(type="diff_content")
        if event.data["path"] == f"{root}/binary.bin"
    ]
    assert len(binary_diffs) == 1, [event.data for event in binary_diffs]
    # 线上形状：null 不写字段（old_text 缺席 = 全新增），空字符串照写。
    assert "old_text" not in binary_diffs[0].data, binary_diffs[0].data
    assert binary_diffs[0].data["new_text"] == NEW_TEXT, binary_diffs[0].data

    # ── 非常规文件（/dev/null）：就地写，回执按"已存在、0 行旧内容"报告 ──
    assert _text(session, "w_dev") == (
        f"write: ok (overwritten)\n  0 → 1 lines, {len(NEW_TEXT.encode())} bytes"
    ), _text(session, "w_dev")
    dev_diffs = [
        event
        for event in session.watch.events(type="diff_content")
        if event.data["path"] == "/dev/null"
    ]
    # 既有但内容为空 → 旧内容是空串（不是 None：文件确实存在过）。
    assert dev_diffs[0].data["old_text"] == "", dev_diffs[0].data

    # ── 失败面：逐类文案 ──
    assert _error(session, "w_dangling") == (
        f"write: cannot write '{root}/gone.txt': No such file or directory"
    )
    assert _error(session, "w_ro") == (
        f"write: cannot write '{root}/readonly.txt': Permission denied"
    )
    assert _error(session, "w_dir") == (
        f"write: cannot write '{root}/adir': Is a directory"
    )
    assert _error(session, "w_under_file") == (
        f"write: cannot write '{root}/plain.txt/child.txt': Not a directory"
    )

    # ── 只读目录下建文件：权限被拒（tmp 也建不出来，且不留残留）──
    assert _error(session, "w_sealed") == (
        f"write: cannot write '{root}/sealed/new.txt': Permission denied"
    )

    # ── 文件系统根（"/"）：归类为 Is a directory，不泄漏 tmp 名的实现细节 ──
    root_error = _error(session, "w_root")
    assert root_error == "write: cannot write '/': Is a directory", root_error

    # ── 路径里出现 NUL 字节（模型给的非法路径）：ToolError，不炸轮次 ──
    nul_error = _error(session, "w_nul")
    assert nul_error.startswith("write: error writing '"), nul_error
    assert "embedded null character in path" in nul_error, nul_error

    # ── 新路径 / 绝对路径：父目录自动创建，回执是 created 形状 ──
    assert _text(session, "w_nested") == "write: ok (created)\n  1 lines, 5 bytes", (
        _text(session, "w_nested")
    )
    assert probe.files_of(session).read_text("nested/deep/note.txt") == "deep\n"
    assert _text(session, "w_absolute") == "write: ok (created)\n  1 lines, 4 bytes", (
        _text(session, "w_absolute")
    )
    assert (probe.workspace / "absolute.txt").read_text(encoding="utf-8") == "abs\n"

    # ── 失败不留痕：没有 tmp 残留，只读文件与链接形态原样 ──
    leftovers = [name for name in probe.files.paths() if TMP_MARKER in name]
    assert leftovers == [], leftovers
    assert readonly.read_text(encoding="utf-8") == "keep me\n"
    assert stat.S_IMODE(readonly.stat().st_mode) == 0o444
    assert (probe.workspace / "gone.txt").is_symlink()
    assert sorted(p.name for p in (probe.workspace / "adir").iterdir()) == []
    session.watch.assert_never("error")
    sealed.chmod(0o700)
    readonly.chmod(0o644)
