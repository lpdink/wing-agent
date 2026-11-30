"""Tests for inbox drain-and-merge semantics.

Inbox 消费语义为 drain-and-merge：block 等待首条消息，再 non-blocking
取出剩余消息，将所有 user content 拼接为一条消息注入 context。
"""

from __future__ import annotations

import asyncio
from typing import Any
from unittest.mock import patch

import pytest

from _support import mock_generate
from wing.event_bus import event_bus

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")


@pytest.fixture
def runtime():
    """创建 WingRuntime 实例。"""
    from wing.runtime import WingRuntime

    return WingRuntime()


class TestDrainAndMerge:
    """Inbox drain-and-merge 消费语义测试。"""

    @pytest.mark.asyncio
    async def test_batch_merge_multiple_queued_messages(self, runtime: Any):
        """多条排队消息应合并为单条 user message 进入 context。"""
        session = runtime.create_session()
        agent = session.agent

        # 停止自动 worker，手动控制处理时机
        agent._worker.cancel()
        try:
            await agent._worker
        except (Exception, asyncio.CancelledError):
            pass

        # 直接入队 3 条消息（模拟快速连续 post）
        from wing.agent.inbox import Inbound
        from wing.schema import Message

        agent._inbox._enqueue(
            Inbound(message=Message(role="user", content="msg-A"), request_id="req-1")
        )
        agent._inbox._enqueue(
            Inbound(message=Message(role="user", content="msg-B"), request_id="req-2")
        )
        agent._inbox._enqueue(
            Inbound(message=Message(role="user", content="msg-C"), request_id="req-3")
        )

        # Mock LLM 并手动触发一次 _process_turn
        with patch.object(agent.model_provider, "generate", mock_generate):
            await agent._loop.run_turn()

        # 断言：context 中只有一条 user message，内容为三者拼接
        messages = agent.context_manager._messages.active_chain
        user_msgs = [m for m in messages if m.role == "user"]
        assert len(user_msgs) == 1
        assert user_msgs[0].content == "msg-A\nmsg-B\nmsg-C"

    @pytest.mark.asyncio
    async def test_batch_uses_first_request_id(self, runtime: Any):
        """Batch 合并后 request_id 取首条消息的。"""
        session = runtime.create_session()
        agent = session.agent

        agent._worker.cancel()
        try:
            await agent._worker
        except (Exception, asyncio.CancelledError):
            pass

        from wing.agent.inbox import Inbound
        from wing.schema import Message

        agent._inbox._enqueue(
            Inbound(message=Message(role="user", content="first"), request_id="req-A")
        )
        agent._inbox._enqueue(
            Inbound(message=Message(role="user", content="second"), request_id="req-B")
        )

        # 通过 event_bus 捕获事件，验证 request_id 取首条
        captured_request_ids: list[str | None] = []

        def _capture(event: Any) -> None:
            rid = getattr(event, "request_id", None)
            if rid is not None:
                captured_request_ids.append(rid)

        event_bus.subscribe(_capture)

        with patch.object(agent.model_provider, "generate", mock_generate):
            await agent._loop.run_turn()

        # 所有事件应携带首条消息的 request_id
        assert len(captured_request_ids) > 0
        assert all(rid == "req-A" for rid in captured_request_ids)

    @pytest.mark.asyncio
    async def test_single_message_no_change(self, runtime: Any):
        """单条消息行为不变——无合并、无拼接。"""
        session = runtime.create_session()
        agent = session.agent

        agent._worker.cancel()
        try:
            await agent._worker
        except (Exception, asyncio.CancelledError):
            pass

        from wing.agent.inbox import Inbound
        from wing.schema import Message

        agent._inbox._enqueue(
            Inbound(message=Message(role="user", content="solo"), request_id="req-1")
        )

        with patch.object(agent.model_provider, "generate", mock_generate):
            await agent._loop.run_turn()

        messages = agent.context_manager._messages.active_chain
        user_msgs = [m for m in messages if m.role == "user"]
        assert len(user_msgs) == 1
        assert user_msgs[0].content == "solo"

    @pytest.mark.asyncio
    async def test_batch_keeps_the_origin_when_every_input_agrees(self, runtime: Any):
        """同源合并：合并后的消息保留发送方（唯一来源可断言）。"""
        session = runtime.create_session()
        agent = session.agent

        agent._worker.cancel()
        try:
            await agent._worker
        except (Exception, asyncio.CancelledError):
            pass

        from wing.agent.inbox import Inbound
        from wing.schema import Message

        for index, request_id in enumerate(("req-1", "req-2")):
            agent._inbox._enqueue(
                Inbound(
                    message=Message(
                        role="user",
                        content=f"part-{index}",
                        origin_session_id="sched",
                    ),
                    request_id=request_id,
                )
            )

        accepted: list[tuple[str, str | None]] = []

        def _capture(event: Any) -> None:
            if type(event).__name__ == "UserMessageAcceptedEvent":
                accepted.append((event.content, event.origin_session_id))

        event_bus.subscribe(_capture)
        try:
            with patch.object(agent.model_provider, "generate", mock_generate):
                await agent._loop.run_turn()
        finally:
            event_bus.unsubscribe(_capture)

        user_msgs = [
            m for m in agent.context_manager._messages.active_chain if m.role == "user"
        ]
        assert len(user_msgs) == 1
        assert user_msgs[0].content == "part-0\npart-1"
        assert user_msgs[0].origin_session_id == "sched"
        # 每条输入的 accepted 事件各带自己的来源（审计流水据此统计跨会话流量）
        assert accepted == [("part-0", "sched"), ("part-1", "sched")]

    @pytest.mark.asyncio
    async def test_batch_with_mixed_origins_claims_none(self, runtime: Any):
        """混批（steer 与自己的输入）：合并后的正文是拼起来的，来源不可断言 → None。"""
        session = runtime.create_session()
        agent = session.agent

        agent._worker.cancel()
        try:
            await agent._worker
        except (Exception, asyncio.CancelledError):
            pass

        from wing.agent.inbox import Inbound
        from wing.schema import Message

        agent._inbox._enqueue(
            Inbound(
                message=Message(role="user", content="theirs", origin_session_id="sib"),
                request_id="req-1",
            )
        )
        agent._inbox._enqueue(
            Inbound(message=Message(role="user", content="mine"), request_id="req-2")
        )

        with patch.object(agent.model_provider, "generate", mock_generate):
            await agent._loop.run_turn()

        user_msgs = [
            m for m in agent.context_manager._messages.active_chain if m.role == "user"
        ]
        assert len(user_msgs) == 1
        assert user_msgs[0].origin_session_id is None
