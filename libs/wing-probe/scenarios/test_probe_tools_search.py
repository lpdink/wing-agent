"""Grep / Glob 工具场景：三种输出模式、忽略规则、截断与错误面。

被守的语义（`tools/builtin/grep.py` / `glob.py` / `internal/rg.py`）：

- **Grep 的三种 `output_mode`**：`files_with_matches`（裸路径）、`count`（`文件: 次数`）、
  `content`（`文件:行:正文`）；目录搜索剥掉 ripgrep 的 ``./`` 前缀，单文件搜索补回文件名
  ——模型据此定位；
- `-i` / `--glob` / `-C<context>` 只是透传，但**形状**必须对上（含上下文行时正文里带
  ``-`` 分隔符）；
- **忽略规则**：默认尊重 `.ignore` / `.gitignore`，`respect_gitignore=False` 时透传
  `--no-ignore`（同一个文件由此出现 / 消失）；
- **上限**：`head_limit` 超限追加 ``[... truncated at N results]``，Glob 超过 100 个文件
  追加 ``[... N more files]``；
- **失败面**：路径不存在 → `ToolError`（带路径原文）；非法正则 → `grep: invalid regex: …`；
  无匹配不是错误（``glob: no matches found`` / ``grep: no matches found``）；
- **Glob 排序**：按 mtime 倒序（新→旧）；绝对路径参数与相对路径等价。

断言面：事件时间线（`tool_call_result` 的模型可见回执 + success 标记）。
"""

from __future__ import annotations

import os

import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
SEARCH_MODEL = "probe/tools-search"

#: 预置文件（内容刻意让三种 output_mode 的形状都能对上）。
FILES: dict[str, str] = {
    "alpha.txt": "alpha\nbeta\nalpha again\n",
    "notes.md": "ALPHA in markdown\n",
    "sub/deep.txt": "deep alpha\n",
    "ignored.txt": "alpha but ignored\n",
}
IGNORE_RULE = "ignored.txt\n"

NO_MATCH_GREP = "grep: no matches found"
NO_MATCH_GLOB = "glob: no matches found"


def _result(session: Session, call_id: str) -> Event:
    """按 call_id 取工具结果事件（同轮并发的调用顺序不定）。"""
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


def _seed(probe: Probe) -> None:
    for name, content in FILES.items():
        target = probe.workspace / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")
    (probe.workspace / ".ignore").write_text(IGNORE_RULE, encoding="utf-8")


@pytest.mark.probe_env(models=[SEARCH_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_grep_output_modes_and_ignore_rules(probe: Probe) -> None:
    """Grep 的三种模式 + 忽略规则 + 上限 + 错误面，逐条对上模型可见回执。

    WHEN workspace 预置 4 个文件（其中一个被 `.ignore` 排除）并连发三批 Grep
    THEN 目录搜索剥 ``./``、单文件搜索补文件名、count 形状为 ``文件: 次数``、
    content 形状为 ``文件:行:正文``；`-i` 命中大写、`--glob` 只看 markdown、
    `-C 1` 带上下文行；`respect_gitignore=False` 让被忽略的文件出现；
    非法正则报 ``invalid regex``、无匹配不是错误、`head_limit` 超限带截断标记。
    """
    probe.register(
        SEARCH_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Grep", {"pattern": "alpha"}, id="grep_files"),
                ToolCall(
                    "Grep",
                    {"pattern": "alpha", "output_mode": "count"},
                    id="grep_count",
                ),
                ToolCall(
                    "Grep",
                    {"pattern": "alpha", "output_mode": "content"},
                    id="grep_content",
                ),
                ToolCall(
                    "Grep",
                    {
                        "pattern": "beta",
                        "path": "alpha.txt",
                        "output_mode": "content",
                    },
                    id="grep_one_content",
                ),
                ToolCall(
                    "Grep",
                    {"pattern": "alpha", "path": "alpha.txt", "output_mode": "count"},
                    id="grep_one_count",
                ),
                ToolCall("Grep", {"pattern": "nothing-here"}, id="grep_none"),
            ]
        ),
        Turn.of(text="grep batch one"),
        Turn.of(
            tool_calls=[
                ToolCall("Grep", {"pattern": "[unclosed"}, id="grep_bad_regex"),
                ToolCall(
                    "Grep",
                    {"pattern": "alpha", "head_limit": 2, "output_mode": "content"},
                    id="grep_truncated",
                ),
                ToolCall(
                    "Grep",
                    {"pattern": "ALPHA", "glob": "*.md"},
                    id="grep_glob_md",
                ),
                ToolCall(
                    "Grep",
                    {
                        "pattern": "alpha",
                        "path": "alpha.txt",
                        "output_mode": "content",
                        "context": 1,
                    },
                    id="grep_context",
                ),
                ToolCall("Grep", {"pattern": "alpha", "i": True}, id="grep_icase"),
                ToolCall(
                    "Grep",
                    {"pattern": "ignored", "respect_gitignore": False},
                    id="grep_no_ignore",
                ),
            ]
        ),
        Turn.of(text="grep batch two"),
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Grep",
                    {"pattern": "alpha", "path": "missing-dir"},
                    id="grep_no_path",
                ),
                ToolCall(
                    "Grep",
                    {"pattern": "alpha", "path": "missing.txt"},
                    id="grep_no_file",
                ),
            ]
        ),
        Turn.of(text="grep batch three"),
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Grep",
                    {"pattern": "alpha", "output_mode": "count"},
                    id="grep_locked",
                )
            ]
        ),
        Turn.of(text="grep batch four"),
        Turn.of(
            tool_calls=[
                ToolCall("Glob", {"pattern": "**/*.txt"}, id="glob_all"),
                ToolCall("Glob", {"pattern": "*.nope"}, id="glob_none"),
                ToolCall(
                    "Glob", {"pattern": "**/*.txt", "path": "nope"}, id="glob_no_dir"
                ),
                ToolCall(
                    "Glob",
                    {"pattern": "**/*.txt", "respect_gitignore": False},
                    id="glob_no_ignore",
                ),
            ]
        ),
        Turn.of(text="glob batch"),
    )

    _seed(probe)
    session = await probe.session(model=SEARCH_MODEL, tools=["Grep", "Glob"])

    # ── 第一批：三种输出模式（目录 + 单文件）与无匹配 ──
    await session.chat("search the workspace")
    files_mode = _text(session, "grep_files")
    assert set(files_mode.splitlines()) == {
        "alpha.txt",
        "sub/deep.txt",
    }, files_mode
    assert "ignored.txt" not in files_mode, files_mode

    assert set(_text(session, "grep_count").splitlines()) == {
        "alpha.txt: 2",
        "sub/deep.txt: 1",
    }, _text(session, "grep_count")
    assert set(_text(session, "grep_content").splitlines()) == {
        "alpha.txt:1:alpha",
        "alpha.txt:3:alpha again",
        "sub/deep.txt:1:deep alpha",
    }, _text(session, "grep_content")
    # 单文件：补回文件名（rg 单文件模式只吐 ``行:正文``）
    assert _text(session, "grep_one_content") == "alpha.txt:2:beta", _text(
        session, "grep_one_content"
    )
    assert _text(session, "grep_one_count") == "alpha.txt: 2", _text(
        session, "grep_one_count"
    )
    assert _text(session, "grep_none") == NO_MATCH_GREP

    # ── 第二批：正则错误 / 截断 / 过滤 / 上下文 / 大小写 / 忽略规则 ──
    await session.chat("search with options")
    bad = _result(session, "grep_bad_regex")
    assert bad.data["tool_success"] is False, bad.data
    assert bad.data["tool_result"].startswith("grep: invalid regex:"), bad.data

    truncated = _text(session, "grep_truncated")
    assert truncated.endswith("[... truncated at 2 results]"), truncated
    assert len(truncated.splitlines()) == 3, truncated

    assert _text(session, "grep_glob_md") == "notes.md", _text(session, "grep_glob_md")

    with_context = _text(session, "grep_context")
    assert with_context.splitlines() == [
        "alpha.txt:1:alpha",
        "alpha.txt:2-beta",
        "alpha.txt:3:alpha again",
    ], with_context

    assert "alpha.txt" in _text(session, "grep_icase"), _text(session, "grep_icase")
    # 默认规则下 `ignored.txt` 被 `.ignore` 排除；`--no-ignore` 才看得见。
    # ``.ignore`` 自己也被 `--no-ignore` 一起扫到（正文里就有这个文件名）。
    assert set(_text(session, "grep_no_ignore").splitlines()) == {
        "ignored.txt",
        ".ignore",
    }, _text(session, "grep_no_ignore")

    # ── 第三批：路径不存在（目录 / 文件两种形状都算同一个错误面）──
    await session.chat("search missing paths")
    for call_id, needle in (
        ("grep_no_path", "missing-dir"),
        ("grep_no_file", "missing.txt"),
    ):
        missing = _result(session, call_id)
        assert missing.data["tool_success"] is False, missing.data
        assert missing.data["tool_result"] == (
            f"grep: {needle}: No such file or directory"
        ), missing.data

    # ── 第四批：Glob 的匹配 / 无匹配 / 目录不存在 / 忽略规则 ──
    # ── 树里有不可读目录：ripgrep 退出码 2（它已经打印了命中的文件）──
    locked_dir = probe.workspace / "locked-dir"
    locked_dir.mkdir()
    (locked_dir / "inside.txt").write_text("alpha\n", encoding="utf-8")
    locked_dir.chmod(0o000)
    await session.chat("search a tree with an unreadable directory")
    unreadable = _result(session, "grep_locked")
    assert unreadable.data["tool_success"] is False, unreadable.data
    assert str(unreadable.data["tool_result"]).startswith("grep: error: "), (
        unreadable.data
    )
    assert "Permission denied" in str(unreadable.data["tool_result"]), unreadable.data
    locked_dir.chmod(0o755)

    await session.chat("list files")
    # 正向 `--glob` 是白名单：ripgrep 的忽略规则对命中白名单的文件不再生效
    # （`ignored.txt` 因此出现在 Glob 里；Grep 不带 `--glob` 时按忽略规则排除）。
    listed = _text(session, "glob_all").splitlines()
    assert {"alpha.txt", "sub/deep.txt"} <= set(listed), listed
    assert "notes.md" not in listed, listed
    assert _text(session, "glob_none") == NO_MATCH_GLOB

    no_dir = _result(session, "glob_no_dir")
    assert no_dir.data["tool_success"] is False, no_dir.data
    assert no_dir.data["tool_result"] == "glob: nope: No such directory", no_dir.data

    no_ignore_listed = _text(session, "glob_no_ignore").splitlines()
    assert "ignored.txt" in no_ignore_listed, no_ignore_listed
    assert set(no_ignore_listed) == set(listed), no_ignore_listed
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[SEARCH_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_glob_orders_by_mtime_caps_at_hundred_and_accepts_absolute(
    probe: Probe,
) -> None:
    """Glob 的排序（mtime 倒序）、100 个文件上限与绝对路径参数。

    WHEN workspace 预置三个 mtime 递增的 `.log` 文件与 105 个 `.dat` 文件
    THEN `**/*.log` 按新→旧列出（排序是回执的一部分）；`**/*.dat` 只给前 100 个
    并追加 ``[... 5 more files]``；绝对路径参数与相对路径给出同一份清单。
    """
    probe.register(
        SEARCH_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Glob", {"pattern": "**/*.log"}, id="glob_mtime"),
                ToolCall("Glob", {"pattern": "**/*.dat"}, id="glob_capped"),
                ToolCall(
                    "Glob",
                    {"pattern": "**/*.log", "path": str(probe.workspace)},
                    id="glob_absolute",
                ),
            ]
        ),
        Turn.of(text="listed"),
    )

    # mtime：old < middle < new（显式设置，不靠创建顺序）。
    for offset, name in ((1000, "old.log"), (2000, "middle.log"), (3000, "new.log")):
        target = probe.workspace / name
        target.write_text(name, encoding="utf-8")
        os.utime(target, (offset, offset))
    for index in range(105):
        (probe.workspace / f"bulk-{index:03d}.dat").write_text("", encoding="utf-8")

    session = await probe.session(model=SEARCH_MODEL, tools=["Glob"])
    await session.chat("list logs and bulk files")

    assert _text(session, "glob_mtime").splitlines() == [
        "new.log",
        "middle.log",
        "old.log",
    ], _text(session, "glob_mtime")

    capped = _text(session, "glob_capped").splitlines()
    assert len(capped) == 101, capped
    assert capped[-1] == "[... 5 more files]", capped[-1]

    assert _text(session, "glob_absolute") == _text(session, "glob_mtime")


@pytest.mark.probe_env(
    models=[SEARCH_MODEL], env_overrides={"PATH": "/nonexistent-probe-bin"}
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_search_tools_report_a_missing_ripgrep(probe: Probe) -> None:
    """ripgrep 不在 PATH 上：Glob / Grep 报同一条可自纠的安装提示，不炸轮次。

    WHEN 网关进程的 PATH 里没有 ``rg``
    THEN Grep / Glob 都返回 ``ToolError("ripgrep (rg) not found. Please install ripgrep.")``
    （`tool_success=false`），轮次照常收尾。
    """
    probe.register(
        SEARCH_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Grep", {"pattern": "alpha"}, id="grep_no_rg"),
                ToolCall("Glob", {"pattern": "**/*.txt"}, id="glob_no_rg"),
            ]
        ),
        Turn.of(text="reported"),
    )
    session = await probe.session(model=SEARCH_MODEL, tools=["Grep", "Glob"])
    await session.chat("search without ripgrep")

    expected = "ripgrep (rg) not found. Please install ripgrep."
    for call_id in ("grep_no_rg", "glob_no_rg"):
        missing = _result(session, call_id)
        assert missing.data["tool_success"] is False, missing.data
        assert missing.data["tool_result"] == expected, missing.data
    session.watch.assert_never("error")
