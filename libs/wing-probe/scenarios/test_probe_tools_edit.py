"""Edit 工具场景：错误面 + `replace_all` 的 diff 窗口语义。

被守的语义（`tools/builtin/edit.py` + `tools/internal/diff_window.py`）：

- **错误面**逐类独立：缺文件 / 目录 / `old_string` 为空 / 找不到（空文件与非空文件
  文案不同：后者贴出前三行）/ 多处匹配（按非重叠匹配计数，列出前 5 个行号并提示 `replace_all`）；
- **`replace_all`**：回执报替换次数与文件行数变化；`diff_content` **每个匹配位置一条**
  事件（同一 `tool_call_id`、从左到右），每条只带「改动行 ± 3 行上下文」的窗口，
  `old_start_line` / `new_start_line` 是窗口在各自版本里的绝对起始行（文件边界处裁剪，
  不补空行）；连续删除的新侧窗口可以共享起始行，仍各发一条事件；
- **单处替换**：回执 `edit: ok @ line N`，窗口同样是 ±3 行裁剪（贴在文件头 / 尾时
  裁到边界）；
- **跨行匹配**：窗口按整行展开（匹配从行中开始也算整行）。

断言面：事件时间线（工具回执 + `diff_content` 逐字段）、workspace 文件内容。
"""

from __future__ import annotations

import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
EDIT_MODEL = "probe/tools-edit-window"

#: 单处替换的素材：7 行，便于看清 ±3 行裁剪。
STORY = "line one\nline two\nline three\nline four\nline five\nline six\nline seven\n"

#: `replace_all` 素材：`item` 出现在第 1 / 3 / 5 行（窗口左右都能裁到文件边界）。
MARKS = "alpha item\nbeta\ngamma item\ndelta\nepsilon item\nzeta\n"

#: 跨行匹配素材。
MULTILINE = "alpha\nbeta\ngamma\ndelta\n"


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


def _diffs(session: Session, path: str) -> list[dict]:
    return [
        event.data
        for event in session.watch.events(type="diff_content")
        if event.data["path"] == path
    ]


@pytest.mark.probe_env(models=[EDIT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_edit_errors_and_diff_window_math(probe: Probe) -> None:
    """覆盖六类错误面与 `replace_all`、连续删除、单处和跨行的窗口形状。

    WHEN workspace 预置多份素材文件，剧本一次发出这些 Edit
    THEN 错误类回执逐字对上，多处匹配的总数和前 5 个行号采用非重叠匹配；
    AND `replace_all` 产出 3 条 diff（左→右），窗口在文件头 / 尾按 ±3 行裁剪且
    `old_start_line` / `new_start_line` 是绝对行号；单处替换的行号与窗口对得上；
    连续删除保留新侧起点相同的两条窗口，跨行匹配按整行展开。
    """
    probe.register(
        EDIT_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Edit",
                    {
                        "path": "marks.txt",
                        "old_string": "item",
                        "new_string": "thing",
                        "replace_all": True,
                    },
                    id="e_replace_all",
                ),
                ToolCall(
                    "Edit",
                    {
                        "path": "cut.txt",
                        "old_string": "x\n",
                        "new_string": "",
                        "replace_all": True,
                    },
                    id="e_delete_adjacent",
                ),
                ToolCall(
                    "Edit",
                    {"path": "story.txt", "old_string": "absent", "new_string": "x"},
                    id="e_not_found",
                ),
                ToolCall(
                    "Edit",
                    {"path": "blank.txt", "old_string": "x", "new_string": "y"},
                    id="e_empty_file",
                ),
                ToolCall(
                    "Edit",
                    {"path": "ambig.txt", "old_string": "line", "new_string": "row"},
                    id="e_ambiguous",
                ),
                ToolCall(
                    "Edit",
                    {"path": "overlap.txt", "old_string": "aa", "new_string": "x"},
                    id="e_overlap",
                ),
                ToolCall(
                    "Edit",
                    {"path": "story2.txt", "old_string": "", "new_string": "y"},
                    id="e_empty_old",
                ),
                ToolCall(
                    "Edit",
                    {"path": "nope.txt", "old_string": "a", "new_string": "b"},
                    id="e_missing",
                ),
                ToolCall(
                    "Edit",
                    {"path": "adir", "old_string": "a", "new_string": "b"},
                    id="e_dir",
                ),
                ToolCall(
                    "Edit",
                    {
                        "path": "story3.txt",
                        "old_string": "line three",
                        "new_string": "LINE THREE",
                    },
                    id="e_single",
                ),
                ToolCall(
                    "Edit",
                    {
                        "path": "story4.txt",
                        "old_string": "line seven",
                        "new_string": "SEVEN",
                    },
                    id="e_tail",
                ),
                ToolCall(
                    "Edit",
                    {
                        "path": "multi.txt",
                        "old_string": "beta\ngamma",
                        "new_string": "BETA\nGAMMA",
                    },
                    id="e_multiline",
                ),
            ]
        ),
        Turn.of(text="edit batch"),
    )

    root = str(probe.workspace)
    (probe.workspace / "marks.txt").write_text(MARKS, encoding="utf-8")
    (probe.workspace / "cut.txt").write_text(
        "a\nb\nc\nd\nx\nx\ntail\n", encoding="utf-8"
    )
    for name in ("story.txt", "story2.txt", "story3.txt", "story4.txt", "ambig.txt"):
        (probe.workspace / name).write_text(STORY, encoding="utf-8")
    overlap_path = probe.workspace / "overlap.txt"
    overlap = b"aaa\nskip\naaaa\n"
    overlap_path.write_bytes(overlap)
    (probe.workspace / "blank.txt").write_text("", encoding="utf-8")
    (probe.workspace / "adir").mkdir()
    (probe.workspace / "multi.txt").write_text(MULTILINE, encoding="utf-8")

    session = await probe.session(model=EDIT_MODEL, tools=["Edit"])
    await session.chat("edit all the files")

    # ── replace_all：3 条窗口，从左到右，边界裁剪 ──
    assert _text(session, "e_replace_all") == (
        "edit: ok (3 replacements)\n  file: 6 → 6 lines"
    ), _text(session, "e_replace_all")
    assert (probe.workspace / "marks.txt").read_text(encoding="utf-8") == (
        "alpha thing\nbeta\ngamma thing\ndelta\nepsilon thing\nzeta\n"
    )
    marks = _diffs(session, f"{root}/marks.txt")
    assert [
        (window["old_start_line"], window["new_start_line"]) for window in marks
    ] == [(1, 1), (1, 1), (2, 2)], marks
    assert [window["tool_call_id"] for window in marks] == ["e_replace_all"] * 3, marks
    # 第一处（第 1 行）窗口 = 第 1-4 行（头部裁剪，不补空行）
    assert marks[0]["old_text"] == "alpha item\nbeta\ngamma item\ndelta", marks[0]
    assert marks[0]["new_text"] == "alpha thing\nbeta\ngamma thing\ndelta", marks[0]
    # 第三处（第 5 行）窗口 = 第 2-6 行
    assert marks[2]["old_text"] == "beta\ngamma item\ndelta\nepsilon item\nzeta", marks[
        2
    ]

    assert (probe.workspace / "cut.txt").read_text(
        encoding="utf-8"
    ) == "a\nb\nc\nd\ntail\n"
    cuts = _diffs(session, f"{root}/cut.txt")
    assert [
        (window["old_start_line"], window["new_start_line"]) for window in cuts
    ] == [(2, 2), (3, 2)], cuts
    assert [window["tool_call_id"] for window in cuts] == ["e_delete_adjacent"] * 2, (
        cuts
    )
    assert [window["new_text"] for window in cuts] == ["b\nc\nd\ntail"] * 2, cuts

    # ── 错误面 ──
    assert _error(session, "e_not_found") == (
        "edit: old_string not found in 7 lines\n"
        "file starts with:\nline one\nline two\nline three"
    )
    assert (
        _error(session, "e_empty_file") == "edit: old_string not found (file is empty)"
    )
    assert _error(session, "e_ambiguous") == (
        "edit: ambiguous (7 matches) at lines: 1, 2, 3, 4, 5 — use replace_all=True"
    )
    assert (probe.workspace / "ambig.txt").read_bytes() == STORY.encode()
    assert not _diffs(session, f"{root}/ambig.txt")
    assert _error(session, "e_overlap") == (
        "edit: ambiguous (3 matches) at lines: 1, 3, 3 — use replace_all=True"
    )
    assert overlap_path.read_bytes() == overlap
    assert not _diffs(session, str(overlap_path))
    assert _error(session, "e_empty_old") == "edit: old_string cannot be empty"
    assert _error(session, "e_missing") == f"edit: {root}/nope.txt: No such file"
    assert _error(session, "e_dir") == f"edit: {root}/adir: Is a directory"

    # ── 单处替换：行号 + 窗口（头部裁剪） ──
    assert _text(session, "e_single") == (
        "edit: ok @ line 3\n  replaced: 1 → 1 lines\n  file: 7 → 7 lines"
    ), _text(session, "e_single")
    single = _diffs(session, f"{root}/story3.txt")
    assert len(single) == 1, single
    assert single[0]["old_start_line"] == 1, single[0]
    assert single[0]["old_text"] == "\n".join(
        ["line one", "line two", "line three", "line four", "line five", "line six"]
    ), single[0]
    assert "LINE THREE" in single[0]["new_text"], single[0]

    # ── 末尾替换：窗口尾部裁剪到文件末 ──
    assert _text(session, "e_tail") == (
        "edit: ok @ line 7\n  replaced: 1 → 1 lines\n  file: 7 → 7 lines"
    ), _text(session, "e_tail")
    tail = _diffs(session, f"{root}/story4.txt")
    assert tail[0]["old_start_line"] == 4, tail[0]
    assert tail[0]["old_text"] == "line four\nline five\nline six\nline seven", tail[0]

    # ── 跨行匹配：窗口按整行展开 ──
    multiline = _diffs(session, f"{root}/multi.txt")
    assert len(multiline) == 1, multiline
    assert multiline[0]["old_start_line"] == 1, multiline[0]
    assert multiline[0]["old_text"] == "alpha\nbeta\ngamma\ndelta", multiline[0]
    assert _text(session, "e_multiline") == (
        "edit: ok @ line 2\n  replaced: 2 → 2 lines\n  file: 4 → 4 lines"
    ), _text(session, "e_multiline")
    session.watch.assert_never("error")
