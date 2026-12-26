# wing/event_bus.py
"""
wing/event_bus.py — 全局事件总线

单例 EventBus，所有事件统一投递。按 session_id 查找收件人，
注入 EventTarget 供 Gateway 转发。

设计约束：
  - 单例：全局唯一，被所有模块引用
  - 同步 emit：不阻塞 agent，subscriber 自行调度异步
  - scope 由投递者指定：投递者知道事件应该发给谁
    - scope="session"：发给订阅了该 session_id、且订阅的 kinds 白名单放行这种
      type 的 client（`route_attach(kinds=…)`；白名单缺省 = 全部）
    - scope="global"：发给所有 client
  - request_id / session_id 由 RequestContext 维护，
    WingRuntime 在协程开头 set_request_context()
"""

from __future__ import annotations

from bisect import insort
from collections.abc import Callable, Collection
from itertools import count
from time import perf_counter
from weakref import ReferenceType, ref
from typing import TYPE_CHECKING

from wing.common.logger import log
from wing.common.utils import InvalidInputError
from wing.event import EVENT_TYPES, EventTarget, WingEvent
from wing.request_context import get_request_context
from wing.telemetry.registry import registry

if TYPE_CHECKING:
    from wing.event_stream import EventStreamRegistry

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

#: 一条订阅的实时事件白名单：``None`` = 全部，空集 = 一条都不收。
EventKinds = frozenset[str] | None


def normalize_event_kinds(kinds: Collection[str] | None) -> EventKinds:
    """把订阅请求里的 ``kinds`` 规范成路由表用的形状。

    三种取值各有明确含义，**不要混**：

    - ``None``（请求里的 ``null`` / 缺省）= **全部**事件，老客户端的行为；
    - ``[]``（请求里的空数组）= **一个实时事件都不收**（不是「全部」）——
      订阅照样挂在路由表上（``subscribers_of`` 仍算订阅者），只是每一条
      实时事件的收件人都不含它；
    - 其它 = 只收这些 ``type`` 的事件。

    Raises:
        InvalidInputError: 白名单里混进了不是 ``EVENT_TYPES`` 的名字。错字不能静默
            变成「这条订阅什么都收不到」，所以这里直接拒绝（路由映射成 400）。
    """
    if kinds is None:
        return None
    names = frozenset(kinds)
    if unknown := sorted(names - EVENT_TYPES.keys()):
        raise InvalidInputError(
            f"unknown event kind(s): {', '.join(unknown)} "
            f"(known: {', '.join(sorted(EVENT_TYPES))})"
        )
    return names


class EventBus:
    """同步向订阅者投递事件，回调收到已定型的 event.target。

    route_attach / route_detach 只维护路由。
    """

    def __init__(self) -> None:
        self._subscribers: list[Subscriber] = []
        # client_id → (入表序号, {session_id: 该订阅的实时事件白名单})
        self._sessions_by_client: dict[str, tuple[int, dict[str, EventKinds]]] = {}
        self._clients_by_session: dict[str, list[str]] = {}
        self._client_order = count()
        self._stream_registries: list[EventStreamRegistry] = []

    def attach_stream_registry(self, registry: EventStreamRegistry) -> None:
        if registry not in self._stream_registries:
            self._stream_registries.append(registry)

    def detach_stream_registry(self, registry: EventStreamRegistry) -> None:
        try:
            self._stream_registries.remove(registry)
        except ValueError:
            pass

    def reset_stream_generation(self, session_id: str) -> None:
        for stream_registry in self._stream_registries:
            stream_registry.reset_generation(session_id)

    def emit(self, event: "WingEvent") -> None:
        """投递事件：根据 scope 查路由表，计算 EventTarget，注入到 event.target。

        scope 由投递者指定：
          - "session"：按 session_id（缺省取 RequestContext）查路由表，
            构造 EventTarget(scope="client", client_ids=[...])，收件人里筛掉
            白名单（``route_attach(kinds=…)``）不收这种 ``type`` 的订阅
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

        for stream_registry in self._stream_registries:
            stream_registry.observe(event)

        target = event.target
        if target is None:
            event.target = EventTarget(scope="global", client_ids=[])
        elif target.scope == "session":
            # 收件人**在这里**就按各自的 kinds 白名单筛掉：GatewayServer 先看 client_ids 是否为空再
            # `json.dumps(wire_dump(event))`（server._on_event），故筛成空能省掉序列化；在 gateway 层再判是白判。
            # Pydantic 校验 client_ids 时复制列表，保持收件人快照与索引独立。
            event.target = EventTarget(
                scope="client",
                client_ids=self._recipients(event.session_id, event_type),
            )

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

    def route_attach(
        self,
        client_id: str,
        session_id: str,
        *,
        kinds: Collection[str] | None = None,
    ) -> None:
        """把 client 挂到 session 上，并可选地收窄它要收的实时事件。

        ``kinds`` 是这条订阅的白名单，可以是请求里的原始值，也可以是
        :func:`normalize_event_kinds` 的结果（幂等）。``None`` = 全部，空 = 一条
        都不收。同一个 client 重复订阅同一个 session 是**刷新**这条订阅：白名单由
        最后一次覆盖（路由表记的是「最近一次订阅意图」，不是并集），入表序号
        （决定收件人顺序）保持首次挂上时的那一个。
        """
        whitelist = normalize_event_kinds(kinds)
        route = self._sessions_by_client.get(client_id)
        if route is None:
            route = (next(self._client_order), {})
            self._sessions_by_client[client_id] = route
        _, sessions = route
        already_attached = session_id in sessions
        sessions[session_id] = whitelist
        if already_attached:
            return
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
        del sessions[session_id]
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

    def _recipients(self, session_id: str | None, event_type: str) -> list[str]:
        """这条实时事件的收件人：挂了路由、且白名单放行这种 ``type`` 的 client。

        按 client 首次入表的序号排列（与 ``_clients_by_session`` 同序）。白名单为
        ``None``（缺省）的订阅一律放行；白名单为空集的订阅一条都不放行——订阅关系
        本身照旧（``subscribers_of`` 不看白名单）。
        """
        if session_id is None:
            return []
        recipients: list[str] = []
        for client_id in self._clients_by_session.get(session_id, ()):
            kinds = self._sessions_by_client[client_id][1][session_id]
            if kinds is None or event_type in kinds:
                recipients.append(client_id)
        return recipients

    def subscribers_of(self, session_id: str) -> set[str]:
        """订阅了指定 session 的 client_id 集合（逐出钉住判据）。

        判据是「订阅了这条会话」，**不是**「kinds 白名单里有这种事件」：收窄事件流
        不等于取消订阅（逐出 / ``_publish_history_refresh`` 都还要认这份关系）。
        """
        return set(self._clients_by_session.get(session_id, ()))

    @property
    def routing_table(self) -> dict[str, set[str]]:
        return {
            client_id: set(sessions)
            for client_id, (_, sessions) in self._sessions_by_client.items()
        }

    @property
    def subscriber_count(self) -> int:
        return len(self._subscribers)


event_bus = EventBus()
registry.gauge(
    "wing_event_bus_subscribers",
    "Current subscribers of the process event bus",
    read=lambda: event_bus.subscriber_count,
)
