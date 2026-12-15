"""自动压缩失败的可见信号：`notice` 的形状与接线（零协议变更）。

失败记忆 + 退避本身在 `context/manager.py`（单测见 `test_async_compact.py`）；
这里钉的是用户**看得到**的那一面：

- `compaction_failure_notice`：`attempt` 是第 n 次**失败**（不是第 n 次尝试），
  `max_attempts` 留空（重试无上限，不发明一个假的上限）；前两次 warning、连续第
  3 次起 error，error 级的可行动提示指向 `/rewind`——超窗时 `/compact` 发的同样
  是全上下文，同样超窗；
- 两条接线路径（构造 / `switch_template`）都把 `on_compaction_failed` 挂上；
- notice 走 agent 的 sink：`session_id` 与会话作用域的路由由它定型，不另起一套。
"""

from __future__ import annotations

import pytest

from wing.event import NoticeEvent, WingEvent, wire_dump
from wing.event_bus import event_bus
from wing.session import AgentTemplate
from wing.session.session import compaction_failure_notice

REASON = "can't extract summary"


class TestNoticeShape:
    def test_first_failures_are_warnings(self):
        for attempt, delay in ((1, 60.0), (2, 120.0)):
            event = compaction_failure_notice(REASON, attempt, delay)
            assert event.level == "warning", event
            assert event.attempt == attempt, event
            assert event.retry_in_s == delay, event
            assert event.max_attempts is None, "重试无上限：不发明 max_attempts"
            assert REASON in event.message, event.message
            assert f"第 {attempt} 次" in event.message, event.message
            assert f"最早 {delay:.0f}s 后于下一轮重试" in event.message, event.message

    def test_third_consecutive_failure_escalates_to_error(self):
        event = compaction_failure_notice(REASON, 3, 240.0)
        assert event.level == "error", event
        assert event.attempt == 3, event
        assert event.max_attempts is None, event
        # 可行动提示指向真走得通的那条（撞窗后 `/compact` 也是全上下文）。
        assert "/rewind" in event.message, event.message
        assert "最早 240s 后于下一轮重试" in event.message, event.message

    def test_wire_shape(self):
        payload = wire_dump(compaction_failure_notice(REASON, 1, 60.0))
        assert payload["type"] == "notice"
        assert payload["level"] == "warning"
        assert payload["attempt"] == 1
        assert payload["retry_in_s"] == 60.0
        assert "max_attempts" not in payload, payload
        assert "persist" not in payload, payload

    def test_not_persisted(self):
        assert compaction_failure_notice(REASON, 1, 60.0).persist is False


@pytest.mark.usefixtures("cleanup_event_bus")
class TestSessionWiring:
    @pytest.mark.asyncio
    async def test_construction_binds_the_callback(self, isolated_runtime):
        session = isolated_runtime.create_session()

        assert (
            session.context_manager.on_compaction_failed
            == session._publish_compaction_failed
        )

    @pytest.mark.asyncio
    async def test_switch_template_rebinds_the_callback(self, isolated_runtime):
        session = isolated_runtime.create_session()
        old_cm = session.context_manager

        await session.switch_template(
            AgentTemplate(name="default", model="gpt-4", provider_name="default")
        )

        assert session.context_manager is not old_cm
        assert (
            session.context_manager.on_compaction_failed
            == session._publish_compaction_failed
        )

    @pytest.mark.asyncio
    async def test_failure_reaches_subscribers_of_that_session(self, isolated_runtime):
        session = isolated_runtime.create_session()
        event_bus.route_attach("client-1", session.session_id)
        seen: list[WingEvent] = []
        event_bus.subscribe(seen.append)
        try:
            session._publish_compaction_failed(REASON, 1, 60.0)
        finally:
            event_bus.unsubscribe(seen.append)

        notices = [event for event in seen if isinstance(event, NoticeEvent)]
        assert len(notices) == 1, [type(event).__name__ for event in seen]
        notice = notices[0]
        assert notice.session_id == session.session_id
        assert notice.target is not None
        assert notice.target.client_ids == ["client-1"], notice.target
        assert notice.attempt == 1 and notice.retry_in_s == 60.0
        assert REASON in notice.message, notice.message
