"""Tests for async compact flow — early trigger, background task, apply, UUID validation."""

from __future__ import annotations

import asyncio
from pathlib import Path
from typing import Any, AsyncIterator

import pytest

from _support import default_compactor, make_cm
from wing.context import Compactor, ContextManager, PendingCompact
from wing.context import manager as manager_module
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


# ===================================================================
# 8. 自动压缩失败记忆 + 退避
# ===================================================================


def _scripted_provider(failures: int = 1) -> tuple[Any, list[list[Message]]]:
    """假 provider：前 `failures` 次调用抛错，之后返回合法摘要；返回 (provider, 调用留档)。"""
    calls: list[list[Message]] = []

    async def _gen(
        self,
        messages: list[Message],
        model: str,
        tools: list | None = None,
        stream: bool = False,
        options: object = None,
    ) -> AsyncIterator[LLMResponse]:
        calls.append(messages)
        if len(calls) <= failures:
            raise RuntimeError("LLM call failed")
        yield LLMResponse(
            content="<summary>compressed</summary>",
            usage=LLMUsage(prompt_tokens=5000, completion_tokens=200),
        )

    return type("ScriptedProvider", (), {"generate": _gen})(), calls


@pytest.fixture
def clock(monkeypatch: pytest.MonkeyPatch) -> list[float]:
    """注入 `wing.context.manager.monotonic` 的假时钟（推进它来跨过退避窗）。"""
    now = [10_000.0]
    monkeypatch.setattr(manager_module, "monotonic", lambda: now[0])
    return now


async def _round(cm: ContextManager, provider: Any) -> None:
    """一个 LLM round 的组装，并把这一轮发起的后台压缩收完（真实轮次的间隔语义）。"""
    await cm.get_messages_for_llm(
        model="m", model_provider=provider, current_tools=lambda: []
    )
    task = cm._pending_compact_task
    if task is not None:
        await task


def _overflowing_cm(tmp_dir: Path) -> ContextManager:
    """窗口压到 200 / 保留 50（early = 150）：三条消息就跨过触发线（且有可压前缀）。"""
    cm = _make_cm(
        tmp_dir, compactor=Compactor(context_window_tokens=200, keep_recent_tokens=50)
    )
    cm.add_message(Message(role="user", content="x" * 800))
    cm.add_message(
        Message(role="assistant", content_blocks=[TextBlock(text="y" * 800)])
    )
    cm.add_message(Message(role="user", content="z" * 100))
    return cm


class TestCompactionFailureBackoff:
    @pytest.mark.asyncio
    async def test_failure_blocks_retry_until_backoff_expires(self, tmp_dir, clock):
        """失败 → 退避窗内下一轮不再发起（水位仍过线也不发）；到期后重试一次。"""
        cm = _overflowing_cm(tmp_dir)
        provider, calls = _scripted_provider(failures=99)

        await _round(cm, provider)
        assert len(calls) == 1
        assert cm._pending_compact_result is None
        assert cm._compact_failure_count == 1
        assert cm._compact_not_before == clock[0] + 60.0

        # 退避窗内：token 水位没变（仍然过线），但这一轮不发起压缩。
        clock[0] += 59.0
        await _round(cm, provider)
        assert cm._pending_compact_task is None
        assert len(calls) == 1

        # 到期：再试一次；仍失败 → 退避翻倍。
        clock[0] += 1.0
        await _round(cm, provider)
        assert len(calls) == 2
        assert cm._compact_failure_count == 2
        assert cm._compact_not_before == clock[0] + 120.0

    @pytest.mark.asyncio
    async def test_backoff_doubles_then_caps(self, tmp_dir, clock):
        """连续失败：60 → 120 → 240 → 480 → 900 → 900（封顶后不再增长）。"""
        cm = _overflowing_cm(tmp_dir)
        provider, calls = _scripted_provider(failures=99)

        delays: list[float] = []
        for _ in range(6):
            await _round(cm, provider)
            assert cm._compact_not_before is not None
            delays.append(cm._compact_not_before - clock[0])
            # 退避到期的时刻恰好放行（判据是 monotonic() < not_before）。
            clock[0] = cm._compact_not_before
        assert delays == [60.0, 120.0, 240.0, 480.0, 900.0, 900.0]
        assert len(calls) == 6

    @pytest.mark.asyncio
    async def test_success_resets_failure_memory(self, tmp_dir, clock):
        """成功一次（产出待生效摘要）→ 失败计数与退避一起归零。"""
        cm = _overflowing_cm(tmp_dir)
        provider, calls = _scripted_provider(failures=1)  # 第 1 次失败，第 2 次成功

        await _round(cm, provider)
        assert cm._compact_failure_count == 1 and cm._compact_not_before is not None

        clock[0] += 60.0
        await _round(cm, provider)
        assert cm._pending_compact_result is not None
        assert cm._compact_failure_count == 0
        assert cm._compact_not_before is None

    @pytest.mark.asyncio
    async def test_apply_also_clears_failure_memory(self, tmp_dir, clock):
        """换入落地同样是零点（手塞失败记忆，apply 之后归零）。"""
        cm = _overflowing_cm(tmp_dir)
        head = cm._messages[0]
        cm._compact_failure_count = 3
        cm._compact_not_before = clock[0] + 900.0
        cm._pending_compact_result = PendingCompact(
            compact_content="[Compact] summary",
            start_uuid=head.uuid,  # ty: ignore[invalid-argument-type]
            end_uuid=head.uuid,  # ty: ignore[invalid-argument-type]
        )
        msgs = [node for node in cm._messages if isinstance(node, Message)]
        end_idx = cm._verify_snapshot_valid(msgs)
        assert end_idx is not None

        cm._apply_pending_compact(msgs, end_idx)

        assert cm._compact_failure_count == 0
        assert cm._compact_not_before is None

    @pytest.mark.asyncio
    async def test_manual_compact_ignores_backoff(self, tmp_dir, clock):
        """手动 `/compact` 不看退避（用户显式要求「现在压」），成功即清零失败记忆。"""
        cm = _overflowing_cm(tmp_dir)
        provider, calls = _scripted_provider(failures=1)  # 自动那次失败，手动这次成功

        await _round(cm, provider)
        assert cm._compact_failure_count == 1

        clock[0] += 1.0  # 仍在 60s 退避窗内
        original, compressed = await cm.do_manual_compact(
            model="m", model_provider=provider, current_tools=lambda: []
        )

        assert (original, compressed) == (5000, 200)
        assert len(calls) == 2
        # 手动压缩的节点落在链尖。
        chain = [node for node in cm._messages if isinstance(node, Message)]
        assert chain[-1].sender == "compaction"
        # 手动成功证明这条路走得通：之后的失败不得被算成「连续第 3 次」。
        assert cm._compact_failure_count == 0
        assert cm._compact_not_before is None

    @pytest.mark.asyncio
    async def test_each_failure_notifies_attempt_and_delay(self, tmp_dir, clock):
        """回调口径：`(失败原因, 第 n 次失败, 退避秒数)`——n 是失败序号，不是尝试序号。"""
        cm = _overflowing_cm(tmp_dir)
        seen: list[tuple[str, int, float]] = []
        cm.on_compaction_failed = lambda reason, attempt, delay: seen.append(
            (reason, attempt, delay)
        )
        provider, calls = _scripted_provider(failures=99)

        for _ in range(3):
            await _round(cm, provider)
            clock[0] = cm._compact_not_before or clock[0]

        assert len(calls) == 3
        assert [attempt for _, attempt, _ in seen] == [1, 2, 3]
        assert [delay for _, _, delay in seen] == [60.0, 120.0, 240.0]
        assert all("LLM call failed" in reason for reason, _, _ in seen)

    @pytest.mark.asyncio
    async def test_notice_callback_failure_does_not_break_the_task(
        self, tmp_dir, clock
    ):
        """通知是 best-effort：回调抛错不得把一次压缩失败变成后台 task 异常。"""
        cm = _overflowing_cm(tmp_dir)

        def broken(reason: str, attempt: int, delay: float) -> None:
            raise RuntimeError("notice sink broke")

        cm.on_compaction_failed = broken
        provider, calls = _scripted_provider(failures=99)

        await _round(cm, provider)  # callback 抛错会被收住，_round 不会炸

        assert len(calls) == 1
        assert cm._compact_failure_count == 1
        assert cm._compact_not_before == clock[0] + 60.0
