"""压缩节点（链根那条 ``[Compact] …``）的契约：一条普通的 user 消息。

钉三件事：

1. 自动换入（``_apply_pending_compact``）落链的是 user 消息 + 扁平 ``content``，
   记录里没有 ``content_blocks`` 键；
2. 手动压缩（``do_manual_compact``）同上——两条路径产出同一个形状；
3. 压缩后的模型请求首条对话消息是 user（OpenAI 兼容 + Anthropic 两条序列化路径；
   Anthropic 要求 ``messages[0]`` 是 user）。

链拓扑编码（``parent_uuid=None`` / ``unzip_last_uuid`` / ``usage_boundary_uuid``）
由换入 / 压缩逻辑写入，不随节点角色变化。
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

#: 手动压缩产出的节点正文：摘要 + last-user 槽（窗口里唯一的 user 原话）。
COMPACT_CONTENT = (
    "[Compact] compressed\n\n<last-user-message>\nalpha\n</last-user-message>"
)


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
    assert node.content == COMPACT_CONTENT
    assert node.content_blocks is None
    assert node.parent_uuid is None
    assert node.unzip_last_uuid == before[-1].uuid
    assert node.usage_boundary_uuid == node.uuid

    record = _record_of(_history_records(tmp_dir), node.uuid)
    assert record["role"] == "user"
    assert record["content"] == COMPACT_CONTENT
    assert "content_blocks" not in record
    assert record["unzip_last_uuid"] == before[-1].uuid
    assert record["usage_boundary_uuid"] == node.uuid


# ── 3. 压缩后的模型请求：首条对话消息是 user ──────────────────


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
    assert body[1]["content"] == COMPACT_CONTENT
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
        {"type": "text", "text": COMPACT_CONTENT},
        {"type": "text", "text": "next question"},
    ]
    assert [message["role"] for message in body] == ["user"]


@pytest.mark.asyncio
async def test_auto_compact_apply_persists_the_swap_in_as_one_log_batch(tmp_dir):
    """换入是**一次** ``log.append`` 的 detached 批次：摘要节点打头 + 保留区紧随。

    写盘侧「一批 = 一次 write / 整批落盘或整批不落」只在这一条成立时才覆盖压缩
    换入：批次若被拆成多次 append，摘要节点（``parent_uuid=None`` 的新根）会先
    单独落盘，重启后活跃链只剩它 + 已落盘的前缀（实测切在第 8 KB 边界上：链 8
    条 / 保留区 7/30），剩下的保留区静默消失。
    """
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

    log = cm._messages._log
    assert log is not None
    batches: list[list[dict[str, Any]]] = []
    real_append = log.append

    def spy(records: list[dict[str, Any]]) -> None:
        batches.append(records)
        real_append(records)

    log.append = spy
    try:
        cm._apply_pending_compact(msgs, end_idx)
    finally:
        log.append = real_append

    assert len(batches) == 1, f"压缩换入被拆成 {len(batches)} 次 append"
    batch = batches[0]
    # 摘要节点（新根）：`parent_uuid` 为 None 时被 exclude_none 剥掉 → 键缺失。
    assert batch[0].get("parent_uuid") is None, "摘要节点（新根）应是批次第一条"
    assert batch[0]["sender"] == "compaction"
    # 保留区（"tail question"）跟着摘要节点同批落盘：一条都不许掉队。
    assert [r["content"] for r in batch[1:]] == ["tail question"]
    assert batch[1]["parent_uuid"] == batch[0]["uuid"]
