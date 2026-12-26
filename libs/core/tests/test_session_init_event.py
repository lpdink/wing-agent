"""Tests for SessionInitEvent — session 初始化事件。

验证 _push_sync() 在 subscribe 时 emit SessionInitEvent，
以及事件字段正确性。
"""

from __future__ import annotations

import json
from typing import Any

import pytest

from wing.event import (
    EventTarget,
    SessionInitEvent,
    StreamCursor,
    TextEvent,
    wire_dump,
)
from wing.event_bus import event_bus
from wing.event_stream import EventStreamRegistry
from wing.common.utils import InvalidInputError

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")


@pytest.fixture
def runtime():
    """创建 WingRuntime 实例。"""
    from wing.runtime import WingRuntime

    return WingRuntime()


class TestSessionInitEvent:
    """SessionInitEvent emit 测试。"""

    @pytest.mark.asyncio
    async def test_session_init_emitted_on_subscribe(self, runtime: Any):
        """subscribe 时 _push_sync() emit SessionInitEvent。"""
        session = runtime.create_session()

        received: list = []
        event_bus.subscribe(lambda e: received.append(e))
        runtime.subscribe("test-client", session.session_id)

        # Find SessionInitEvent
        init_events = [e for e in received if isinstance(e, SessionInitEvent)]
        assert len(init_events) == 1

        init_event = init_events[0]
        assert init_event.type == "session_init"
        assert init_event.session_id == session.session_id
        assert isinstance(init_event.tools, list)
        assert isinstance(init_event.model, str)
        assert init_event.model != ""
        assert init_event.permission_mode in ("default", "bypassPermissions")
        assert isinstance(init_event.cwd, str)

    @pytest.mark.asyncio
    async def test_session_init_tools_list(self, runtime: Any):
        """SessionInitEvent.tools 包含 agent 的工具名。"""
        session = runtime.create_session()

        received: list = []
        event_bus.subscribe(lambda e: received.append(e))
        runtime.subscribe("test-client", session.session_id)

        init_events = [e for e in received if isinstance(e, SessionInitEvent)]
        assert len(init_events) == 1

        tools = init_events[0].tools
        assert isinstance(tools, list)
        assert len(tools) > 0

    @pytest.mark.asyncio
    async def test_session_init_permission_mode_yolo(self, runtime: Any):
        """yolo=true 时 permission_mode 为 'bypassPermissions'。"""
        from wing.session import AgentOverride

        session = runtime.create_session()

        # Set yolo via override
        override = AgentOverride(yolo=True)
        session.apply_agent_override(override)

        received: list = []
        event_bus.subscribe(lambda e: received.append(e))
        runtime.subscribe("test-client", session.session_id)

        init_events = [e for e in received if isinstance(e, SessionInitEvent)]
        assert len(init_events) == 1
        assert init_events[0].permission_mode == "bypassPermissions"

    @pytest.mark.asyncio
    async def test_session_init_permission_mode_default(self, runtime: Any):
        """yolo=false 时 permission_mode 为 'default'。"""
        session = runtime.create_session()

        received: list = []
        event_bus.subscribe(lambda e: received.append(e))
        runtime.subscribe("test-client", session.session_id)

        init_events = [e for e in received if isinstance(e, SessionInitEvent)]
        assert len(init_events) == 1
        assert init_events[0].permission_mode == "default"

    def test_session_init_serialization(self):
        """SessionInitEvent 可序列化为 JSON。"""
        event = SessionInitEvent(
            session_id="test-123",
            tools=["Read", "Write", "Edit", "Bash"],
            model="gpt-4o",
            permission_mode="bypassPermissions",
            cwd="/home/user",
        )
        data = event.model_dump()
        assert data["type"] == "session_init"
        assert data["tools"] == ["Read", "Write", "Edit", "Bash"]
        assert data["model"] == "gpt-4o"
        assert data["permission_mode"] == "bypassPermissions"
        assert data["cwd"] == "/home/user"

    @pytest.mark.asyncio
    async def test_sync_projection_drops_transport_cursor_metadata(self, runtime: Any):
        session = runtime.create_session()
        event = TextEvent(
            session_id=session.session_id,
            content="live",
            cursor=StreamCursor(
                epoch="e1", session_id=session.session_id, generation=0, seq=1
            ),
        )
        session.context_manager.get_active_events = lambda **_: [event]

        snapshot = session.sync_event()
        assert "cursor" not in snapshot.events[0]
        assert "baseline_cursor" not in snapshot.events[0]
        assert "bootstrap_id" not in snapshot.events[0]
        assert "fallback_reason" not in snapshot.events[0]

    @pytest.mark.asyncio
    async def test_runtime_replays_events_and_emits_completion(self, runtime: Any):
        session = runtime.create_session()
        stream = EventStreamRegistry()
        sent: list[tuple[str, str, str]] = []
        received: list = []
        event_bus.subscribe(received.append)
        runtime.configure_event_stream(
            stream,
            lambda client, payload, kind: sent.append((client, payload, kind)) or True,
        )
        event = TextEvent(
            session_id=session.session_id,
            content="gap",
            target=EventTarget(scope="session"),
        )
        stream.observe(event)

        runtime.subscribe(
            "client",
            session.session_id,
            replay=True,
            after=StreamCursor(
                epoch=stream.epoch,
                session_id=session.session_id,
                generation=0,
                seq=0,
            ),
        )
        assert any(kind == "text" for _, _, kind in sent)
        assert any(
            wire_dump(event)["cursor"]
            == StreamCursor.model_validate(json.loads(payload)["cursor"]).model_dump(
                mode="json"
            )
            for _, payload, kind in sent
            if kind == "text"
        )
        assert any(
            isinstance(item, SessionInitEvent) and item.recovery_complete
            for item in received
        )

    @pytest.mark.asyncio
    async def test_after_replay_disabled_uses_live_only_snapshot(self, runtime: Any):
        session = runtime.create_session()
        runtime.subscribe(
            "client",
            session.session_id,
            replay=False,
            after=StreamCursor(
                epoch="epoch",
                session_id=session.session_id,
                generation=0,
                seq=0,
            ),
        )

    @pytest.mark.asyncio
    async def test_invalid_after_with_stream_falls_back_to_snapshot(self, runtime: Any):
        session = runtime.create_session()
        runtime.configure_event_stream(EventStreamRegistry(), lambda *_: True)
        runtime.subscribe(
            "client",
            session.session_id,
            after={"epoch": "missing-fields"},
        )

    @pytest.mark.asyncio
    async def test_after_without_stream_falls_back_to_internal_snapshot(
        self, runtime: Any
    ):
        session = runtime.create_session()
        runtime.subscribe(
            "client",
            session.session_id,
            after=StreamCursor(
                epoch="epoch",
                session_id=session.session_id,
                generation=0,
                seq=0,
            ),
        )

    @pytest.mark.asyncio
    async def test_cursor_recovery_rejects_kinds_filter(self, runtime: Any):
        session = runtime.create_session()
        with pytest.raises(InvalidInputError, match="after cannot"):
            runtime.subscribe(
                "client",
                session.session_id,
                kinds=["text"],
                after={
                    "epoch": "e1",
                    "session_id": session.session_id,
                    "generation": 0,
                    "seq": 0,
                },
            )
