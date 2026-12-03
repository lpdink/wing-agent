"""SDK 标准工具（Bash/Read/Write/Edit/Glob/Grep）经真网关的整机契约。

`wing_sdk.tools.register_standard_tools()` 把六个标准工具绑到一个 workspace 上注册给
网关——它们是"外部宿主的工具箱"，模型看到的是注册声明的 schema，执行的是宿主进程里
的真实 shell / 文件 / ripgrep 操作。断言锚在三面：LLM 请求体里的工具声明、WS 上的
`tool_call_result`（逐字结果文案）、workspace 里的文件字节。

三个用例：

- ``test_file_tools_write_read_edit_roundtrip``：Write（新建 / 覆盖 / 目标目录）、
  Read（全量 / offset+limit+行号 / 负 offset / 越界 / 空文件 / 二进制 / latin-1 /
  目录 / 不存在）、Edit（唯一替换 / replace_all / 多处匹配拒绝 / 未命中 / 无此文件）
  的结果文案与文件效果；工具声明与 `register_standard_tools` 的 parameters 表一致。
- ``test_search_tools_glob_and_grep_modes``：Glob 的 mtime 倒序、100 条上限与截断尾注、
  无匹配 / 目录不存在；Grep 的三种 output_mode、大小写不敏感、glob 过滤、head_limit
  截断、单文件目标（不带路径前缀）、`.ignore` 是否生效（respect_gitignore）、无匹配。
- ``test_bash_output_and_sandbox_guards``：Bash 把 stdout / stderr / 退出码拼进结果，
  超时杀掉整棵进程树（不是挂满 timeout）、工作目录不可用时给出错误文案；路径类工具
  拒绝逃逸 workspace（相对 `..` 与绝对路径两条）。
"""

from __future__ import annotations

import asyncio
import time

import pytest
from wing_sdk import ToolHost
from wing_sdk.tools import register_standard_tools
from wing_sdk.tools.bash import bash

from wing_probe import Probe, Session, ToolCall, Turn

FILE_MODEL = "probe/sdk-std-files"
SEARCH_MODEL = "probe/sdk-std-search"
BASH_MODEL = "probe/sdk-std-bash"

#: 注册用的 client_id（= 工具命名空间）。
CLIENT_ID = "sdktools"

#: 六个标准工具的名字（与 `register_standard_tools` 的注册表逐字一致）。
STD_TOOLS = ("Bash", "Read", "Write", "Edit", "Glob", "Grep")

TURN_WITHIN = 60.0
REGISTRATION_TIMEOUT = 30.0


def make_host(probe: Probe, workspace: str | None = None) -> ToolHost:
    """一个注册了六个标准工具的宿主（workspace 绑定到会话目录）。"""
    host = ToolHost(CLIENT_ID, probe.env.gateway_url)
    register_standard_tools(host, workspace=workspace or str(probe.workspace))
    return host


def tool_refs(*names: str) -> list[str]:
    return [f"{CLIENT_ID}.{name}" for name in (names or STD_TOOLS)]


async def start_host(host: ToolHost) -> asyncio.Task[None]:
    """把 `run()` 起成任务并等到注册完成。"""
    task = asyncio.create_task(host.run())
    await asyncio.wait_for(host.ready.wait(), REGISTRATION_TIMEOUT)
    return task


async def stop_host(task: asyncio.Task[None]) -> None:
    task.cancel()
    await asyncio.gather(task, return_exceptions=True)


def results_of(session: Session) -> dict[str, dict]:
    """本轮全部 `tool_call_result`，按剧本里给的 call id 索引（完成顺序无关）。"""
    return {
        event.data["tool_call_id"]: event.data
        for event in session.watch.events(type="tool_call_result")
    }


def tool_of(session: Session, call_id: str) -> str:
    """某次结果的工具名（事件自带，断言消息里用得上）。"""
    for event in session.watch.events(type="tool_call"):
        if event.data["tool_call_id"] == call_id:
            return str(event.data["tool_name"])
    raise AssertionError(f"no tool_call event for {call_id}")


@pytest.mark.probe_env(models=[FILE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_file_tools_write_read_edit_roundtrip(probe: Probe) -> None:
    """Write / Read / Edit 的结果文案与文件效果（含每个错误分支）。"""
    host = make_host(probe)
    task = await start_host(host)
    try:
        probe.register(
            FILE_MODEL,
            Turn.of(
                tool_calls=[
                    ToolCall(
                        "Write",
                        {"path": "notes/a.txt", "content": "alpha\nbeta\ngamma\n"},
                        id="w-a",
                    ),
                    ToolCall(
                        "Write",
                        {"path": "b.txt", "content": "alpha\nalpha\nbeta\n"},
                        id="w-b",
                    ),
                    ToolCall(
                        "Write",
                        {"path": "c.txt", "content": "one\ntwo\nthree\n"},
                        id="w-c",
                    ),
                    ToolCall(
                        "Write", {"path": "d.txt", "content": "x\nx\nx\n"}, id="w-d"
                    ),
                    ToolCall(
                        "Write", {"path": "empty.txt", "content": ""}, id="w-empty"
                    ),
                    ToolCall(
                        "Write",
                        {"path": "over.txt", "content": "first\n"},
                        id="w-over-1",
                    ),
                    # 二进制 / latin-1 / 目录素材只能靠 shell 造（Write 只写 utf-8 文本）。
                    ToolCall(
                        "Bash",
                        {
                            "command": (
                                "mkdir -p sub && "
                                "printf 'a\\0b' > bin.dat && "
                                "printf 'caf\\351\\n' > latin1.txt"
                            )
                        },
                        id="bash-setup",
                    ),
                ]
            ),
            Turn.of(
                tool_calls=[
                    ToolCall(
                        "Write",
                        {"path": "over.txt", "content": "second\n"},
                        id="w-over-2",
                    ),
                    ToolCall("Write", {"path": "sub", "content": "nope"}, id="w-dir"),
                    ToolCall("Read", {"path": "notes/a.txt"}, id="r-plain"),
                    ToolCall(
                        "Read",
                        {
                            "path": "notes/a.txt",
                            "offset": 2,
                            "limit": 1,
                            "line_numbers": True,
                        },
                        id="r-seg",
                    ),
                    ToolCall("Read", {"path": "notes/a.txt", "offset": 5}, id="r-eof"),
                    ToolCall("Read", {"path": "notes/a.txt", "offset": -1}, id="r-neg"),
                    ToolCall("Read", {"path": "empty.txt"}, id="r-empty"),
                    ToolCall("Read", {"path": "bin.dat"}, id="r-bin"),
                    ToolCall("Read", {"path": "latin1.txt"}, id="r-latin"),
                    ToolCall("Read", {"path": "sub"}, id="r-dir"),
                    ToolCall("Read", {"path": "nope.txt"}, id="r-missing"),
                    ToolCall("Read", {"path": "../outside.txt"}, id="r-escape"),
                    ToolCall(
                        "Edit",
                        {"path": "c.txt", "old_string": "two", "new_string": "TWO"},
                        id="e-c",
                    ),
                    ToolCall(
                        "Edit",
                        {
                            "path": "d.txt",
                            "old_string": "x",
                            "new_string": "y",
                            "replace_all": True,
                        },
                        id="e-d",
                    ),
                    # 「多处匹配但没给 replace_all」与下面的 Read 都不改文件（早退），同轮安全。
                    ToolCall(
                        "Edit",
                        {"path": "b.txt", "old_string": "alpha", "new_string": "A"},
                        id="e-multi",
                    ),
                    ToolCall(
                        "Edit",
                        {"path": "nope.txt", "old_string": "a", "new_string": "b"},
                        id="e-missing",
                    ),
                    ToolCall(
                        "Edit",
                        {"path": "c.txt", "old_string": "zzz", "new_string": "b"},
                        id="e-absent",
                    ),
                    ToolCall("Read", {"path": "b.txt"}, id="r-b-after"),
                    ToolCall("Read", {"path": "c.txt"}, id="r-c-after"),
                    ToolCall("Read", {"path": "d.txt"}, id="r-d-after"),
                ]
            ),
            Turn.of(text="files done"),
        )
        session = await probe.session(model=FILE_MODEL, tools=tool_refs(), yolo=True)
        turn_result = await session.chat(
            "build, read and edit the tree", within=TURN_WITHIN
        )
        assert turn_result.data["subtype"] == "success", turn_result.data
        session.watch.assert_never("error")
        res = results_of(session)
        assert res["w-a"]["tool_result"] == "write: ok (created)\n  3 lines, 17 bytes"
        assert (
            res["w-empty"]["tool_result"] == "write: ok (created)\n  0 lines, 0 bytes"
        )
        assert res["bash-setup"]["tool_result"] == "exit code: 0"

        # ── Write ───────────────────────────────────────────────
        assert (
            res["w-over-2"]["tool_result"]
            == "write: ok (overwritten)\n  1 lines, 7 bytes"
        )
        assert res["w-over-2"]["tool_success"] is True
        assert (
            res["w-dir"]["tool_result"] == "write: cannot write 'sub': Is a directory"
        )

        # ── Read ────────────────────────────────────────────────
        assert res["r-plain"]["tool_result"] == (
            "[file: notes/a.txt | lines 1-3/3 | utf-8 | mtime {}]\nalpha\nbeta\ngamma"
        ).format(_mtime(probe, "notes/a.txt"))
        assert res["r-seg"]["tool_result"] == (
            "[file: notes/a.txt | lines 2-2/3 | utf-8 | mtime {}]\n2→beta\n[... 1 more lines]"
        ).format(_mtime(probe, "notes/a.txt"))
        assert res["r-eof"]["tool_result"] == (
            "[file: notes/a.txt | offset 5 beyond EOF (3 lines) | utf-8 | mtime {}]"
        ).format(_mtime(probe, "notes/a.txt"))
        assert res["r-neg"]["tool_result"].endswith("]\ngamma"), res["r-neg"]
        assert res["r-empty"]["tool_result"] == "[file: empty.txt | empty | utf-8]"
        assert res["r-latin"]["tool_result"].endswith("]\ncafé"), res["r-latin"]
        assert "| latin-1 |" in res["r-latin"]["tool_result"], res["r-latin"]
        assert res["r-bin"]["tool_result"].startswith(
            "read_file: bin.dat: Binary file ("
        )
        assert res["r-dir"]["tool_result"] == "read_file: sub: Is a directory"
        assert res["r-missing"]["tool_result"] == "read_file: nope.txt: No such file"
        # 逃逸 workspace 是工具错误（is_error 帧），不是"读到了"。
        assert res["r-escape"]["tool_success"] is False
        assert (
            res["r-escape"]["tool_result"] == "path escapes workspace: ../outside.txt"
        )

        # ── Edit ────────────────────────────────────────────────
        assert res["e-c"]["tool_result"] == (
            "edit: ok @ line 2\n  replaced: 1 → 1 lines\n  file: 3 → 3 lines"
        )
        assert res["e-d"]["tool_result"] == (
            "edit: ok (3 replacements)\n  file: 3 → 3 lines"
        )
        assert res["e-multi"]["tool_result"] == (
            "edit: old_string found 2 times in b.txt (use replace_all=True)"
        )
        assert res["e-multi"]["tool_success"] is True
        assert res["e-missing"]["tool_result"] == "edit: nope.txt: No such file"
        assert res["e-absent"]["tool_result"] == "edit: old_string not found in c.txt"
        assert res["r-b-after"]["tool_result"].endswith("]\nalpha\nalpha\nbeta")
        assert res["r-c-after"]["tool_result"].endswith("]\none\nTWO\nthree")
        assert res["r-d-after"]["tool_result"].endswith("]\ny\ny\ny")

        # ── workspace 字节 ───────────────────────────────────────
        probe.files.assert_content("c.txt", equals="one\nTWO\nthree\n")
        probe.files.assert_content("d.txt", equals="y\ny\ny\n")
        probe.files.assert_content("b.txt", equals="alpha\nalpha\nbeta\n")
        probe.files.assert_content("over.txt", equals="second\n")

        # ── 工具声明（模型看到的就是 `register_standard_tools` 的参数表）──────
        schemas = {
            tool["function"]["name"]: tool["function"]
            for tool in probe.request(FILE_MODEL, 0).body["tools"]
        }
        assert sorted(schemas) == sorted(STD_TOOLS), sorted(schemas)
        read_params = schemas["Read"]["parameters"]
        assert read_params == {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to read."},
                "offset": {
                    "type": "integer",
                    "description": "Line number to start from (1-based). Negative counts "
                    "from end (-1 = last line).",
                    "default": 1,
                },
                "limit": {
                    "type": "integer",
                    "description": "Number of lines to read (capped at 2000).",
                    "default": 2000,
                },
                "line_numbers": {
                    "type": "boolean",
                    "description": "Prefix each line with its line number.",
                    "default": False,
                },
            },
            "required": ["path"],
        }, read_params
        grep_params = schemas["Grep"]["parameters"]
        assert sorted(grep_params["properties"]) == [
            "context",
            "glob",
            "head_limit",
            "i",
            "output_mode",
            "path",
            "pattern",
            "respect_gitignore",
        ], sorted(grep_params["properties"])
        assert grep_params["required"] == ["pattern"]
        assert (
            grep_params["properties"]["output_mode"]["default"] == "files_with_matches"
        )
        assert grep_params["properties"]["context"]["default"] == 0
    finally:
        await stop_host(task)


@pytest.mark.probe_env(models=[SEARCH_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_search_tools_glob_and_grep_modes(probe: Probe) -> None:
    """Glob 的排序 / 截断 / 空结果与 Grep 的三种模式、过滤与截断。"""
    host = make_host(probe)
    task = await start_host(host)
    try:
        probe.register(
            SEARCH_MODEL,
            Turn.of(
                tool_calls=[
                    # mtime 由 `touch -t` 钉死：Glob 的"最新在前"才是可断言的合同。
                    ToolCall(
                        "Bash",
                        {
                            "command": (
                                "mkdir -p order many sub2 && "
                                "printf a > order/old.txt && "
                                "printf b > order/mid.txt && "
                                "printf c > order/new.txt && "
                                "touch -t 202001010000 order/old.txt && "
                                "touch -t 202101010000 order/mid.txt && "
                                "touch -t 202201010000 order/new.txt && "
                                "for i in $(seq 1 105); do printf x > many/f$i.txt; done && "
                                "printf 'alpha\\n' > tool.py && "
                                "printf 'before\\nalpha\\nafter\\n' > ctx.txt && "
                                "printf 'alpha\\n' > sub2/keep.txt && "
                                "printf 'alpha\\n' > sub2/ignored.txt && "
                                "printf 'ignored.txt\\n' > sub2/.ignore"
                            )
                        },
                        id="setup",
                    )
                ]
            ),
            Turn.of(
                tool_calls=[
                    ToolCall("Glob", {"pattern": "order/*.txt"}, id="g-order"),
                    ToolCall(
                        "Glob",
                        {"pattern": "many/*.txt", "respect_gitignore": False},
                        id="g-many",
                    ),
                    ToolCall("Glob", {"pattern": "*.nomatch"}, id="g-nomatch"),
                    ToolCall(
                        "Glob", {"pattern": "*.txt", "path": "nope"}, id="g-baddir"
                    ),
                    ToolCall("Grep", {"pattern": "alpha"}, id="gr-fwm"),
                    ToolCall(
                        "Grep",
                        {"pattern": "alpha", "respect_gitignore": False},
                        id="gr-fwm-all",
                    ),
                    ToolCall(
                        "Grep",
                        {"pattern": "alpha", "output_mode": "count"},
                        id="gr-count",
                    ),
                    ToolCall(
                        "Grep",
                        {"pattern": "alpha", "output_mode": "content"},
                        id="gr-content",
                    ),
                    ToolCall(
                        "Grep",
                        {"pattern": "alpha", "output_mode": "content", "context": 1},
                        id="gr-ctx",
                    ),
                    ToolCall("Grep", {"pattern": "ALPHA", "i": True}, id="gr-i"),
                    ToolCall(
                        "Grep", {"pattern": "alpha", "glob": "*.py"}, id="gr-glob"
                    ),
                    ToolCall(
                        "Grep",
                        {"pattern": "alpha", "output_mode": "content", "head_limit": 1},
                        id="gr-head",
                    ),
                    ToolCall("Grep", {"pattern": "zzzz"}, id="gr-nomatch"),
                    ToolCall(
                        "Grep",
                        {
                            "pattern": "alpha",
                            "path": "ctx.txt",
                            "output_mode": "content",
                        },
                        id="gr-file",
                    ),
                    ToolCall(
                        "Grep", {"pattern": "alpha", "path": "nope"}, id="gr-missing"
                    ),
                ]
            ),
            Turn.of(text="search done"),
        )
        session = await probe.session(model=SEARCH_MODEL, tools=tool_refs(), yolo=True)
        result = await session.chat(
            "build the tree, then search it", within=TURN_WITHIN
        )
        assert result.data["subtype"] == "success", result.data
        session.watch.assert_never("error")
        res = results_of(session)

        # ── Glob ────────────────────────────────────────────────
        assert (
            res["g-order"]["tool_result"]
            == "order/new.txt\norder/mid.txt\norder/old.txt"
        )
        many = res["g-many"]["tool_result"].splitlines()
        assert len(many) == 101, len(many)
        assert many[-1] == "[... 5 more files]", many[-1]
        assert many[0] == "many/f105.txt", many[:3]
        assert res["g-nomatch"]["tool_result"] == "glob: no matches found"
        assert res["g-baddir"]["tool_result"] == "glob: nope: No such directory"

        # ── Grep ────────────────────────────────────────────────
        # `rg` 的 `--glob` 过滤会让 ignore 规则失效，所以 Glob 的 respect_gitignore 在这里
        # 不可观测；Grep 默认不带 `--glob`，`sub2/.ignore` 因此真的会把 ignored.txt 藏起来。
        assert set(res["gr-fwm"]["tool_result"].splitlines()) == {
            "./ctx.txt",
            "./sub2/keep.txt",
            "./tool.py",
        }, res["gr-fwm"]["tool_result"]
        assert set(res["gr-fwm-all"]["tool_result"].splitlines()) == {
            "./ctx.txt",
            "./sub2/ignored.txt",
            "./sub2/keep.txt",
            "./tool.py",
        }, res["gr-fwm-all"]["tool_result"]
        assert set(res["gr-count"]["tool_result"].splitlines()) == {
            "./ctx.txt:1",
            "./sub2/keep.txt:1",
            "./tool.py:1",
        }, res["gr-count"]["tool_result"]
        assert set(res["gr-content"]["tool_result"].splitlines()) == {
            "./ctx.txt:2:alpha",
            "./sub2/keep.txt:1:alpha",
            "./tool.py:1:alpha",
        }, res["gr-content"]["tool_result"]
        ctx_lines = res["gr-ctx"]["tool_result"].splitlines()
        assert set(ctx_lines) == {
            "./ctx.txt-1-before",
            "./ctx.txt:2:alpha",
            "./ctx.txt-3-after",
            "./sub2/keep.txt:1:alpha",
            "./tool.py:1:alpha",
            "--",
        }, ctx_lines
        # 组间分隔符：每个文件一组（context 行的前缀是 `-`，匹配行是 `:`）。
        assert ctx_lines.count("--") == 2, ctx_lines
        assert ctx_lines.index("./ctx.txt-1-before") + 1 == ctx_lines.index(
            "./ctx.txt:2:alpha"
        ), ctx_lines
        assert set(res["gr-i"]["tool_result"].splitlines()) == {
            "./ctx.txt",
            "./sub2/keep.txt",
            "./tool.py",
        }, res["gr-i"]["tool_result"]
        assert res["gr-glob"]["tool_result"] == "./tool.py"
        head = res["gr-head"]["tool_result"].splitlines()
        assert len(head) == 2, head
        assert head[1].startswith("[... ") and head[1].endswith(" more results]"), head
        assert res["gr-nomatch"]["tool_result"] == "grep: no matches found"
        # 单文件目标：rg 不打印文件名前缀。
        assert res["gr-file"]["tool_result"] == "2:alpha"
        assert (
            res["gr-missing"]["tool_result"] == "grep: nope: No such file or directory"
        )
    finally:
        await stop_host(task)


@pytest.mark.probe_env(models=[BASH_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_bash_output_and_sandbox_guards(probe: Probe) -> None:
    """Bash 的输出信封 / 超时杀树；路径类工具拒绝逃逸 workspace。"""

    async def broken_bash(command: str, timeout: int = 30) -> str:
        """Run a command in a directory that does not exist."""
        return await bash(
            command, timeout=timeout, _workspace=str(probe.workspace / "gone")
        )

    host = ToolHost(CLIENT_ID, probe.env.gateway_url)
    register_standard_tools(host, workspace=str(probe.workspace))
    host.tool(name="BashBroken")(broken_bash)

    task = await start_host(host)
    try:
        probe.register(
            BASH_MODEL,
            Turn.of(
                tool_calls=[
                    ToolCall(
                        "Bash",
                        {
                            "command": "printf 'stdout-line\\n'; printf 'stderr-line\\n' >&2; exit 3"
                        },
                        id="b-io",
                    ),
                    ToolCall("Bash", {"command": "true"}, id="b-quiet"),
                    ToolCall(
                        "Bash", {"command": "sleep 30", "timeout": 1}, id="b-timeout"
                    ),
                    ToolCall("BashBroken", {"command": "echo hi"}, id="b-nowhere"),
                    ToolCall("Read", {"path": "../secret.txt"}, id="r-escape-rel"),
                    ToolCall("Read", {"path": "/etc/hosts"}, id="r-escape-abs"),
                ]
            ),
            Turn.of(text="shell done"),
        )
        session = await probe.session(
            model=BASH_MODEL, tools=[*tool_refs(), f"{CLIENT_ID}.BashBroken"], yolo=True
        )
        started = time.monotonic()
        result = await session.chat("run the shell probes", within=TURN_WITHIN)
        elapsed = time.monotonic() - started
        assert result.data["subtype"] == "success", result.data
        res = results_of(session)

        assert res["b-io"]["tool_result"] == (
            "stdout-line\n[stderr]\nstderr-line\nexit code: 3"
        )
        assert res["b-quiet"]["tool_result"] == "exit code: 0"
        # 超时：杀掉整棵进程树并立刻回结果——不是等满 `sleep 30`。
        assert res["b-timeout"]["tool_result"] == (
            "exit code: -1 (timeout after 1s)\ncommand timed out"
        )
        assert res["b-timeout"]["tool_success"] is True, res["b-timeout"]
        assert elapsed < 25.0, f"超时路径挂满了 sleep 30（{elapsed:.1f}s）"
        assert res["b-nowhere"]["tool_result"].startswith("exit code: -1\nerror: ")
        assert "No such file or directory" in res["b-nowhere"]["tool_result"]

        for call_id, path in (
            ("r-escape-rel", "../secret.txt"),
            ("r-escape-abs", "/etc/hosts"),
        ):
            assert res[call_id]["tool_success"] is False, res[call_id]
            assert res[call_id]["tool_result"] == f"path escapes workspace: {path}"
            assert tool_of(session, call_id) == "Read"
    finally:
        await stop_host(task)


def _mtime(probe: Probe, relative: str) -> int:
    """Read 结果头里的 mtime（整秒）——从盘上现取，不假设写入时刻。"""
    return int((probe.workspace / relative).stat().st_mtime)
