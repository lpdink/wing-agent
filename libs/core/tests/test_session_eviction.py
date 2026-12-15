"""空闲会话逐出（session eviction）单元测试。

覆盖：

- ``evict_idle_sessions`` 的三条判定（空闲 / 无订阅 / TTL）与两条硬条件
  （待处理输入、非持久后端）；
- touch（会话状态变化重置空闲计时器）与 reaper 的 EventBus 触摸通道；
- 逐出 → ``ensure_loaded`` 水合（链完整、磁盘状态不动、provider 已关闭）；
- ``release_session`` 的语义（幂等 / 钉住拒绝 / 未知会话）；

时钟全部注入（``now=`` 参数与假时钟），不依赖真实等待时长。
"""

from __future__ import annotations

import asyncio
import threading
import time

import pytest

from wing.agent import WingAgent
from wing.agent.inbox import Inbound
from wing.event import DeliveredEvent
from wing.event_bus import event_bus
from wing.runtime import WingRuntime
from wing.schema import Message
from wing.session import SessionManager
from wing.store import MemorySessionStore


def _runtime() -> WingRuntime:
    return WingRuntime()


def _seed(session, *contents: str) -> None:
    """向 session 追加若干 user 消息（经 CM 落盘，形成磁盘事实）。"""
    for content in contents:
        session.context_manager.add_message(Message(role="user", content=content))


def _go_working(session) -> None:
    """把会话置为 working（在飞 turn）。"""
    session.agent._set_working(True)


def _go_waiting(session) -> None:
    """把会话置为 waiting（Ask 挂起）。"""
    session.agent._inbox._feedback_waiters["tc_stub"] = (
        asyncio.get_running_loop().create_future()
    )


class TestIdleEviction:
    """三条判定：空闲、无订阅、TTL。"""

    @pytest.mark.asyncio
    async def test_evicts_idle_session_beyond_ttl(self):
        runtime = _runtime()
        session = runtime.create_session()
        _seed(session, "hello")
        sid = session.session_id

        assert runtime.sm.evict_idle_sessions(ttl_seconds=0.0) == [sid]
        assert runtime.sm.get_session(sid) is None

        await runtime.sm.wait_teardowns()
        # 磁盘状态不动：会话仍可从磁盘水合。
        assert runtime.sm._stores["file"].exists(sid)
        reborn = runtime.sm.ensure_loaded(sid)
        assert reborn.session_id == sid
        assert [m.content for m in reborn.context_manager.get_context_window()] == [
            "hello"
        ]

    @pytest.mark.asyncio
    async def test_keeps_session_within_ttl(self):
        runtime = _runtime()
        session = runtime.create_session()
        now = time.monotonic()

        assert runtime.sm.evict_idle_sessions(ttl_seconds=100.0, now=now + 50) == []
        assert runtime.sm.get_session(session.session_id) is not None

        assert runtime.sm.evict_idle_sessions(ttl_seconds=100.0, now=now + 101) == [
            session.session_id
        ]

    @pytest.mark.asyncio
    async def test_touch_resets_idle_timer(self):
        runtime = _runtime()
        session = runtime.create_session()
        sid = session.session_id

        # 把空闲起点推到 10000s 前：已远超 TTL
        runtime.sm._last_active[sid] = time.monotonic() - 10_000
        # 状态变化（touch）→ 计时器归零 → 不再可逐出
        runtime.sm.touch(sid)
        assert runtime.sm.evict_idle_sessions(ttl_seconds=100.0) == []
        assert runtime.sm.get_session(sid) is not None

    @pytest.mark.asyncio
    async def test_working_and_waiting_are_pinned(self):
        runtime = _runtime()
        working = runtime.create_session()
        waiting = runtime.create_session()
        _go_working(working)
        _go_waiting(waiting)

        assert runtime.sm.evict_idle_sessions(ttl_seconds=0.0) == []
        assert runtime.sm.get_session(working.session_id) is not None
        assert runtime.sm.get_session(waiting.session_id) is not None

    @pytest.mark.asyncio
    async def test_subscribed_session_is_pinned(self):
        runtime = _runtime()
        session = runtime.create_session()
        sid = session.session_id
        event_bus.route_attach("client-x", sid)
        try:
            assert runtime.sm.evict_idle_sessions(ttl_seconds=0.0) == []
            assert runtime.sm.get_session(sid) is not None
        finally:
            event_bus.route_detach("client-x", sid)

        assert runtime.sm.evict_idle_sessions(ttl_seconds=0.0) == [sid]

    @pytest.mark.asyncio
    async def test_non_durable_backend_is_pinned(self):
        """memory 后端逐出 = 数据销毁：永远不逐出。"""
        runtime = _runtime()
        session = runtime.create_session(backend="memory")
        _seed(session, "ephemeral")

        assert runtime.sm.evict_idle_sessions(ttl_seconds=0.0) == []
        assert runtime.sm.get_session(session.session_id) is not None

    @pytest.mark.asyncio
    async def test_pending_input_is_pinned(self):
        """inbox 里已有待处理输入（worker 尚未取走、status 仍 idle）不逐出。

        回归：直接投递 ``agent.post()``（工具侧内部投递）不经过
        ``SM._post``，不会 touch 计时器——只按 timer 判定会把这条输入
        连同它将要驱动的那一轮一起掐掉。
        """
        runtime = _runtime()
        session = runtime.create_session()
        sid = session.session_id
        try:
            session.agent._inbox._enqueue(
                Inbound(message=Message(role="user", content="queued"))
            )
            assert session.agent.has_pending_input is True
            assert runtime.sm.evict_idle_sessions(ttl_seconds=0.0) == []
            assert runtime.sm.get_session(sid) is not None
        finally:
            # 关掉 worker：不让测试内的队列消息真的驱动一轮 LLM 调用
            await session.agent.shutdown()

    @pytest.mark.asyncio
    async def test_evict_is_idempotent(self):
        runtime = _runtime()
        session = runtime.create_session()
        assert runtime.sm.evict(session.session_id, reason="test") is True
        assert runtime.sm.evict(session.session_id, reason="test") is False
        await runtime.sm.wait_teardowns()

    @pytest.mark.asyncio
    async def test_teardown_closes_worker_but_not_shared_providers(self):
        """逐出只收 worker；provider 实例归共享池——不随会话关闭。

        回归（#172 方向）：旧写法在逐出时 aclose 掉 client，其他会话与
        重建路径可能还在引用同一实例；共享池后所有权唯一，逐出零关闭。
        """
        from wing.provider.openai.provider import OpenAICompatProvider

        runtime = _runtime()
        session = runtime.create_session()
        provider = session.agent.model_provider
        assert isinstance(provider, OpenAICompatProvider)

        runtime.sm.evict(session.session_id, reason="test")
        await runtime.sm.wait_teardowns()

        assert provider._client.is_closed is False
        assert session.agent._worker.done() is True

    @pytest.mark.asyncio
    async def test_teardown_survives_shutdown_failure(
        self, monkeypatch: pytest.MonkeyPatch
    ):
        """shutdown 抛错（worker 带异常退出）也不能阻断逐出收口。

        回归：``Session.aclose`` 曾用 try/finally 保证 aclose_providers 不被
        跳过；共享池后没有 client 要关，但「shutdown 失败也要完成摘除」
        的收口语义仍然成立（逐出照常完成、池不受损）。
        """
        from wing.provider.openai.provider import OpenAICompatProvider

        runtime = _runtime()
        session = runtime.create_session()
        provider = session.agent.model_provider
        assert isinstance(provider, OpenAICompatProvider)

        async def boom() -> None:
            raise RuntimeError("worker died")

        agent = session.agent
        monkeypatch.setattr(agent, "shutdown", boom)
        runtime.sm.evict(session.session_id, reason="test")
        await runtime.sm.wait_teardowns()

        # 逐出完成、共享实例未受影响
        assert runtime.sm.get_session(session.session_id) is None
        assert provider._client.is_closed is False

        # 清理：shutdown 被替身绕过了，worker 还挂着
        assert session.agent._worker.cancel() is True
        try:
            await session.agent._worker
        except asyncio.CancelledError:
            pass


class TestReaper:
    """SessionReaper：触摸通道 + sweep 策略。"""

    @pytest.mark.asyncio
    async def test_attach_is_idempotent_and_touches_on_event(self):
        runtime = _runtime()
        session = runtime.create_session()
        sid = session.session_id
        reaper = runtime.reaper

        reaper.attach()
        reaper.attach()  # 幂等
        try:
            runtime.sm._last_active[sid] = time.monotonic() - 10_000
            event_bus.emit(DeliveredEvent(session_id=sid))
            assert time.monotonic() - runtime.sm._last_active[sid] < 5
        finally:
            reaper.detach()
            reaper.detach()  # 幂等

    @pytest.mark.asyncio
    async def test_sweep_respects_ttl_and_enabled(self):
        runtime = _runtime()
        session = runtime.create_session()
        sid = session.session_id

        from wing.config import get_config

        config = get_config()
        original = config.sessions.eviction.idle_ttl_seconds
        config.sessions.eviction.idle_ttl_seconds = 0.001
        try:
            await asyncio.sleep(0.01)
            assert await runtime.reap_idle_sessions() == [sid]
        finally:
            config.sessions.eviction.idle_ttl_seconds = original

        # enabled=False → 扫描不做事（新会话不再被逐出）。
        session2 = runtime.create_session()
        config.sessions.eviction.enabled = False
        try:
            await asyncio.sleep(0.01)
            assert await runtime.reap_idle_sessions() == []
            assert runtime.sm.get_session(session2.session_id) is not None
        finally:
            config.sessions.eviction.enabled = True


class TestRelease:
    """release_session：显式逐出的语义（幂等 / 钉住拒绝 / 未知会话）。"""

    @pytest.mark.asyncio
    async def test_release_loaded_session(self):
        runtime = _runtime()
        session = runtime.create_session()
        _seed(session, "hello")
        sid = session.session_id

        released, detail = runtime.release_session(sid)
        assert (released, detail) == (True, "released")
        assert runtime.sm.get_session(sid) is None

        await runtime.sm.wait_teardowns()
        # 幂等：不在内存但磁盘存在 → (False, "not loaded")。
        assert runtime.release_session(sid) == (False, "not loaded")

    @pytest.mark.asyncio
    async def test_release_unknown_session_raises_lookup_error(self):
        runtime = _runtime()
        with pytest.raises(LookupError):
            runtime.release_session("20260101-000000-nope")

    @pytest.mark.asyncio
    async def test_release_refuses_busy_session(self):
        runtime = _runtime()
        session = runtime.create_session()
        _go_working(session)

        with pytest.raises(RuntimeError, match="status=working"):
            runtime.release_session(session.session_id)
        assert runtime.sm.get_session(session.session_id) is not None

    @pytest.mark.asyncio
    async def test_release_refuses_subscribed_session(self):
        runtime = _runtime()
        session = runtime.create_session()
        sid = session.session_id
        event_bus.route_attach("client-x", sid)
        try:
            with pytest.raises(RuntimeError, match="subscribed"):
                runtime.release_session(sid)
        finally:
            event_bus.route_detach("client-x", sid)
        assert runtime.sm.get_session(sid) is not None

    @pytest.mark.asyncio
    async def test_release_refuses_non_durable_session(self):
        runtime = _runtime()
        session = runtime.create_session(backend="memory")
        with pytest.raises(RuntimeError, match="non-durable"):
            runtime.release_session(session.session_id)
        assert runtime.sm.get_session(session.session_id) is not None


class TestBlockedReasonVocabulary:
    """``_blocked_reason`` 的每一种钉住条件都按**行为**钉住。

    手动压缩是会话级独占操作，压缩期间 status 仍是 idle——漏了这一条，逐出会把压缩
    正在改写的链拆掉；旁路调用同理（拆解会取消它并让等答案的客户端收到 409，而它的
    结果本该送达仍在订阅的前端）。每个用例构造一种条件、断言返回的那句原因；新增一类
    钉住条件时这里没有对应的用例，所以「条件集合变了」必须有人补一条（而不是靠源码
    文本比对）。
    """

    @pytest.mark.asyncio
    async def test_manual_compaction_in_flight_is_pinned(self, monkeypatch):
        runtime = _runtime()
        session = runtime.create_session()
        sid = session.session_id
        monkeypatch.setattr(WingAgent, "compacting", property(lambda _self: True))

        assert runtime.sm._blocked_reason(session) == "compacting"
        assert runtime.sm.evict_idle_sessions(ttl_seconds=0.0) == []
        assert runtime.sm.get_session(sid) is not None
        with pytest.raises(RuntimeError, match="compacting"):
            runtime.release_session(sid)

    @pytest.mark.asyncio
    async def test_aside_in_flight_is_pinned(self, monkeypatch):
        runtime = _runtime()
        session = runtime.create_session()
        sid = session.session_id
        monkeypatch.setattr(WingAgent, "aside_running", property(lambda _self: True))

        assert runtime.sm._blocked_reason(session) == "aside"
        assert runtime.sm.evict_idle_sessions(ttl_seconds=0.0) == []
        assert runtime.sm.get_session(sid) is not None
        with pytest.raises(RuntimeError, match="aside"):
            runtime.release_session(sid)

    @pytest.mark.asyncio
    async def test_working_session_reports_its_status(self):
        runtime = _runtime()
        session = runtime.create_session()

        assert runtime.sm._blocked_reason(session) is None
        _go_working(session)
        assert runtime.sm._blocked_reason(session) == "status=working"
        _go_waiting(session)
        assert runtime.sm._blocked_reason(session) == "status=waiting"

    @pytest.mark.asyncio
    async def test_pending_input_is_reported(self):
        runtime = _runtime()
        session = runtime.create_session()
        try:
            session.agent._inbox._enqueue(
                Inbound(message=Message(role="user", content="queued"))
            )
            assert runtime.sm._blocked_reason(session) == "pending input"
        finally:
            await session.agent.shutdown()

    @pytest.mark.asyncio
    async def test_non_durable_store_names_the_backend(self):
        runtime = _runtime()
        session = runtime.create_session(backend="memory")

        assert runtime.sm._blocked_reason(session) == "non-durable store 'memory'"

    @pytest.mark.asyncio
    async def test_subscribed_session_is_reported(self):
        runtime = _runtime()
        session = runtime.create_session()
        event_bus.route_attach("client-x", session.session_id)
        try:
            assert runtime.sm._blocked_reason(session) == "subscribed"
        finally:
            event_bus.route_detach("client-x", session.session_id)


class TestHydration:
    """逐出后的按需水合入口。"""

    @pytest.mark.asyncio
    async def test_ensure_loaded_rehydrates_chain_and_model_record(self):
        runtime = _runtime()
        session = runtime.create_session()
        _seed(session, "alpha", "beta")
        sid = session.session_id
        session._apply_model("qwen3-max")  # 落盘模型三元组（alt 声明的 id）

        runtime.sm.evict(sid, reason="test")
        await runtime.sm.wait_teardowns()

        reborn = runtime.sm.ensure_loaded(sid)
        assert reborn.session_id == sid
        assert reborn.agent.model == "qwen3-max"
        assert reborn.agent.model_provider.name == "alt"
        assert reborn.model_id == "qwen3-max"
        assert [m.content for m in reborn.context_manager.get_context_window()] == [
            "alpha",
            "beta",
        ]

    @pytest.mark.asyncio
    async def test_ensure_loaded_unknown_session_raises(self):
        runtime = _runtime()
        with pytest.raises(LookupError):
            runtime.sm.ensure_loaded("20260101-000000-nope")

    @pytest.mark.asyncio
    async def test_blank_session_is_rehydratable(self):
        """无消息的会话逐出后可用创建时的元数据恢复。"""
        runtime = _runtime()
        session = runtime.create_session()
        sid = session.session_id

        runtime.sm.evict(sid, reason="test")
        await runtime.sm.wait_teardowns()
        restored = runtime.sm.ensure_loaded(sid)
        assert restored is not session and restored.session_id == sid
        assert restored.context_manager.get_context_window() == []

    @pytest.mark.asyncio
    async def test_runtime_subscribe_hydrates_evicted_session(self):
        runtime = _runtime()
        session = runtime.create_session()
        _seed(session, "hello")
        sid = session.session_id

        runtime.sm.evict(sid, reason="test")
        await runtime.sm.wait_teardowns()

        runtime.subscribe("client-x", sid)
        try:
            assert runtime.sm.get_session(sid) is not None
        finally:
            runtime.unsubscribe("client-x", sid)


class TestWaitTeardowns:
    """``wait_teardowns`` 的等待语义（issue #347）。"""

    def test_ignores_finished_tasks(self):
        """集合里躺着一个**已完成**的 task 时，`wait_teardowns` 仍必须返回。

        ``_schedule_teardown`` 的清理是 ``task.add_done_callback(_teardowns.discard)``：
        done callback 只是排进 ready 队列，轮到它之前集合里留着一个 ``done()`` 的
        task；而 ``await asyncio.gather(已完成的 task)`` **不挂起**（子 task 全完成时
        同步 ``set_result``）——``while`` 于是成了不让出事件循环的忙转，那个 discard
        被永久饿死，函数永不返回（#347 的 py-spy 栈就停在 gather 上）。

        等待放在独立线程 + 独立事件循环里：红态靠 ``join(2.0)`` 判定（2 秒的红），
        不必把整轮 pytest 卡到全局 timeout。自建 manager 而不是复用别人的
        ——红态线程取消不掉，会一直转下去，残留状态不能漏给后续用例。
        """
        manager = SessionManager(
            {"memory": MemorySessionStore()}, default_backend="memory"
        )
        observed: dict[str, int] = {}
        errors: list[BaseException] = []

        async def exercise() -> None:
            async def noop() -> None:
                return None

            task = asyncio.get_running_loop().create_task(noop())
            manager._teardowns.add(task)
            task.add_done_callback(manager._teardowns.discard)
            # 一次 sleep(0) 之后 noop 已完成、discard 排进 ready 队列但还没轮到
            # ——正是「集合里有一个已完成 task」的那个窗口。
            await asyncio.sleep(0)
            assert task.done()
            assert task in manager._teardowns

            await manager.wait_teardowns()
            observed["tracked"] = len(manager._teardowns)

            await asyncio.sleep(0)  # 让排队的 discard 落地
            observed["tracked_after_discard"] = len(manager._teardowns)

        def runner() -> None:
            try:
                asyncio.run(exercise())
            except BaseException as e:  # noqa: BLE001 — 转交给主线程断言
                errors.append(e)

        thread = threading.Thread(target=runner, daemon=True)
        thread.start()
        thread.join(2.0)

        assert not thread.is_alive(), "wait_teardowns 没有返回（忙转 / 挂死）"
        assert not errors, errors
        # 清理是 discard 回调的职责，不是 wait_teardowns 的：返回时集合里仍留着
        # 那个已完成 task（别顺手 clear()，那会打破 _schedule_teardown 的约定）。
        assert observed["tracked"] == 1
        assert observed["tracked_after_discard"] == 0
