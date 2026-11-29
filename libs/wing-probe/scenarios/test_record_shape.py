"""落盘记录的规范形：assistant 只存 content_blocks、null 不落盘。

链模型的硬约束之一是"禁存冗余"（见 issue #214）：``content`` /
``reasoning_content`` / ``tool_calls`` 是 ``content_blocks`` 的派生物（``Message``
的访问器实时计算），落盘只留 blocks——链上每一条消息因此只有**一份**存储，
``history.jsonl`` 的体积按派生物占比下降。

本场景锁红线：真跑一轮（thinking + text + tool call）后，assistant 记录不带
那三个派生键、不带值为 null 的键；tool 记录的 ``content`` 是存储值，保留。
派生字段从盘上读回来必须**逐字**等于模型吐出的内容（blocks 无损）。
"""

from __future__ import annotations

from typing import Any

import pytest

from wing_probe import Probe, ToolCall, Turn
from wing_probe.history import HistoryView

#: 场景私有 model 名（剧本按 model 名路由，场景之间不共享）。
SHAPE_MODEL = "probe/record-shape"

#: 剧本：thinking + text + 一次 Bash（覆盖三类块），随后收尾。
THINKING = "think about the file first"
TEXT = "writing a marker"
COMMAND = "printf shape > marker.txt"
TOOL_TEXT = "marker written"


def _records(probe: Probe, session_id: str) -> list[dict[str, Any]]:
    """原始记录（不经派生补齐——形状断言只看这个）。"""
    return HistoryView(probe.env.session_dir(session_id)).records


@pytest.mark.probe_env(models=[SHAPE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_records_store_content_blocks_only(probe: Probe) -> None:
    """新记录只存 ``content_blocks``：派生字段与 null 键都不落盘（无损往返）。

    WHEN 剧本产出一轮 thinking + text + Bash 调用
    THEN assistant 记录没有 content / reasoning_content / tool_calls，也没有
    值为 null 的键；同一份内容从记录读回来逐字等于剧本。
    """
    probe.register(
        SHAPE_MODEL,
        Turn.of(
            thinking=THINKING,
            text=TEXT,
            tool_calls=[ToolCall("Bash", {"command": COMMAND})],
        ),
        Turn.of(text=TOOL_TEXT),
    )
    session = await probe.session(model=SHAPE_MODEL, yolo=True)

    result = await session.chat("write the marker")
    assert result.data["result"] == TOOL_TEXT, result.data

    records = _records(probe, session.session_id)
    assistants = [r for r in records if r.get("role") == "assistant"]
    assert assistants, records
    for record in assistants:
        for key in ("content", "reasoning_content", "tool_calls"):
            assert key not in record, record
        assert record["content_blocks"], record

    # null 不写：链拓扑字段与可选字段缺席（不是 None）
    for record in records:
        nulls = [key for key, value in record.items() if value is None]
        assert not nulls, (nulls, record)

    # tool 记录：content 是**存储值**（工具结果），不属于派生物
    tools = [r for r in records if r.get("role") == "tool"]
    assert [r["content"] for r in tools] and all(
        isinstance(r["content"], str) for r in tools
    ), tools

    # 派生字段从盘上读回（blocks 是唯一存储，必须无损）
    view = session.history
    messages = view.messages()
    assert [m["role"] for m in messages] == ["user", "assistant", "tool", "assistant"]
    first = messages[1]
    assert first["reasoning_content"] == THINKING, first
    assert first["content"] == TEXT, first
    assert first["tool_calls"][0]["arguments"] == {"command": COMMAND}, first
    assert messages[3]["content"] == TOOL_TEXT, messages[3]

    # 网关内存态与盘上事实一致（工具参数原样：自由载荷不进任何剥离）
    context = probe.context(SHAPE_MODEL, 1)
    assert context.messages[1].content == TEXT, context.describe()
