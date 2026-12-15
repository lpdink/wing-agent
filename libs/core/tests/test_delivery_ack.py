"""送达 ack（``DeliveredEvent``）与拒绝的时序。

被守的不变量（``SessionManager._post`` 的 docstring 写下的总原则）：

- **所有输入校验（空正文、UTF-8、媒体引用、``request_id``、waiter 准入、
  ``sender``/``origin_session_id``、命令展开）都发生在 ``DeliveredEvent`` 之前**
  —— ack 是「网关收下了」的承诺，被拒的输入不该拿到它；
- 已知状态类（会话正在拆解，``Agent.closing``）同样在 ack 之前；
- 被拒的输入零副作用：不改 metadata（``last_interaction`` 不动）、不进队列；
- ``/`` 开头的空分词（``"/"``、``"///"``、``"/   "``）**不是命令**，按字面投递，
  不抛异常（``/nope x`` 今天就是字面投递）；
- 定向答复（``tool_call_id`` 非空）不套空正文判据（空文本是合法提交路径），
  但 UTF-8 校验照旧无分管它。
"""

from __future__ import annotations

import asyncio
import hashlib
from pathlib import Path
from typing import Any

import pytest

from _support import png_bytes
from wing.agent import SessionBusyError
from wing.commands import (
    expand_prompt_command,
    load_prompt_command_from_file,
    magic_registry,
)
from wing.common.utils import InvalidInputError
from wing.event import DeliveredEvent
from wing.event_bus import event_bus
from wing.schema import MediaRef, require_deliverable

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")

REJECTED_EMPTY = "message content or media is required"
REJECTED_UTF8 = (
    "message content must be UTF-8 encodable (lone surrogates are not valid UTF-8)"
)
BUSY = "session is replacing or shutting down its agent"


@pytest.fixture
def runtime():
    """创建 WingRuntime 实例。"""
    from wing.runtime import WingRuntime

    return WingRuntime()


async def _stop_worker(agent: Any) -> None:
    """停止自动 worker，手动控制处理时机。"""
    agent._worker.cancel()
    try:
        await agent._worker
    except (Exception, asyncio.CancelledError):
        pass


def _ref(data: bytes) -> MediaRef:
    return MediaRef(
        id=hashlib.sha256(data).hexdigest(),
        mime="image/png",
        bytes=len(data),
        width=4,
        height=4,
        name="a.png",
    )


def _delivered(events: list[Any]) -> list[DeliveredEvent]:
    return [e for e in events if isinstance(e, DeliveredEvent)]


class TestLiteralSlashIsNotACommand:
    """`/` 开头的空分词不是命令：按字面投递（今天 `list index out of range`）。"""

    @pytest.mark.asyncio
    @pytest.mark.parametrize("content", ["/", "///", "/   ", "// "])
    async def test_slash_only_content_is_delivered_literally(
        self, runtime: Any, content: str
    ):
        session = runtime.create_session()
        await _stop_worker(session.agent)
        events: list[Any] = []
        event_bus.subscribe(events.append)

        await runtime.post(content, session_id=session.session_id)

        assert len(_delivered(events)) == 1, content
        queued = session.agent._inbox.drain()
        assert [item.message.content for item in queued] == [content], content

    @pytest.mark.asyncio
    async def test_matching_command_still_expands(self, runtime: Any, tmp_path: Path):
        """回归：真的命中 prompt 命令时照旧展开（空判 `if parts:` 不吞合法命令）。"""
        md_file = tmp_path / "cmd-probe.md"
        md_file.write_text(
            "---\nname: cmd-probe\ndescription: probe\n---\n\nexpanded $ARGUMENTS",
            encoding="utf-8",
        )
        cmd = load_prompt_command_from_file(md_file)
        assert cmd is not None
        magic_registry.register_command(cmd)
        try:
            session = runtime.create_session()
            await _stop_worker(session.agent)
            await runtime.post("/cmd-probe hi", session_id=session.session_id)
            queued = session.agent._inbox.drain()
            assert (
                queued[0].message.content == "expanded hi <user_input>hi</user_input>"
            )
        finally:
            magic_registry.remove_by_source("prompt")


class TestRejectionHappensBeforeAck:
    """输入校验 → 无 ack、零副作用；状态校验（closing）同理。"""

    @pytest.mark.asyncio
    async def test_empty_content_without_media_is_rejected_before_ack(
        self, runtime: Any
    ):
        session = runtime.create_session()
        await _stop_worker(session.agent)
        before = session.store.load_metadata(session.session_id)
        events: list[Any] = []
        event_bus.subscribe(events.append)

        with pytest.raises(InvalidInputError) as excinfo:
            await runtime.post("", request_id="rid-1", session_id=session.session_id)

        assert str(excinfo.value) == REJECTED_EMPTY
        assert _delivered(events) == []
        assert not session.agent.has_pending_input
        assert session.store.load_metadata(session.session_id) == before
        assert session.last_interaction is None

        # 被拒的输入不消费 request_id：同一 id 重发合法正文照常放行。
        await runtime.post("hello", request_id="rid-1", session_id=session.session_id)
        assert len(_delivered(events)) == 1
        assert [i.request_id for i in session.agent._inbox.drain()] == ["rid-1"]

    @pytest.mark.asyncio
    async def test_lone_surrogate_is_rejected_before_ack(self, runtime: Any):
        session = runtime.create_session()
        await _stop_worker(session.agent)
        before = session.store.load_metadata(session.session_id)
        events: list[Any] = []
        event_bus.subscribe(events.append)

        with pytest.raises(InvalidInputError) as excinfo:
            await runtime.post("\ud800", session_id=session.session_id)

        assert str(excinfo.value) == REJECTED_UTF8
        assert _delivered(events) == []
        assert not session.agent.has_pending_input
        assert session.store.load_metadata(session.session_id) == before

    @pytest.mark.asyncio
    async def test_empty_prompt_command_lands_on_empty_content_rejection(
        self, runtime: Any, tmp_path: Path
    ):
        """空模板的 prompt 命令展开成空串 → 落到空正文 400，同样没有 ack。"""
        md_file = tmp_path / "hollow.md"
        md_file.write_text(
            "---\nname: hollow\ndescription: empty template\n---\n\n",
            encoding="utf-8",
        )
        cmd = load_prompt_command_from_file(md_file)
        assert cmd is not None
        magic_registry.register_command(cmd)
        try:
            assert expand_prompt_command("hollow", "") == ""
            session = runtime.create_session()
            await _stop_worker(session.agent)
            before = session.store.load_metadata(session.session_id)
            events: list[Any] = []
            event_bus.subscribe(events.append)

            with pytest.raises(InvalidInputError) as excinfo:
                await runtime.post("/hollow", session_id=session.session_id)

            assert str(excinfo.value) == REJECTED_EMPTY
            assert _delivered(events) == []
            assert session.store.load_metadata(session.session_id) == before
        finally:
            magic_registry.remove_by_source("prompt")

    @pytest.mark.asyncio
    async def test_closing_agent_is_rejected_before_ack(self, runtime: Any):
        """会话正在拆解（公开路径 `agent.shutdown()`）→ 无 ack、无副作用。"""
        session = runtime.create_session()
        agent = session.agent
        await _stop_worker(agent)
        assert agent.closing is False
        before = session.store.load_metadata(session.session_id)
        events: list[Any] = []
        event_bus.subscribe(events.append)

        await agent.shutdown()
        assert agent.closing is True

        with pytest.raises(SessionBusyError) as excinfo:
            await runtime.post("hello", session_id=session.session_id)

        assert str(excinfo.value) == BUSY
        assert _delivered(events) == []
        assert session.store.load_metadata(session.session_id) == before
        assert session.last_interaction is None

    @pytest.mark.asyncio
    async def test_invalid_input_wins_over_closing_agent(self, runtime: Any):
        """顺序：输入非法优先报 400（`InvalidInputError`），不是 409。"""
        session = runtime.create_session()
        await _stop_worker(session.agent)
        await session.agent.shutdown()

        with pytest.raises(InvalidInputError) as excinfo:
            await runtime.post("", session_id=session.session_id)

        assert str(excinfo.value) == REJECTED_EMPTY


class TestAcceptedInputsStillDeliver:
    """被放过的输入照常收 ack —— 提前的是校验，不是放行门槛。"""

    @pytest.mark.asyncio
    async def test_empty_content_with_media_is_delivered(self, runtime: Any):
        session = runtime.create_session()
        await _stop_worker(session.agent)
        data = png_bytes(payload=b"pure-image")
        ref = _ref(data)
        session.store.write_media(session.session_id, ref.id, data)
        events: list[Any] = []
        event_bus.subscribe(events.append)

        await runtime.post("", session_id=session.session_id, media=[ref])

        assert len(_delivered(events)) == 1
        queued = session.agent._inbox.drain()
        assert queued[0].message.content == ""
        assert [r.id for r in queued[0].message.media or []] == [ref.id]

    @pytest.mark.asyncio
    async def test_directed_answer_with_empty_text_is_delivered(self, runtime: Any):
        """`tool_call_id` 分支不套空正文判据（空文本是合法提交路径之一）。"""
        session = runtime.create_session()
        agent = session.agent
        await _stop_worker(agent)
        future = agent._inbox.register_waiter("tc-empty")
        events: list[Any] = []
        event_bus.subscribe(events.append)

        await runtime.post("", session_id=session.session_id, tool_call_id="tc-empty")

        assert future.result() == ""
        assert len(_delivered(events)) == 1

    @pytest.mark.asyncio
    async def test_directed_answer_with_lone_surrogate_is_rejected_before_ack(
        self, runtime: Any
    ):
        """UTF-8 校验无条件：定向答复的空正文放行，但孤代字符照样在 ack 前被拒。"""
        session = runtime.create_session()
        agent = session.agent
        await _stop_worker(agent)
        future = agent._inbox.register_waiter("tc-surrogate")
        events: list[Any] = []
        event_bus.subscribe(events.append)

        with pytest.raises(InvalidInputError) as excinfo:
            await runtime.post(
                "\ud800", session_id=session.session_id, tool_call_id="tc-surrogate"
            )

        assert str(excinfo.value) == REJECTED_UTF8
        assert _delivered(events) == []
        assert not future.done()


class TestDeliverableGateHasOneJudgement:
    """空正文判据只有一份，两个落点（`_post` 与 `Inbox.post`）各自受它保护。"""

    def test_require_deliverable_rules(self):
        require_deliverable("hi", None)
        require_deliverable("", [_ref(png_bytes(payload=b"pure-image"))])  # 纯图合法
        for content, media in (("", None), ("", [])):
            with pytest.raises(InvalidInputError) as excinfo:
                require_deliverable(content, media)
            assert str(excinfo.value) == REJECTED_EMPTY

    @pytest.mark.asyncio
    async def test_inbox_post_keeps_the_fallback_gate(self):
        """绕过 `SessionManager._post` 直接走 inbox 时仍被同一句判据拒。"""
        from wing.agent.inbox import Inbox

        with pytest.raises(InvalidInputError) as excinfo:
            await Inbox().post("")

        assert str(excinfo.value) == REJECTED_EMPTY
