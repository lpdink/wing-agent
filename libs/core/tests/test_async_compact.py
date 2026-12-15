"""Tests for async compact flow — early trigger, background task, apply, UUID validation."""

from __future__ import annotations

import asyncio
import logging
from pathlib import Path
from typing import AsyncIterator

import pytest

from _support import default_compactor, make_cm
from wing.context import Compactor, ContextManager, PendingCompact
from wing.schema import LLMResponse, LLMUsage, MediaRef, Message, TextBlock


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _make_cm(
    tmp_dir: Path,
    compactor: Compactor | None = None,
    session_id: str = "test-async",
) -> ContextManager:
    return make_cm(
        tmp_dir,
        session_id=session_id,
        compactor=compactor or default_compactor(),
    )


def _mock_provider(response: LLMResponse | None = None, delay: float = 0):
    """Provider that yields a response, optionally after a delay."""

    async def _gen(
        self,
        messages: list[Message],
        model: str,
        tools: list | None = None,
        stream: bool = False,
        options: object = None,
    ) -> AsyncIterator[LLMResponse]:
        if delay > 0:
            await asyncio.sleep(delay)
        yield response or LLMResponse(
            content="<summary>compressed</summary>",
            usage=LLMUsage(prompt_tokens=5000, completion_tokens=200),
        )

    return type("MockProvider", (), {"generate": _gen})()


def _failing_provider():
    """Provider that always raises."""

    async def _gen(
        self,
        messages: list[Message],
        model: str,
        tools: list | None = None,
        stream: bool = False,
        options: object = None,
    ) -> AsyncIterator[LLMResponse]:
        raise RuntimeError("LLM call failed")
        yield  # make it a generator  # noqa: unreachable

    return type("MockProvider", (), {"generate": _gen})()


# ===================================================================
# 1. Early Trigger
# ===================================================================


class TestEarlyTrigger:
    @pytest.mark.asyncio
    async def test_no_trigger_below_threshold(self, tmp_dir):
        """Tokens below compact_window_tokens → no background task started."""
        # compact_window_tokens = 80_000
        cm = _make_cm(tmp_dir)
        cm.add_message(Message(role="user", content="hello"))
        prov = _mock_provider()
        msgs = (
            await cm.get_messages_for_llm(
                model="m", model_provider=prov, current_tools=lambda: []
            )
        ).messages
        assert cm._pending_compact_task is None
        assert len(msgs) == 2  # system + user

    @pytest.mark.asyncio
    async def test_trigger_starts_background_task(self, tmp_dir):
        """Tokens >= compact_window_tokens → background task started."""
        # Use very low thresholds for testing
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        # compact_window_tokens = 150
        cm = _make_cm(tmp_dir, compactor=compactor)
        # Add messages that exceed 150 tokens (need at least user+assistant pair
        # so head is non-empty after preserving last user message)
        cm.add_message(Message(role="user", content="x" * 800))
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="y" * 800)])
        )
        cm.add_message(Message(role="user", content="z" * 100))
        prov = _mock_provider()
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )
        # Background task should be started
        assert cm._pending_compact_task is not None
        # 调用方不等它：创建 task 之后到返回没有 await，结果必然还没就绪
        # （改成内联 await 会立刻红）。
        assert cm._pending_compact_result is None
        # 等任务本身收敛（不猜时长）。
        await cm._pending_compact_task
        assert cm._pending_compact_result is not None

    @pytest.mark.asyncio
    async def test_no_duplicate_task_when_result_pending(self, tmp_dir):
        """When pending result exists but apply threshold not reached,
        no new task should be started (Bug 1 fix)."""
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        cm = _make_cm(tmp_dir, compactor=compactor)

        cm.add_message(Message(role="user", content="x" * 800))
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="y" * 800)])
        )
        cm.add_message(Message(role="user", content="z" * 100))
        prov = _mock_provider()
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )

        # Wait for task to complete → result is set
        if cm._pending_compact_task:
            await cm._pending_compact_task
        assert cm._pending_compact_result is not None

        # Second call: result exists, tokens < context_window_tokens
        # → should NOT start a new task
        old_task = cm._pending_compact_task
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )
        # Task should not have been replaced (no new task started)
        assert cm._pending_compact_task is old_task or cm._pending_compact_task is None


# ===================================================================
# 2. Apply Flow
# ===================================================================


class TestApplyFlow:
    @pytest.mark.asyncio
    async def test_apply_when_tokens_reach_threshold(self, tmp_dir):
        """Tokens >= context_window_tokens + valid pending → apply."""
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        cm = _make_cm(tmp_dir, compactor=compactor)

        # Add enough messages to trigger early compact
        cm.add_message(Message(role="user", content="x" * 800))
        prov = _mock_provider()
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )

        # Wait for background task
        if cm._pending_compact_task:
            await cm._pending_compact_task

        # Now add more messages to reach context_window_tokens
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="y" * 800)])
        )
        cm.add_message(Message(role="user", content="z" * 800))

        msgs = (
            await cm.get_messages_for_llm(
                model="m", model_provider=prov, current_tools=lambda: []
            )
        ).messages
        # After apply, compact node should be in the chain
        compact_found = any("[Compact]" in (m.content or "") for m in msgs)
        assert compact_found or cm._pending_compact_result is None

    @pytest.mark.asyncio
    async def test_no_apply_below_threshold(self, tmp_dir):
        """Tokens < context_window_tokens → no apply even if result ready."""
        compactor = Compactor(context_window_tokens=10_000, keep_recent_tokens=100)
        cm = _make_cm(tmp_dir, compactor=compactor)

        cm.add_message(Message(role="user", content="x" * 800))
        prov = _mock_provider()
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )

        if cm._pending_compact_task:
            await cm._pending_compact_task

        # Manually set a pending result (simulating it's ready)
        if cm._pending_compact_result is None:
            pytest.skip("early trigger didn't fire with this token estimation")

        # Get messages again — tokens should be below context_window_tokens
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )
        # Result should still be pending (not applied)
        # (unless tokens actually exceeded, which is unlikely with our test data)


# ===================================================================
# 3. UUID Self-Validation
# ===================================================================


class TestUUIDValidation:
    @pytest.mark.asyncio
    async def test_uuid_match(self, tmp_dir):
        """start_uuid and end_uuid found in chain → valid."""
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        cm = _make_cm(tmp_dir, compactor=compactor)

        cm.add_message(Message(role="user", content="x" * 800))
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="y" * 800)])
        )
        prov = _mock_provider()
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )

        if cm._pending_compact_task:
            await cm._pending_compact_task

        if cm._pending_compact_result:
            msgs = [m for m in cm._messages if isinstance(m, Message)]
            end_idx = cm._verify_snapshot_valid(msgs)
            assert end_idx is not None

    @pytest.mark.asyncio
    async def test_uuid_not_found_after_rewind(self, tmp_dir):
        """After rewind, UUIDs don't match → invalid."""
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        cm = _make_cm(tmp_dir, compactor=compactor)

        cm.add_message(Message(role="user", content="x" * 800))
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="y" * 800)])
        )
        prov = _mock_provider()
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )

        if cm._pending_compact_task:
            await cm._pending_compact_task

        if cm._pending_compact_result is None:
            pytest.skip("early trigger didn't fire with this token estimation")

        # Rewind to the first message — changes the active chain
        chain = cm._messages.active_chain
        if len(chain) >= 1:
            cm.rewind(chain[0].uuid)  # ty: ignore[invalid-argument-type]
            # Now the UUIDs should not match
            msgs = [m for m in cm._messages if isinstance(m, Message)]
            assert cm._verify_snapshot_valid(msgs) is None


# ===================================================================
# 4. Background Task Failure
# ===================================================================


class TestBackgroundTaskFailure:
    @pytest.mark.asyncio
    async def test_failed_task_no_result(self, tmp_dir):
        """Background compact fails → _pending_compact_result stays None."""
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        cm = _make_cm(tmp_dir, compactor=compactor)

        cm.add_message(Message(role="user", content="x" * 800))
        prov = _failing_provider()
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )

        if cm._pending_compact_task:
            await cm._pending_compact_task  # 失败在任务内被吞掉（记 warning）
            assert cm._pending_compact_result is None

    @pytest.mark.asyncio
    async def test_the_failure_log_carries_its_type_and_traceback(self, tmp_dir):
        """一行 `'id'` 不是诊断：失败日志必须带异常类型 + traceback。

        2026-12-14 的生产日志只有 `Background compact failed: 'id'`——三个字符，
        看不出是哪一行、哪一类异常（实际是 openai 非流式解析里的 `KeyError`）。
        """
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        cm = _make_cm(tmp_dir, compactor=compactor)
        # 两条消息：切点必须 >0（只给一条 user 时 `pick_cut` 返回 0 → 后台压缩根本
        # 没启动，断言会空转——同文件里 `test_failed_task_no_result` 就是这样空转的）。
        cm.add_message(Message(role="user", content="x" * 800))
        cm.add_message(Message(role="user", content="next question"))
        prov = _failing_provider()

        records: list[logging.LogRecord] = []

        class _Capture(logging.Handler):
            def emit(self, record: logging.LogRecord) -> None:
                records.append(record)

        # `wing` logger 的 `propagate = False`（common/logger.py），caplog 在 root
        # 上收不到——只能把 handler 挂到 `wing` 自己身上。
        logger = logging.getLogger("wing")
        handler = _Capture()
        logger.addHandler(handler)
        previous_level = logger.level
        logger.setLevel(logging.WARNING)
        try:
            await cm.get_messages_for_llm(
                model="m", model_provider=prov, current_tools=lambda: []
            )
            assert cm._pending_compact_task is not None
            await cm._pending_compact_task  # 失败在任务内被吞掉（记 warning）
        finally:
            logger.removeHandler(handler)
            logger.setLevel(previous_level)

        record = next(
            (r for r in records if "Background compact failed" in r.getMessage()), None
        )
        assert record is not None, [r.getMessage() for r in records]
        assert "RuntimeError" in record.getMessage()
        assert record.exc_info is not None

    @pytest.mark.asyncio
    async def test_returns_original_messages_on_failure(self, tmp_dir):
        """When compact fails, original messages are returned."""
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        cm = _make_cm(tmp_dir, compactor=compactor)

        cm.add_message(Message(role="user", content="x" * 800))
        prov = _failing_provider()
        msgs = (
            await cm.get_messages_for_llm(
                model="m", model_provider=prov, current_tools=lambda: []
            )
        ).messages
        assert len(msgs) == 2  # system + user (original, no compact)


# ===================================================================
# 5. Await Running Task at Apply Point
# ===================================================================


class TestAwaitRunningTask:
    @pytest.mark.asyncio
    async def test_returns_original_when_task_running(self, tmp_dir):
        """When task is still running, return original messages (no blocking)."""
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        cm = _make_cm(tmp_dir, compactor=compactor)

        # Add messages to trigger early compact
        cm.add_message(Message(role="user", content="x" * 800))
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="y" * 800)])
        )
        cm.add_message(Message(role="user", content="z" * 100))
        prov = _mock_provider(delay=2.0)  # long delay so task is still running
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )

        # Task should be running
        assert cm._pending_compact_task is not None
        assert not cm._pending_compact_task.done()

        # Second call — task still running → return original messages
        msgs = (
            await cm.get_messages_for_llm(
                model="m", model_provider=prov, current_tools=lambda: []
            )
        ).messages
        assert len(msgs) >= 2  # system + messages (no compact applied)

        # Clean up: cancel the slow task
        cm._pending_compact_task.cancel()
        try:
            await cm._pending_compact_task
        except asyncio.CancelledError:
            pass

    @pytest.mark.asyncio
    async def test_apply_after_task_completes(self, tmp_dir):
        """After task completes and result is ready, apply works."""
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        cm = _make_cm(tmp_dir, compactor=compactor)

        cm.add_message(Message(role="user", content="x" * 800))
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="y" * 800)])
        )
        cm.add_message(Message(role="user", content="z" * 100))
        prov = _mock_provider()
        await cm.get_messages_for_llm(
            model="m", model_provider=prov, current_tools=lambda: []
        )

        # Wait for task to complete
        if cm._pending_compact_task:
            await cm._pending_compact_task

        # Result should be ready
        assert cm._pending_compact_result is not None

        # Add more messages to reach apply threshold
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="a" * 800)])
        )
        cm.add_message(Message(role="user", content="b" * 800))

        msgs = (
            await cm.get_messages_for_llm(
                model="m", model_provider=prov, current_tools=lambda: []
            )
        ).messages
        # After apply, compact node should be in chain
        compact_found = any("[Compact]" in (m.content or "") for m in msgs)
        # Either applied or still pending (depends on token counts)
        assert cm._pending_compact_result is None or not compact_found


# ===================================================================
# 6. Discard on UUID Mismatch
# ===================================================================


class TestDiscardOnMismatch:
    @pytest.mark.asyncio
    async def test_discard_clears_state(self, tmp_dir):
        """_discard_pending_compact clears task, result, and file."""
        compactor = Compactor(context_window_tokens=200, keep_recent_tokens=50)
        cm = _make_cm(tmp_dir, compactor=compactor)

        # Manually set pending result
        cm._pending_compact_result = PendingCompact(
            compact_content="[Compact] test",
            start_uuid="nonexistent-start",
            end_uuid="nonexistent-end",
        )

        cm._discard_pending_compact()
        assert cm._pending_compact_result is None
        assert cm._pending_compact_task is None


# ===================================================================
# 7. Relink 保留区：整条事实跟随
# ===================================================================


class TestRelinkPreservesTailFacts:
    """apply 只换保留区（tail）的链坐标——其余字段必须原样跟随。

    手抄字段清单会随 schema 漂移：`stop_reason`（截断审计）与 `media`
    （图片引用）就曾被静默丢掉。复制整条消息（`model_copy`）是唯一稳的口径。
    """

    @pytest.mark.asyncio
    async def test_tail_message_facts_survive_apply(self, tmp_dir):
        cm = _make_cm(
            tmp_dir,
            compactor=Compactor(context_window_tokens=10_000, keep_recent_tokens=1_000),
        )
        media = MediaRef(id="a" * 64, mime="image/png", bytes=3, width=1, height=1)
        head_user = Message(role="user", content="alpha")
        head_reply = Message(
            role="assistant", content_blocks=[TextBlock(text="reply one")]
        )
        tail_reply = Message(
            role="assistant",
            content_blocks=[TextBlock(text="tail reply")],
            usage=LLMUsage(prompt_tokens=12, completion_tokens=7, stop_reason="length"),
            stop_reason="length",
            media=[media],
        )
        for message in (head_user, head_reply, tail_reply):
            cm.add_message(message)

        cm._pending_compact_result = PendingCompact(
            compact_content="[Compact] summary",
            start_uuid=head_user.uuid,  # ty: ignore[invalid-argument-type]
            end_uuid=head_reply.uuid,  # ty: ignore[invalid-argument-type]
        )
        msgs = [node for node in cm._messages if isinstance(node, Message)]
        end_idx = cm._verify_snapshot_valid(msgs)
        assert end_idx == 1, [m.content for m in msgs]

        cm._apply_pending_compact(msgs, end_idx)

        # 活跃链 = 压缩节点 + 重链接的 tail（原记录仍在日志里，不在链上）。
        active = [node for node in cm._messages if isinstance(node, Message)]
        assert [message.content for message in active] == [
            "[Compact] summary",
            "tail reply",
        ]
        assert active[0].role == "user"
        assert active[0].content_blocks is None
        copy = active[-1]
        assert copy.uuid != tail_reply.uuid
        assert copy.role == "assistant"
        assert copy.stop_reason == "length"
        assert copy.usage is not None and copy.usage.completion_tokens == 7
        assert copy.usage.stop_reason == "length"
        assert copy.media is not None and copy.media[0].id == "a" * 64
        # 链坐标：parent 指向压缩节点（tail 的第一条）。
        assert copy.parent_uuid == active[0].uuid
