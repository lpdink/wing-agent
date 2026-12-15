# wing/event_bus.py
"""
wing/event_bus.py — 全局事件总线

单例 EventBus，所有事件统一投递。按 session_id 查找收件人，
注入 EventTarget 供 Gateway 转发。

设计约束：
  - 单例：全局唯一，被所有模块引用
  - 同步 emit：不阻塞 agent，subscriber 自行调度异步
  - scope 由投递者指定：投递者知道事件应该发给谁
    - scope="session"：发给订阅了该 session_id 的所有 client
    - scope="global"：发给所有 client
  - request_id / session_id 由 RequestContext 维护，
    WingRuntime 在协程开头 set_request_context()
"""

from __future__ import annotations

from bisect import insort
from collections.abc import Callable
from itertools import count
from time import perf_counter
from weakref import ReferenceType, ref

from wing.common.logger import log
from wing.event import EVENT_TYPES, EventTarget, WingEvent
from wing.request_context import get_request_context
from wing.telemetry.registry import registry

_event_bus_events = registry.counter(
    "wing_event_bus_events_total", "Events emitted through the event bus", ("type",)
)
_event_bus_fanout = registry.histogram(
    "wing_event_bus_fanout_seconds",
    "Time spent invoking event bus subscribers for one event",
    buckets=(
        0.0001,
        0.00025,
        0.0005,
        0.001,
        0.0025,
        0.005,
        0.01,
        0.025,
        0.05,
        0.1,
        0.25,
        0.5,
        1,
    ),
)
_event_bus_subscriber_errors = registry.counter(
    "wing_event_bus_subscriber_errors_total",
    "Exceptions raised by event bus subscribers",
)


Subscriber = Callable[["WingEvent"], None]


class EventBus:
    """同步向订阅者投递事件，回调收到已定型的 event.target。

    route_attach / route_detach 只维护路由。
    """

    def __init__(self) -> None:
        self._subscribers: list[Subscriber] = []
        self._sessions_by_client: dict[str, tuple[int, set[str]]] = {}
        self._clients_by_session: dict[str, list[str]] = {}
        self._client_order = count()

    def emit(self, event: "WingEvent") -> None:
        """投递事件：根据 scope 查路由表，计算 EventTarget，注入到 event.target。

        scope 由投递者指定：
          - "session"：按 session_id（缺省取 RequestContext）查路由表，
            构造 EventTarget(scope="client", client_ids=[...])
          - "global"：使用 EventTarget(scope="global")
          - "client"：投递者直接指定 client_ids

        Gateway 只看到 "global" 或 "client" + client_ids，不感知 session_id。
        """
        event_type = event.type
        _event_bus_events.inc(type=event_type if event_type in EVENT_TYPES else "other")

        # 从 RequestContext 注入 request_id / session_id
        ctx = get_request_context()
        if ctx.request_id is not None:
            event.request_id = ctx.request_id
        if ctx.session_id is not None and event.session_id is None:
            event.session_id = ctx.session_id

        target = event.target
        if target is None:
            event.target = EventTarget(scope="global", client_ids=[])
        elif target.scope == "session":
            sid = event.session_id
            clients = self._clients_by_session.get(sid) if sid is not None else None
            # Pydantic 校验 client_ids 时复制列表，保持收件人快照与索引独立。
            event.target = EventTarget(scope="client", client_ids=clients or [])

        started = perf_counter()
        for callback in self._subscribers:
            try:
                callback(event)
            except Exception as e:
                _event_bus_subscriber_errors.inc()
                log.error(f"EventBus subscriber error: {e}")
        _event_bus_fanout.observe(perf_counter() - started)

    def subscribe(self, callback: Subscriber) -> None:
        self._subscribers.append(callback)

    def subscribe_weak[T](
        self, owner: T, callback: Callable[[T, WingEvent], None]
    ) -> None:
        """owner 回收时自动退订，callback 以未绑定方法传入。"""
        if getattr(callback, "__self__", None) is not None:
            raise TypeError("subscribe_weak requires an unbound callback")

        def dispatch(event: WingEvent) -> None:
            if (current := owner_ref()) is not None:
                callback(current, event)

        def remove(_: ReferenceType[T]) -> None:
            # GC 可能发生在 emit 回调内。替换列表让本轮迭代继续走完。
            self._subscribers = [
                sub for sub in self._subscribers if sub is not dispatch
            ]

        owner_ref = ref(owner, remove)
        self.subscribe(dispatch)

    def unsubscribe(self, callback: Subscriber) -> None:
        try:
            self._subscribers.remove(callback)
        except ValueError:
            log.warning(f"Attempted to unsubscribe unknown callback: {callback}")

    def route_attach(self, client_id: str, session_id: str) -> None:
        route = self._sessions_by_client.get(client_id)
        if route is None:
            route = (next(self._client_order), set())
            self._sessions_by_client[client_id] = route
        _, sessions = route
        if session_id in sessions:
            return
        sessions.add(session_id)
        # EventTarget 的收件人顺序取决于各客户端首次入表的时刻。
        insort(
            self._clients_by_session.setdefault(session_id, []),
            client_id,
            key=lambda cid: self._sessions_by_client[cid][0],
        )

    def route_detach(self, client_id: str, session_id: str) -> None:
        route = self._sessions_by_client.get(client_id)
        if route is None or session_id not in route[1]:
            return
        _, sessions = route
        sessions.remove(session_id)
        if not sessions:
            del self._sessions_by_client[client_id]
        self._detach_from_session(client_id, session_id)

    def route_detach_client(self, client_id: str) -> None:
        route = self._sessions_by_client.pop(client_id, None)
        if route is not None:
            for session_id in route[1]:
                self._detach_from_session(client_id, session_id)

    def _detach_from_session(self, client_id: str, session_id: str) -> None:
        clients = self._clients_by_session[session_id]
        clients.remove(client_id)
        if not clients:
            del self._clients_by_session[session_id]

    def subscribers_of(self, session_id: str) -> set[str]:
        """订阅了指定 session 的 client_id 集合（逐出钉住判据）。"""
        return set(self._clients_by_session.get(session_id, ()))

    @property
    def routing_table(self) -> dict[str, set[str]]:
        return {
            client_id: sessions.copy()
            for client_id, (_, sessions) in self._sessions_by_client.items()
        }

    def routed_sessions(self) -> list[str]:
        """当前有订阅者的 session_id 快照（「发给所有正在看的会话」的信号用）。

        返回副本：遍历时对每个会话 emit 不会改路由表，但快照让这件事不成为前提。
        """
        return list(self._clients_by_session)

    @property
    def subscriber_count(self) -> int:
        return len(self._subscribers)


event_bus = EventBus()
registry.gauge(
    "wing_event_bus_subscribers",
    "Current subscribers of the process event bus",
    read=lambda: event_bus.subscriber_count,
)
