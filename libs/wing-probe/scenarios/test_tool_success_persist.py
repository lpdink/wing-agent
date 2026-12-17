"""工具结果成功位的落盘（``Message.tool_success``）。

被守的语义（`schema/message.py` + `agent/tool_executor.py` + `agent/react_loop.py`）：
一次工具调用成功与否是**落盘的事实**，不是只存在于进程内事件里的瞬时信息——
水合 / 重启之后仍要知道"这次 Read 到底读没读到"。三态：``true`` 成功、
``false`` 失败或未执行、键缺席 = 未知（该键缺席的旧记录）。

断言面：``history.jsonl``（独立解析的原始记录）、恢复后的 HTTP 详情与 WS 快照、
假 Provider 留档的**请求体**（请求体省略该字段）及 rewind 的复制行。
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from wing_probe import (
    HISTORY_FILE,
    Probe,
    Session,
    ToolCall,
    Turn,
    assert_rewind_transition,
)

from _session_helpers import evict, midjoin_snapshot

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
PERSIST_MODEL = "probe/tool-success-persist"
LEGACY_MODEL = "probe/tool-success-legacy"

#: workspace 里真实存在的文件（成功 Read 的输入）。
PRESENT_FILE = "present.txt"
PRESENT_TEXT = "hello from the workspace\n"

#: 不存在的路径（Read 抛 ToolError → 失败位 false 的真实来源）。
MISSING_FILE = "missing.txt"

#: 未注册的工具名（执行器短路："Error: unknown tool: ..."）。
UNKNOWN_TOOL = "FlyToTheMoon"

#: 三轮收尾文本（各不相同：后面按正文定位"紧跟在某条 tool 消息之后"的节点）。
REPLY_OK = "read the present file"
REPLY_FAILED = "the second read failed"
REPLY_DONE = "all done"

_MISSING = object()


def _tool_records(probe: Probe, session: Session) -> list[dict]:
    """落盘的 tool 记录（原始记录，不经任何派生补齐）。"""
    return [r for r in probe.history(session).messages() if r["role"] == "tool"]


def _assert_projected_tool_results(messages: list[dict], records: list[dict]) -> None:
    tools = [message for message in messages if message["role"] == "tool"]
    assert len(tools) == len(records), tools
    by_id = {record["tool_call_id"]: record for record in records}
    assert {tool["tool_call_id"] for tool in tools} == by_id.keys(), tools
    for tool in tools:
        stored = by_id[tool["tool_call_id"]]
        if "tool_success" in stored:
            assert tool["tool_success"] is stored["tool_success"], tool
        else:
            assert "tool_success" not in tool, tool
        assert tool["content"] == stored["content"], tool
    assert all("tool_success" not in msg for msg in messages if msg["role"] != "tool")


def _reply_after(probe: Probe, session: Session, content: str) -> dict:
    """正文等于 ``content`` 的 assistant 记录（用它当 rewind 目标）。"""
    for record in probe.history(session).messages():
        if record["role"] == "assistant" and record.get("content") == content:
            return record
    raise AssertionError(f"no assistant reply with content {content!r}")


def _drop_success_bits(session_dir: Path) -> int:
    """抹掉 history.jsonl 里每条记录的 ``tool_success``（模拟该字段之前落盘的记录）。

    只动这一个键：链拓扑、正文、ts 全部逐字保留，文件仍是同一个 jsonl 形状。
    """
    path = session_dir / HISTORY_FILE
    dropped = 0
    lines: list[str] = []
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        record = json.loads(line)
        if record.pop("tool_success", _MISSING) is not _MISSING:
            dropped += 1
        lines.append(json.dumps(record, ensure_ascii=False))
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return dropped


def _carries_key(node: Any, key: str) -> bool:
    """请求体里是否出现该**键**（递归只看 dict 键——正文 / 路径里的同名子串不算，
    probe 的 tmp 目录名本身就可能带上场景函数名）。"""
    if isinstance(node, dict):
        return key in node or any(_carries_key(value, key) for value in node.values())
    if isinstance(node, list):
        return any(_carries_key(value, key) for value in node)
    return False


@pytest.mark.probe_env(models=[PERSIST_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_tool_success_persists_across_release_and_resume(probe: Probe) -> None:
    """三种结果落盘为 ``true/false/false``；逐出再水合后仍是三态；请求体不带它。

    WHEN 三轮各发一个调用：存在的文件 Read / 不存在的文件 Read / 未注册工具
    THEN 三条 tool 记录依次是 ``True`` / ``False`` / ``False``（``false`` 照写，
    缺席只可能是"未知"）；后续请求体（user / assistant / tool 三类消息都在）里
    搜不到该键；``release`` + ``resume`` 之后三态不变，且把成功那条 tool 消息
    复制成新链尖时复制行仍带 ``true``（水合**读回**了值，不只是文件没被改）。
    """
    probe.register(
        PERSIST_MODEL,
        Turn.of(tool_calls=[ToolCall("Read", {"path": PRESENT_FILE})]),
        Turn.of(text=REPLY_OK),
        Turn.of(tool_calls=[ToolCall("Read", {"path": MISSING_FILE})]),
        Turn.of(text=REPLY_FAILED),
        Turn.of(tool_calls=[ToolCall(UNKNOWN_TOOL, {"target": "moon"})]),
        Turn.of(text=REPLY_DONE),
    )
    session = await probe.session(model=PERSIST_MODEL)
    (probe.workspace / PRESENT_FILE).write_text(PRESENT_TEXT, encoding="utf-8")

    for prompt in (
        "read the present file",
        "read the missing file",
        "call a tool that does not exist",
    ):
        result = await session.chat(prompt)
        assert result.data["subtype"] == "success", result.data

    # ── 落盘：三态 ──
    tools = _tool_records(probe, session)
    assert [r.get("tool_success") for r in tools] == [True, False, False], tools
    assert all("tool_success" in r for r in tools), tools  # false 照写，不是缺席
    assert PRESENT_TEXT.strip() in tools[0]["content"], tools[0]
    assert str(probe.workspace / MISSING_FILE) in tools[1]["content"], tools[1]
    assert f"unknown tool: {UNKNOWN_TOOL}" in tools[2]["content"], tools[2]

    # ── 请求体：三类消息都不带该键 ──
    follow_up = probe.request(PERSIST_MODEL, 1).body
    roles = {message["role"] for message in follow_up["messages"]}
    assert {"user", "assistant", "tool"} <= roles, roles
    assert all("tool_success" not in message for message in follow_up["messages"])
    assert not _carries_key(follow_up, "tool_success"), follow_up["messages"]

    # ── 逐出 + 水合：磁盘不动，三态仍在 ──
    await evict(probe, session.session_id)
    resumed = await probe.resume(session.session_id)
    after_resume = _tool_records(probe, resumed)
    assert [r.get("tool_success") for r in after_resume] == [True, False, False], (
        after_resume
    )
    _assert_projected_tool_results((await resumed.get())["messages"], after_resume)
    async with midjoin_snapshot(probe, resumed.session_id) as snapshot:
        _assert_projected_tool_results(snapshot["messages"], after_resume)

    # ── 读回证据：把 tool 消息复制成新链尖（读盘 → 模型 → 再落盘） ──
    # rewind 复制目标消息的最近 Message 祖先 → 目标取紧跟该 tool 消息的 assistant
    # 回复。两次：失败的那条与成功的那条各走一遍（三态里的两个显式值都覆盖）。
    for reply, expected in ((REPLY_FAILED, False), (REPLY_OK, True)):
        before = probe.history(resumed)
        target_uuid = _reply_after(probe, resumed, reply)["uuid"]
        await resumed.rewind(target_uuid)
        after = probe.history(resumed)
        material = assert_rewind_transition(before, after, target_uuid)
        assert material["mode"] == "copy", material
        copy = after.by_uuid[material["copy_uuid"]]
        assert copy["role"] == "tool", copy
        assert copy["tool_success"] is expected, copy


@pytest.mark.probe_env(models=[LEGACY_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_legacy_tool_record_reads_back_unknown(probe: Probe) -> None:
    """老记录（没有该键）读回 ``None``：复制行不凭空写回一个值，也不写 null。

    WHEN 一条正常落盘的成功 tool 记录的 ``tool_success`` 被抹掉（= 该字段之前
    落盘的记录形态），会话被逐出后重新水合
    THEN 会话照常加载（不变量自动检查），把那条 tool 消息复制成新链尖时复制行
    里**没有**这个键——未知就是未知，不被猜成 ``false``，也不落 null。
    """
    probe.register(
        LEGACY_MODEL,
        Turn.of(tool_calls=[ToolCall("Read", {"path": PRESENT_FILE})]),
        Turn.of(text=REPLY_OK),
    )
    session = await probe.session(model=LEGACY_MODEL)
    (probe.workspace / PRESENT_FILE).write_text(PRESENT_TEXT, encoding="utf-8")
    await session.chat("read the present file")

    tools = _tool_records(probe, session)
    assert [r.get("tool_success") for r in tools] == [True], tools

    # 先逐出（内存态不再持有它），再改写落盘记录模拟旧版本的记录，最后水合：
    # 走的是读盘加载路径。
    await evict(probe, session.session_id)
    assert _drop_success_bits(probe.env.session_dir(session.session_id)) == 1

    resumed = await probe.resume(session.session_id)
    before = probe.history(resumed)
    after_resume = _tool_records(probe, resumed)
    assert len(after_resume) == 1, after_resume
    assert "tool_success" not in after_resume[0]
    _assert_projected_tool_results((await resumed.get())["messages"], after_resume)
    async with midjoin_snapshot(probe, resumed.session_id) as snapshot:
        _assert_projected_tool_results(snapshot["messages"], after_resume)

    # 读回证据：复制行必须照样没有这个键（None 不落盘）
    target_uuid = _reply_after(probe, resumed, REPLY_OK)["uuid"]
    await resumed.rewind(target_uuid)
    after = probe.history(resumed)
    material = assert_rewind_transition(before, after, target_uuid)
    assert material["mode"] == "copy", material
    copy = after.by_uuid[material["copy_uuid"]]
    assert copy["role"] == "tool", copy
    assert "tool_success" not in copy, copy
