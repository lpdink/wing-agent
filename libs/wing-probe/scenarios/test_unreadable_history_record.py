"""一条读不回来的 history 记录不得吞掉它之前的整段会话（issue #318）。

``TrackedList.load`` 逐条容错：读不回来的记录**跳过**。链是沿 ``parent_uuid`` 从叶
回溯重建的，被跳过的那条就是断点——**它之前的全部记录（user / assistant / 事件）
从活跃链上消失**。后果不止「少了几条上下文」：窗口首条变成 ``role=tool`` 的孤儿
消息（没有前置 assistant ``tool_call``），OpenAI 兼容端点回 400，此后每一轮都 400。

种子会话写盘 5 条记录（中间那条 ``ask`` 缺必填字段 ``questions``，等价于「老版本
写的记录被新 schema 拒」）：

    u1 user          "PREFIX-USER-TEXT"
    u2 assistant     tool_use(call-1)
    u3 event ask     （读不回来）
    u4 tool          call-1
    u5 assistant     "done"

基线：链从 u4 起（u1/u2/u3 全丢）→ 请求体首条消息是孤儿 tool → 配对断言红。
修复：u3 在链上留一个拓扑占位节点（不是 Message、不进窗口、不下发、不落盘）→
请求体是合法的 ``tool_use`` → ``tool`` 序列，被吞掉的前缀也回来了。

**tool 配对的另一半也不行**（同一份故障的另两种形态，各一个场景）：占位只接拓扑、
不修配对，所以当坏记录是携带 ``tool_calls`` 的 assistant（旧扁平形态）时，它后面
那条可读的 tool 结果会成孤儿；当坏记录正是 tool 结果时，宿主 assistant 的
``tool_use`` 就没有应答。两种形态下断掉的那一对都不进窗口（链上仍是占位）。

与 ``libs/core/tests/test_tracked_list.py::TestUnreadablePlaceholder`` 的 fixture 同源
（跨包不能共享，改一边请同步另一边）。
"""

from __future__ import annotations

import json

import pytest

from wing_probe import Probe, Turn

MODEL = "probe/unreadable-record"
SEEDED = "seeded-unreadable-middle"
SEEDED_BAD_ASSISTANT = "seeded-unreadable-assistant"
SEEDED_BAD_TOOL = "seeded-unreadable-tool"

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(models=[MODEL]),
]

HISTORY = [
    {"role": "user", "content": "PREFIX-USER-TEXT", "uuid": "u1"},
    {
        "role": "assistant",
        "uuid": "u2",
        "parent_uuid": "u1",
        "content_blocks": [
            {"type": "tool_use", "id": "call-1", "name": "Bash", "input": {}}
        ],
    },
    # 坏记录：ask 少了必填的 questions（schema 收紧 / 老版本写入的形态）
    {
        "role": "event",
        "type": "ask",
        "uuid": "u3",
        "parent_uuid": "u2",
        "tool_call_id": "call-1",
    },
    {
        "role": "tool",
        "content": "hi",
        "tool_call_id": "call-1",
        "uuid": "u4",
        "parent_uuid": "u3",
    },
    {
        "role": "assistant",
        "uuid": "u5",
        "parent_uuid": "u4",
        "content_blocks": [{"type": "text", "text": "done"}],
    },
]


#: 坏记录是带 ``tool_use`` 的 assistant：其后那条可读的 tool 结果会成孤儿。
#: （块数组里混进了一个缺必填字段的块——一条记录里坏一块就整条读不回来。）
BAD_ASSISTANT_HISTORY = [
    {"role": "user", "content": "PREFIX-USER-TEXT", "uuid": "u1"},
    {
        "role": "assistant",
        "uuid": "a1",
        "parent_uuid": "u1",
        "content_blocks": [
            {"type": "tool_use", "id": "call-1", "name": "Bash", "input": {}},
            {"type": "text"},
        ],
    },
    {
        "role": "tool",
        "content": "hi",
        "tool_call_id": "call-1",
        "uuid": "t1",
        "parent_uuid": "a1",
    },
    {
        "role": "assistant",
        "uuid": "a2",
        "parent_uuid": "t1",
        "content_blocks": [{"type": "text", "text": "done"}],
    },
]

#: 坏记录正是 tool 结果：宿主 assistant 的 ``tool_use`` 没有应答。
BAD_TOOL_HISTORY = [
    {"role": "user", "content": "PREFIX-USER-TEXT", "uuid": "u1"},
    {
        "role": "assistant",
        "uuid": "a1",
        "parent_uuid": "u1",
        "content_blocks": [
            {"type": "tool_use", "id": "call-1", "name": "Bash", "input": {}}
        ],
    },
    {
        "role": "tool",
        "tool_call_id": "call-1",
        "content": "hi",
        "uuid": "t1",
        "parent_uuid": "a1",
        # 媒体引用缺必填字段（schema 漂移）→ 整条读不回来
        "media": [{"id": "0" * 64}],
    },
    {
        "role": "assistant",
        "uuid": "a2",
        "parent_uuid": "t1",
        "content_blocks": [{"type": "text", "text": "done"}],
    },
]


def _seed(probe: Probe, session_id: str = SEEDED) -> None:
    directory = probe.env.session_dir(session_id)
    directory.mkdir(parents=True, exist_ok=True)
    records = {
        SEEDED: HISTORY,
        SEEDED_BAD_ASSISTANT: BAD_ASSISTANT_HISTORY,
        SEEDED_BAD_TOOL: BAD_TOOL_HISTORY,
    }[session_id]
    # 记录里的模型三元组（缺了它就回落到模板 model，脚本注册不到）
    (directory / "metadata.json").write_text(
        json.dumps(
            {
                "session_name": session_id,
                "model_id": MODEL,
                "model_name": MODEL,
                "provider_name": "probe",
            }
        ),
        encoding="utf-8",
    )
    (directory / "history.jsonl").write_text(
        "\n".join(json.dumps(r, ensure_ascii=False) for r in records) + "\n",
        encoding="utf-8",
    )


@pytest.mark.timeout(120)
async def test_unreadable_record_keeps_the_chain_prefix(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="after"))
    _seed(probe)

    resumed = await probe.resume(SEEDED)
    assert (await resumed.chat("next")).data["result"] == "after"

    ctx = probe.context(MODEL)
    # 基线红在这里：孤儿 tool（窗口首条是 tool，没有前置 assistant tool_call）
    ctx.assert_tool_pairing()
    roles = ctx.role_sequence()
    assert roles == ["user", "assistant", "tool", "assistant", "user"], roles
    assert "PREFIX-USER-TEXT" in ctx.texts("user"), ctx.texts("user")

    # 占位只活在内存链上：history.jsonl 里没有它，坏记录原样留着（只追加）
    records = probe.history(SEEDED).records
    assert not [r for r in records if r.get("role") == "unreadable"], records
    assert records[: len(HISTORY)] == HISTORY, records[: len(HISTORY)]


#: 坏记录断掉 tool 配对时，窗口里那一对都不出现——前缀仍在，序列里没有孤儿。
_BROKEN_PAIR_ROLES = ["user", "assistant", "user"]


@pytest.mark.timeout(120)
@pytest.mark.parametrize(
    ("session_id", "records"),
    [
        pytest.param(SEEDED_BAD_ASSISTANT, BAD_ASSISTANT_HISTORY, id="bad-assistant"),
        pytest.param(SEEDED_BAD_TOOL, BAD_TOOL_HISTORY, id="bad-tool-result"),
    ],
)
async def test_unreadable_record_never_breaks_a_tool_pair(
    probe: Probe, session_id: str, records: list[dict]
) -> None:
    """坏记录是 tool 配对的一半时，另一半也不进窗口（不留孤儿 tool / 无应答 tool_use）。"""
    probe.register(MODEL, Turn.of(text="after"))
    _seed(probe, session_id)

    resumed = await probe.resume(session_id)
    assert (await resumed.chat("next")).data["result"] == "after"

    ctx = probe.context(MODEL)
    ctx.assert_tool_pairing()
    roles = ctx.role_sequence()
    assert roles == _BROKEN_PAIR_ROLES, roles
    assert "PREFIX-USER-TEXT" in ctx.texts("user"), ctx.texts("user")
    # 落盘侧一个字节不动：坏记录与配对记录都还在文件里
    assert probe.history(session_id).records[: len(records)] == records
