"""EventBus 单元测试——验证路由表、emit、scope 转换等行为逻辑."""

import pytest

from wing.common.utils import InvalidInputError
from wing.event import (
    DeliveredEvent,
    EventTarget,
    ReasoningEvent,
    SessionHistoryRefreshedEvent,
    TextEvent,
    TurnResultEvent,
    WingEvent,
)
from wing.event_bus import EventBus, normalize_event_kinds
from wing.event_stream import EventStreamRegistry
from wing.request_context import (
    reset_request_context,
    set_request_context,
)


@pytest.fixture
def bus():
    """创建干净的 EventBus 实例（不使用全局单例，避免测试间干扰）."""
    return EventBus()


class TestRoutingTable:
    """路由表操作：route_attach / route_detach / route_detach_client."""

    def test_reset_stream_generation_for_attached_registry(self, bus: EventBus):
        registry = EventStreamRegistry()
        bus.attach_stream_registry(registry)
        bus.reset_stream_generation("session-1")
        assert registry.current_cursor("session-1").generation == 1

    def test_route_attach(self, bus: EventBus):
        """route_attach 后，路由表记录 client → session 关联."""
        bus.route_attach("client-a", "session-1")
        assert bus.routing_table == {"client-a": {"session-1"}}

    def test_route_attach_multiple_sessions(self, bus: EventBus):
        """一个 client 可以订阅多个 session."""
        bus.route_attach("client-a", "session-1")
        bus.route_attach("client-a", "session-2")
        assert bus.routing_table == {"client-a": {"session-1", "session-2"}}

    def test_route_attach_multiple_clients(self, bus: EventBus):
        """多个 client 可以订阅同一个 session."""
        bus.route_attach("client-a", "session-1")
        bus.route_attach("client-b", "session-1")
        assert bus.routing_table == {
            "client-a": {"session-1"},
            "client-b": {"session-1"},
        }

    def test_route_detach(self, bus: EventBus):
        """route_detach 移除指定 client → session 关联."""
        bus.route_attach("client-a", "session-1")
        bus.route_attach("client-a", "session-2")
        bus.route_detach("client-a", "session-1")
        assert bus.routing_table == {"client-a": {"session-2"}}

    def test_route_detach_last_session_removes_client(self, bus: EventBus):
        """client 的最后一个 session detach 后，client 从路由表删除."""
        bus.route_attach("client-a", "session-1")
        bus.route_detach("client-a", "session-1")
        assert bus.routing_table == {}

    def test_route_detach_nonexistent(self, bus: EventBus):
        """detach 不存在的关联不报错."""
        bus.route_detach("client-x", "session-y")
        assert bus.routing_table == {}

    def test_route_detach_client(self, bus: EventBus):
        """route_detach_client 移除 client 所有关联."""
        bus.route_attach("client-a", "session-1")
        bus.route_attach("client-a", "session-2")
        bus.route_attach("client-b", "session-1")
        bus.route_detach_client("client-a")
        assert bus.routing_table == {"client-b": {"session-1"}}
        assert bus.subscribers_of("session-1") == {"client-b"}
        assert bus.subscribers_of("session-2") == set()

    def test_routing_views_are_snapshots(self, bus: EventBus):
        bus.route_attach("client-a", "session-1")
        bus.routing_table["client-a"].clear()
        bus.subscribers_of("session-1").clear()
        assert bus.routing_table == {"client-a": {"session-1"}}
        assert bus.subscribers_of("session-1") == {"client-a"}

    def test_route_detach_client_nonexistent(self, bus: EventBus):
        """detach 不存在的 client 不报错."""
        bus.route_detach_client("client-x")
        assert bus.routing_table == {}


class TestEmitScopeSession:
    """scope="session"：EventBus 查路由表，转换为 scope="client" + client_ids."""

    def test_session_scope_with_matching_route(self, bus: EventBus):
        """session 事件发给订阅了该 session 的 client."""
        bus.route_attach("client-a", "session-1")
        bus.route_attach("client-b", "session-1")
        bus.route_attach("client-c", "session-2")

        received = []
        bus.subscribe(lambda e: received.append(e))

        bus.emit(
            TextEvent(
                session_id="session-1",
                content="hello",
                target=EventTarget(scope="session"),
            )
        )

        assert len(received) == 1
        event = received[0]
        assert event.target.scope == "client"
        assert set(event.target.client_ids) == {"client-a", "client-b"}

    def test_session_scope_no_matching_route(self, bus: EventBus):
        """session 事件没有订阅者 → client_ids 为空."""
        received = []
        bus.subscribe(lambda e: received.append(e))

        bus.emit(
            TextEvent(
                session_id="session-unknown",
                content="hello",
                target=EventTarget(scope="session"),
            )
        )

        assert len(received) == 1
        event = received[0]
        assert event.target.scope == "client"
        assert event.target.client_ids == []

    def test_session_scope_no_session_id(self, bus: EventBus):
        """session 事件没有 session_id → client_ids 为空."""
        received = []
        bus.subscribe(lambda e: received.append(e))

        bus.emit(
            TextEvent(
                content="hello",
                target=EventTarget(scope="session"),
            )
        )

        assert len(received) == 1
        assert received[0].target.client_ids == []


class TestEmitScopeGlobal:
    """scope="global"：事件发给所有 subscriber，target 不变."""

    def test_global_scope(self, bus: EventBus):
        """global 事件 target 保持 scope="global"."""
        bus.route_attach("client-a", "session-1")

        received = []
        bus.subscribe(lambda e: received.append(e))

        bus.emit(
            DeliveredEvent(
                target=EventTarget(scope="global"),
            )
        )

        assert len(received) == 1
        assert received[0].target.scope == "global"
        assert received[0].target.client_ids == []


class TestEmitScopeClient:
    """scope="client"：投递者直接指定 client_ids，EventBus 不查路由表."""

    def test_client_scope(self, bus: EventBus):
        """client 事件直接指定 client_ids，EventBus 不修改."""
        received = []
        bus.subscribe(lambda e: received.append(e))

        bus.emit(
            DeliveredEvent(
                target=EventTarget(scope="client", client_ids=["client-a", "client-b"]),
            )
        )

        assert len(received) == 1
        assert received[0].target.scope == "client"
        assert received[0].target.client_ids == ["client-a", "client-b"]


class TestEmitDefaultScope:
    """没有指定 target → fallback to scope="global"."""

    def test_no_target_defaults_to_global(self, bus: EventBus):
        """事件没有 target → EventBus 设为 scope="global"."""
        received = []
        bus.subscribe(lambda e: received.append(e))

        bus.emit(DeliveredEvent())

        assert len(received) == 1
        assert received[0].target.scope == "global"


class TestContextvars:
    """contextvars auto-inject request_id / session_id."""

    def test_request_id_auto_inject(self, bus: EventBus):
        """set_request_context(request_id=...) 后，auto-inject request_id。"""
        received = []
        bus.subscribe(lambda e: received.append(e))

        token = set_request_context(request_id="req-123")
        bus.emit(DeliveredEvent())
        reset_request_context(token)

        assert received[0].request_id == "req-123"

    def test_session_id_auto_inject(self, bus: EventBus):
        """set_request_context(session_id=...) 后，auto-inject session_id。"""
        received = []
        bus.subscribe(lambda e: received.append(e))

        token = set_request_context(session_id="session-1")
        bus.emit(TextEvent(content="test"))
        reset_request_context(token)

        assert received[0].session_id == "session-1"

    def test_request_id_overrides(self, bus: EventBus):
        """RequestContext request_id 覆盖事件的 request_id。"""
        received = []
        bus.subscribe(lambda e: received.append(e))

        token = set_request_context(request_id="req-ctx")
        bus.emit(DeliveredEvent(request_id="req-explicit"))
        reset_request_context(token)

        assert received[0].request_id == "req-ctx"

    def test_no_context_keeps_event_request_id(self, bus: EventBus):
        """没有设置 RequestContext 时，事件 request_id 保持原值。"""
        received = []
        bus.subscribe(lambda e: received.append(e))

        bus.emit(DeliveredEvent(request_id="req-explicit"))
        assert received[0].request_id == "req-explicit"


class TestSubscribeUnsubscribe:
    """subscribe / unsubscribe 管理 subscriber 列表."""

    def test_subscribe_and_receive(self, bus: EventBus):
        """subscribe 后收到事件."""
        received = []
        bus.subscribe(lambda e: received.append(e))
        bus.emit(DeliveredEvent())
        assert len(received) == 1

    def test_multiple_subscribers(self, bus: EventBus):
        """多个 subscriber 都收到事件."""
        received_a = []
        received_b = []
        bus.subscribe(lambda e: received_a.append(e))
        bus.subscribe(lambda e: received_b.append(e))
        bus.emit(DeliveredEvent())
        assert len(received_a) == 1
        assert len(received_b) == 1

    def test_unsubscribe_no_receive(self, bus: EventBus):
        """unsubscribe 后不再收到事件."""
        received = []

        def callback(e):
            received.append(e)

        bus.subscribe(callback)
        bus.unsubscribe(callback)
        bus.emit(DeliveredEvent())
        assert len(received) == 0

    def test_subscriber_error_does_not_block(self, bus: EventBus):
        """一个 subscriber 报错不阻断其他 subscriber."""
        received_good = []

        def bad_callback(e):
            raise ValueError("boom")

        bus.subscribe(bad_callback)
        bus.subscribe(lambda e: received_good.append(e))
        bus.emit(DeliveredEvent())
        assert len(received_good) == 1

    def test_subscriber_count(self, bus: EventBus):
        """subscriber_count 正确反映 subscriber 数量."""
        assert bus.subscriber_count == 0

        def callback1(e):
            pass

        def callback2(e):
            pass

        bus.subscribe(callback1)
        assert bus.subscriber_count == 1
        bus.subscribe(callback2)
        assert bus.subscriber_count == 2
        bus.unsubscribe(callback1)
        assert bus.subscriber_count == 1


def test_owner_expiry_during_emit_keeps_later_subscribers(bus: EventBus):
    received = []

    class Owner:
        def on_event(self, event):
            received.append(event)

    owners = [Owner()]
    bus.subscribe_weak(owners[0], Owner.on_event)
    bus.subscribe(lambda _event: owners.clear())
    bus.subscribe(received.append)
    assert bus.subscriber_count == 3

    event = DeliveredEvent()
    bus.emit(event)
    assert received == [event, event]
    assert bus.subscriber_count == 2

    later = DeliveredEvent()
    bus.emit(later)
    assert received == [event, event, later]


def test_weak_subscription_rejects_a_bound_callback(bus: EventBus):
    class Owner:
        def on_event(self, event):
            pass

    owner = Owner()
    with pytest.raises(TypeError, match="requires an unbound callback"):
        bus.subscribe_weak(owner, owner.on_event)  # ty: ignore[invalid-argument-type]
    assert bus.subscriber_count == 0


class TestSessionScopeWithRoutingChanges:
    """路由表变更后，session scope 事件的目标随之变化."""

    def test_client_order_and_target_snapshots(self, bus: EventBus):
        bus.route_attach("a", "other")
        bus.route_attach("b", "shared")
        bus.route_attach("a", "shared")
        bus.route_attach("a", "shared")
        bus.route_detach("a", "missing")

        first = DeliveredEvent(session_id="shared", target=EventTarget(scope="session"))
        bus.emit(first)
        assert first.target is not None and first.target.client_ids == ["a", "b"]
        first.target.client_ids.clear()

        second = DeliveredEvent(
            session_id="shared", target=EventTarget(scope="session")
        )
        bus.emit(second)
        bus.route_detach_client("a")
        bus.route_attach("a", "shared")
        assert second.target is not None and second.target.client_ids == ["a", "b"]

        third = DeliveredEvent(session_id="shared", target=EventTarget(scope="session"))
        bus.emit(third)
        assert third.target is not None and third.target.client_ids == ["b", "a"]

    def test_attach_after_first_emit(self, bus: EventBus):
        """新增订阅后，下一次 emit 包含新 client."""
        received = []
        bus.subscribe(lambda e: received.append(e))

        bus.route_attach("client-a", "session-1")

        bus.emit(
            TextEvent(
                session_id="session-1",
                content="first",
                target=EventTarget(scope="session"),
            )
        )
        assert set(received[0].target.client_ids) == {"client-a"}

        bus.route_attach("client-b", "session-1")

        bus.emit(
            TextEvent(
                session_id="session-1",
                content="second",
                target=EventTarget(scope="session"),
            )
        )
        assert set(received[1].target.client_ids) == {"client-a", "client-b"}

    def test_detach_after_emit(self, bus: EventBus):
        """移除订阅后，下一次 emit 不包含该 client."""
        received = []
        bus.subscribe(lambda e: received.append(e))

        bus.route_attach("client-a", "session-1")
        bus.route_attach("client-b", "session-1")

        bus.emit(
            TextEvent(
                session_id="session-1",
                content="first",
                target=EventTarget(scope="session"),
            )
        )
        assert set(received[0].target.client_ids) == {"client-a", "client-b"}

        bus.route_detach("client-a", "session-1")

        bus.emit(
            TextEvent(
                session_id="session-1",
                content="second",
                target=EventTarget(scope="session"),
            )
        )
        assert set(received[1].target.client_ids) == {"client-b"}


def emit_recipients(bus: EventBus, event: WingEvent) -> list[str]:
    """emit 一个事件，返回它算出来的收件人（emit 会把 target 注入回事件）."""
    bus.emit(event)
    assert event.target is not None
    return event.target.client_ids


def reasoning() -> ReasoningEvent:
    return ReasoningEvent(
        session_id="session-1", content="thinking", target=EventTarget(scope="session")
    )


def turn_result() -> TurnResultEvent:
    return TurnResultEvent(session_id="session-1", target=EventTarget(scope="session"))


def history_refresh() -> SessionHistoryRefreshedEvent:
    return SessionHistoryRefreshedEvent(
        session_id="session-1",
        pending_user_messages=[],
        status="idle",
        target=EventTarget(scope="session"),
    )


class TestKindsWhitelist:
    """route_attach(kinds=…)：实时事件在 emit 里按白名单筛收件人.

    三个取值各有明确含义（反了就是静默全量 / 静默全丢）：
      - None（请求里的 null / 缺省）= 全部事件
      - [] = 一个实时事件都不收
      - 其它 = 只收这些 type
    """

    def test_narrow_subscriber_skips_other_types_and_the_wide_one_keeps_them(
        self, bus: EventBus
    ):
        bus.route_attach("narrow", "session-1", kinds=["turn_result"])
        bus.route_attach("wide", "session-1")

        assert emit_recipients(bus, reasoning()) == ["wide"]
        # 白名单放行的那种 type，两条订阅都收得到。
        assert emit_recipients(bus, turn_result()) == ["narrow", "wide"]

    def test_empty_kinds_means_no_live_event_at_all(self, bus: EventBus):
        """[] 是「一条都不收」，不是「全部」."""
        bus.route_attach("silent", "session-1", kinds=[])
        bus.route_attach("wide", "session-1")

        assert emit_recipients(bus, reasoning()) == ["wide"]
        assert emit_recipients(bus, turn_result()) == ["wide"]

        bus.route_detach("wide", "session-1")
        assert emit_recipients(bus, turn_result()) == []
        # 收窄事件流不是取消订阅：逐出钉住 / _publish_history_refresh 仍认这条关系。
        assert bus.subscribers_of("session-1") == {"silent"}
        assert bus.routing_table == {"silent": {"session-1"}}

    def test_reattach_replaces_the_whitelist(self, bus: EventBus):
        """同一个 client 重复订阅 = 刷新订阅意图：后者覆盖，不是并集."""
        bus.route_attach("client-a", "session-1")
        bus.route_attach("client-b", "session-1")
        assert emit_recipients(bus, reasoning()) == ["client-a", "client-b"]

        bus.route_attach("client-a", "session-1", kinds=["turn_result"])
        assert emit_recipients(bus, reasoning()) == ["client-b"]

        # 再宽回来（None = 全部）；入表序号没变，收件人顺序照旧。
        bus.route_attach("client-a", "session-1")
        assert emit_recipients(bus, reasoning()) == ["client-a", "client-b"]

    def test_detach_forgets_the_whitelist(self, bus: EventBus):
        bus.route_attach("client-a", "session-1", kinds=["turn_result"])
        bus.route_detach("client-a", "session-1")
        assert emit_recipients(bus, turn_result()) == []

        # 重新挂上是一次全新的订阅：默认收全部事件（旧白名单不能残留）。
        bus.route_attach("client-a", "session-1")
        assert emit_recipients(bus, reasoning()) == ["client-a"]

    def test_history_refresh_is_a_routed_event_so_kinds_filters_it_too(
        self, bus: EventBus
    ):
        """压缩后重建历史的那份快照走路由（scope=session），同样受 kinds 管。

        `SubscribeRequest.kinds` 的描述里写死了这条边界：`replay` 只管订阅那一
        刻的 `sync_session`，`session_history_refreshed` 要收就得写进白名单。
        """
        bus.route_attach("narrow", "session-1", kinds=["turn_result"])
        bus.route_attach("wide", "session-1")

        assert emit_recipients(bus, history_refresh()) == ["wide"]

        bus.route_attach(
            "narrow", "session-1", kinds=["turn_result", "session_history_refreshed"]
        )
        assert emit_recipients(bus, history_refresh()) == ["narrow", "wide"]

    def test_detach_client_forgets_the_whitelist(self, bus: EventBus):
        bus.route_attach("client-a", "session-1", kinds=["turn_result"])
        bus.route_attach("client-b", "session-1", kinds=["turn_result"])
        bus.route_detach_client("client-a")

        assert emit_recipients(bus, turn_result()) == ["client-b"]
        bus.route_attach("client-a", "session-1")
        assert emit_recipients(bus, reasoning()) == ["client-a"]

    def test_unknown_kind_is_rejected_not_silently_dropped(self, bus: EventBus):
        with pytest.raises(InvalidInputError, match="unknown event kind"):
            bus.route_attach("client-a", "session-1", kinds=["turn_ressult"])
        # 拒绝发生在改动路由表之前：不留半条订阅。
        assert bus.routing_table == {}
        assert bus.subscribers_of("session-1") == set()

    def test_normalize_keeps_the_three_meanings_apart(self):
        assert normalize_event_kinds(None) is None
        assert normalize_event_kinds([]) == frozenset()
        assert normalize_event_kinds(["turn_result"]) == frozenset({"turn_result"})
