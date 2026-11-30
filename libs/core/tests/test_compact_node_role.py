"""压缩节点是**一条普通的 user 消息**（role + 存储形态 + 守卫 + 请求体首条角色）。

压缩节点（链根那条 ``[Compact] …``）以前是 ``role="assistant"`` + ``content_blocks``：
模型把它当成"自己以前说过的一句怪话"，Anthropic 协议下还会出现"首条消息是
assistant"的违约形状。本文件钉四件事：

1. 自动换入（``_apply_pending_compact``）落链的是 user 消息 + 扁平 ``content``；
2. 手动压缩（``do_manual_compact``）同上——两条路径产出同一个形状；
3. ``Message`` 的单一存储路由拒绝"非 assistant 携带 content_blocks"（否则块进字段、
   ``content`` 仍为空，摘要在请求里凭空消失）；
4. 压缩后的模型请求首条对话消息是 user（OpenAI 兼容 + Anthropic 两条序列化路径）。

链拓扑字段（``parent_uuid=None`` / ``unzip_last_uuid`` / ``usage_boundary_uuid``）
的写法是红线，不在本步骤改动范围——这里顺带钉住，防止"换角色顺手改了链编码"。
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any, AsyncIterator

import pytest

from _support import anthropic_provider, default_compactor, make_cm, openai_provider
from wing.context import ContextManager, PendingCompact
from wing.schema import LLMResponse, LLMUsage, Message, TextBlock

SESSION_ID = "compact-node-role"


def _mock_provider(summary: str = "<summary>compressed</summary>"):
    async def _gen(
        self,
        messages: list[Message],
        model: str,
        tools: list | None = None,
        stream: bool = False,
        options: object = None,
    ) -> AsyncIterator[LLMResponse]:
        yield LLMResponse(
            content=summary, usage=LLMUsage(prompt_tokens=4321, completion_tokens=123)
        )

    return type("MockProvider", (), {"generate": _gen})()


def _make_cm(tmp_dir: Path) -> ContextManager:
    return make_cm(tmp_dir, session_id=SESSION_ID, compactor=default_compactor())


def _history_records(tmp_dir: Path) -> list[dict[str, Any]]:
    path = tmp_dir / SESSION_ID / "history.jsonl"
    return [
        json.loads(line)
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def _record_of(records: list[dict[str, Any]], uuid: str | None) -> dict[str, Any]:
    matches = [record for record in records if record.get("uuid") == uuid]
    assert len(matches) == 1, [record.get("uuid") for record in records]
    return matches[0]


def _chain_messages(cm: ContextManager) -> list[Message]:
    return [node for node in cm._messages if isinstance(node, Message)]


# ── 1. 自动换入 ──────────────────────────────────────────────


@pytest.mark.asyncio
async def test_auto_compact_apply_writes_a_user_node(tmp_dir):
    """自动压缩换入：链根是 user 消息，``content`` 带 ``[Compact]`` 前缀、无块数组。"""
    cm = _make_cm(tmp_dir)
    cm.add_message(Message(role="user", content="alpha"))
    cm.add_message(
        Message(role="assistant", content_blocks=[TextBlock(text="reply one")])
    )
    cm.add_message(Message(role="user", content="tail question"))

    msgs = _chain_messages(cm)
    cm._pending_compact_result = PendingCompact(
        compact_content="[Compact] auto summary",
        start_uuid=msgs[0].uuid,  # ty: ignore[invalid-argument-type]
        end_uuid=msgs[1].uuid,  # ty: ignore[invalid-argument-type]
    )
    end_idx = cm._verify_snapshot_valid(msgs)
    assert end_idx == 1, [message.content for message in msgs]

    cm._apply_pending_compact(msgs, end_idx)

    root = cm.get_context_window()[0]
    assert isinstance(root, Message)
    assert root.role == "user"
    assert root.content == "[Compact] auto summary"
    assert root.content_blocks is None
    # 链拓扑编码一字不改：根节点不挂 parent，区间末消息记在 unzip 上。
    assert root.parent_uuid is None
    assert root.unzip_last_uuid == msgs[1].uuid

    record = _record_of(_history_records(tmp_dir), root.uuid)
    assert record["role"] == "user"
    assert record["content"].startswith("[Compact]")
    assert "content_blocks" not in record


# ── 2. 手动压缩 ──────────────────────────────────────────────


@pytest.mark.asyncio
async def test_manual_compact_writes_a_user_node(tmp_dir):
    """手动压缩：与自动换入同形状（user + 扁平 content），边界写在自己身上。"""
    cm = _make_cm(tmp_dir)
    cm.add_message(Message(role="user", content="alpha"))
    cm.add_message(
        Message(role="assistant", content_blocks=[TextBlock(text="reply one")])
    )
    before = cm.get_context_window()

    await cm.do_manual_compact(
        model="m", model_provider=_mock_provider(), current_tools=lambda: []
    )

    window = cm.get_context_window()
    assert len(window) == 1
    node = window[0]
    assert isinstance(node, Message)
    assert node.role == "user"
    assert node.content == "[Compact] compressed"
    assert node.content_blocks is None
    assert node.parent_uuid is None
    assert node.unzip_last_uuid == before[-1].uuid
    assert node.usage_boundary_uuid == node.uuid

    record = _record_of(_history_records(tmp_dir), node.uuid)
    assert record["role"] == "user"
    assert record["content"] == "[Compact] compressed"
    assert "content_blocks" not in record
    assert record["unzip_last_uuid"] == before[-1].uuid
    assert record["usage_boundary_uuid"] == node.uuid


# ── 3. 单一存储路由的守卫 ────────────────────────────────────


def test_constructor_rejects_content_blocks_on_non_assistant():
    """非 assistant 携带块数组 → raise（否则块被静默丢弃，正文不进请求体）。"""
    with pytest.raises(ValueError, match="flat content"):
        Message(role="user", content_blocks=[TextBlock(text="lost")])
    with pytest.raises(ValueError, match="flat content"):
        Message(role="tool", tool_call_id="c1", content_blocks=[TextBlock(text="x")])
    with pytest.raises(ValueError, match="flat content"):
        Message(role="system", content_blocks=[TextBlock(text="x")])
    # 空数组同样是"携带"：它会把 content_blocks 键写进链上记录。
    with pytest.raises(ValueError, match="flat content"):
        Message(role="user", content_blocks=[])


def test_model_validate_rejects_content_blocks_on_non_assistant():
    """加载路径共用同一守卫：坏记录不静默通过。"""
    with pytest.raises(ValueError, match="content_blocks"):
        Message.model_validate(
            {
                "role": "user",
                "uuid": "u1",
                "content_blocks": [{"type": "text", "text": "lost"}],
            }
        )


def test_explicit_null_content_blocks_equals_absent():
    """显式 ``null`` 等同缺席（``exclude_none`` 的同一套语义），不触发守卫。"""
    message = Message.model_validate(
        {"role": "user", "content": "ok", "content_blocks": None}
    )
    assert message.content == "ok"
    assert message.content_blocks is None
    # 构造路径同理：None 不入 dict（`__init__` 只收有值的键）。
    assert Message(role="user", content="ok", content_blocks=None).content == "ok"


def test_assistant_still_owns_the_block_array():
    """守卫不改变 assistant 的存储契约（块数组是唯一存储）。"""
    message = Message(role="assistant", content_blocks=[TextBlock(text="hi")])
    assert message.content == "hi"
    assert [block.type for block in message.content_blocks or []] == ["text"]
    with pytest.raises(ValueError, match="assistant messages store content_blocks"):
        Message(role="assistant", content="flat")


# ── 4. 压缩后的模型请求：首条对话消息是 user ──────────────────


async def _compacted_messages(tmp_dir: Path) -> list[Message]:
    """手动压缩之后的窗口（system + 压缩节点），再做一轮新输入。"""
    cm = _make_cm(tmp_dir)
    cm.add_message(Message(role="user", content="alpha"))
    cm.add_message(
        Message(role="assistant", content_blocks=[TextBlock(text="reply one")])
    )
    await cm.do_manual_compact(
        model="m", model_provider=_mock_provider(), current_tools=lambda: []
    )
    cm.add_message(Message(role="user", content="next question"))
    result = await cm.get_messages_for_llm(
        model="m", model_provider=_mock_provider(), current_tools=lambda: []
    )
    return result.messages


@pytest.mark.asyncio
async def test_request_starts_with_the_compact_user_node_openai(
    tmp_dir, _isolate_config
):
    """OpenAI 兼容协议：system 之后第一条就是压缩节点（user），正文原样。"""
    messages = await _compacted_messages(tmp_dir)

    body = openai_provider("p")._serialize_messages(messages, "gpt-4")

    assert body[0]["role"] == "system"
    assert body[1]["role"] == "user"
    assert body[1]["content"] == "[Compact] compressed"
    assert body[2]["role"] == "user"
    assert body[2]["content"] == "next question"
    # 链拓扑字段不上线（只落盘）
    assert "unzip_last_uuid" not in json.dumps(body, ensure_ascii=False)


@pytest.mark.asyncio
async def test_request_starts_with_the_compact_user_node_anthropic(
    tmp_dir, _isolate_config
):
    """Anthropic 协议：messages[0] 必须是 user（官方 API 的硬要求）。"""
    messages = await _compacted_messages(tmp_dir)

    _system, body = anthropic_provider("p")._serialize_messages(messages, "claude")

    assert body[0]["role"] == "user"
    # 压缩节点与下一条 user 消息合并成一条（协议要求 user/assistant 严格交替）
    assert body[0]["content"] == [
        {"type": "text", "text": "[Compact] compressed"},
        {"type": "text", "text": "next question"},
    ]
    assert [message["role"] for message in body] == ["user"]
