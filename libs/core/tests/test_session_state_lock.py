"""会话状态锁（`Session._state_lock`）的并发回归（issue #339）。

被守的不变量：**一个会话只有一个活着的 agent worker**，且它的出口只有
`Session.aclose`。`switch_template` 在 `await old_agent.shutdown()` 之后才
`_build_runtime` 装新 agent，这两步之间一旦没有互斥就有两个漏 agent 的出口：

1. 并发两次 `update_state(template=…)`：两个请求都从 `self._agent` 读到同一个旧
   agent，各造一个新 agent，后赋值的赢——输的那个没人 shutdown（孤儿 worker 只能
   等循环 GC，回收时落一条无归属的假 ERROR）；
2. 切换进行中会话被逐出（`wing release` / 归档 / idle 收割）：`aclose` 关掉的是旧
   agent，切换随后又装一个落在已关闭会话上的 worker，谁都不会再关它。

断言面是 `asyncio.all_tasks()` 里 `WingAgent._run` 的任务数：正常一个会话恰好 1
个，`evict` + 拆解落地之后恰好 0 个（孤儿不在 `session.agent` 上，也不在
`SessionManager._teardowns` 里，只有任务表数得到它）。

「切换进行中」的窗口靠替换 `WingAgent._stop_worker` 制造——它是 `shutdown()` 里
最后一个挂起点：`_closing` 已置位、inbox 已清空、旧 worker 停在收口一半，正是生
产里 `await old_agent.shutdown()` 那一刻的现场。
"""

from __future__ import annotations

import asyncio
import contextlib
import gc
from collections.abc import AsyncGenerator
from pathlib import Path

import pytest

from wing.agent import SessionBusyError, WingAgent
from wing.session import AgentTemplate, SessionManager
from wing.session import session as session_module
from wing.store import FileSessionStore

#: 两个「不在配置里」的模板（`AgentTemplate` 允许任意名字；模型经 `alt` 反查
#: 补全引用词）——切换必须真的换掉 agent，不能是同模板的 no-op。
CODER = AgentTemplate(name="coder", model="claude-x", provider_name="alt")
CODER2 = AgentTemplate(name="coder2", model="qwen3-max", provider_name="alt")


def _workers() -> int:
    """当前活着的 `WingAgent._run` worker 数（正常一个会话恰好 1 个）。

    按限定名判据（不按文件名 / 方法名）：`agent/core.py` 一挪一拆，这里就会
    静默数不到，三处 `== 0` 的断言随之变成恒真。
    """
    count = 0
    for task in asyncio.all_tasks():
        code = getattr(task.get_coro(), "cr_code", None)
        if code is not None and code.co_qualname == "WingAgent._run":
            count += 1
    return count


async def _settle_teardowns(sm: SessionManager) -> None:
    """等在途拆解落地。

    不走 `SessionManager.wait_teardowns()`：集合里躺着一个**已完成**但 done
    callback 还没跑（仍在 `_teardowns` 里）的 task 时，它的 `while` 会忙转
    （p-14 / #364 在修它，本提案不动那个方法）。这里直接等任务本身——没完成的
    照样等得到，已完成的立刻返回。
    """
    await asyncio.gather(*list(sm._teardowns), return_exceptions=True)


@contextlib.asynccontextmanager
async def _paused_shutdown(
    monkeypatch: pytest.MonkeyPatch,
) -> AsyncGenerator[tuple[asyncio.Event, asyncio.Event], None]:
    """把第一个 `shutdown()` 卡在 `_stop_worker` 上，制造「切换进行中」的窗口。

    返回 `(gate, entered)`：`entered` 置位 = 切换已经停在 `await
    old_agent.shutdown()` 里（且 `_closing` 已置位）；`gate.set()` 放行。
    """
    gate, entered = asyncio.Event(), asyncio.Event()
    original = WingAgent._stop_worker
    pending = True

    async def slow_stop_worker(self, worker, *, notify=True):
        nonlocal pending
        if pending:
            pending = False
            entered.set()
            await gate.wait()
        return await original(self, worker, notify=notify)

    monkeypatch.setattr(WingAgent, "_stop_worker", slow_stop_worker)
    try:
        yield gate, entered
    finally:
        gate.set()  # 测试体怎么退出都不把切换永远卡在门口


@pytest.fixture
def sm(tmp_path: Path) -> SessionManager:
    return SessionManager({"file": FileSessionStore(tmp_path / "sessions")})


class TestConcurrentStateUpdates:
    """并发两次状态写：串行成「按到达顺序依次生效」，只留一个 worker。"""

    @pytest.mark.asyncio
    async def test_two_concurrent_switches_leave_one_worker(self, sm):
        """并发两次切模板：1 个 worker；逐出 + 拆解后 0 个（现状是 2 / 1）。"""
        session = sm.create_session()
        try:
            await asyncio.gather(
                session.update_state(template=CODER),
                session.update_state(template=CODER2),
            )
            assert _workers() == 1, "并发切换留下孤儿 agent"

            # 串行化没有改变结果：锁是 FIFO，后到的那次生效
            assert session.template_name == CODER2.name
            assert session.agent.model == CODER2.model

            assert sm.evict(session.session_id, "test")
            await _settle_teardowns(sm)
            assert _workers() == 0, "拆解完还挂着一个活着的 worker"
        finally:
            # 红态不把 pending worker 拖到 pytest 收尾（那会打一条与断言无关的
            # `Task was destroyed but it is pending!`）：丢引用 + 回收。
            del session
            gc.collect()

    @pytest.mark.asyncio
    async def test_model_update_lands_on_the_new_agent(self, sm):
        """`{agent: X}` 与 `{model_id: Y}` 并发：模型变更不被切换带走。

        锁放在 `update_state` 而不只放 `switch_template` 的原因：只锁切换的话
        `_apply_model` 会落在被换掉的旧 agent 上，模型变更随 agent 一起丢。
        """
        session = sm.create_session()
        try:
            await asyncio.gather(
                session.update_state(template=CODER),
                session.update_state(model_id="gpt-4o-mini"),
            )
            assert session.template_name == CODER.name
            assert session.agent.model == "gpt-4o-mini"
            assert session.model_id == "gpt-4o-mini"
            assert _workers() == 1
        finally:
            del session
            gc.collect()


class TestEvictDuringTemplateSwitch:
    """切换进行中被逐出：拆解排在切换之后，关的正是切换刚装上的新 agent。"""

    @pytest.mark.asyncio
    async def test_evict_mid_switch_leaves_no_worker(self, sm, monkeypatch):
        """切换停在 `shutdown()` 里时 `evict` → 不装新 agent，且不留 worker。

        `evict` 同步 `detach()` 封住落盘写口：这一刻切换即使"成功"也是假成功
        （内存生效、盘上丢弃、下次水合回到旧模板），所以它在挂起点之后被拒，
        而不是返回 200 装一个没人关的 worker。
        """
        session = sm.create_session()
        sid = session.session_id
        old_agent = session.agent
        async with _paused_shutdown(monkeypatch) as (gate, entered):
            task = asyncio.create_task(session.switch_template(CODER))
            try:
                await entered.wait()
                # 这期间会话被逐出：wing release / 归档 / idle 收割都走 evict
                assert sm.evict(sid, "test")
                await asyncio.sleep(0)  # 拆解任务跑到 aclose 的拿锁处
                gate.set()
                with pytest.raises(RuntimeError, match="detached"):
                    await task
                await _settle_teardowns(sm)
                assert session.agent is old_agent, "已摘除的会话上又装了一个 agent"
                assert session.template_name == "default"
                assert _workers() == 0, "已关闭的会话上还挂着一个没人关的 worker"
            finally:
                gate.set()
                if not task.done():
                    task.cancel()
                    with contextlib.suppress(asyncio.CancelledError):
                        await task
                del session, task
                gc.collect()

    @pytest.mark.asyncio
    async def test_post_during_switch_is_still_busy(self, sm, monkeypatch):
        """切换进行中 `post` 仍被 `_closing` 闸门拒（`SessionBusyError` → 409）。

        issue #339 的验收判据 2：加锁不得把它变成「消息进了旧 agent 的 inbox」
        或静默丢弃。`post` 不拿 `_state_lock`，所以它不会被排队挡住——它读到的
        是那个 `_closing` 已置位的旧 agent，立刻拒绝。
        """
        session = sm.create_session()
        async with _paused_shutdown(monkeypatch) as (gate, entered):
            task = asyncio.create_task(session.switch_template(CODER))
            try:
                await entered.wait()
                with pytest.raises(SessionBusyError):
                    await session.post("hello")
                gate.set()
                await task
                assert session.template_name == CODER.name
                assert _workers() == 1
            finally:
                gate.set()
                with contextlib.suppress(Exception):
                    await task


class TestUnwritableSessionGuard:
    """`_closed` / `_detached`：会话不在了就拒绝，不装 agent、也不给假成功。"""

    @pytest.mark.asyncio
    async def test_closed_session_refuses_a_new_agent(self, sm):
        session = sm.create_session()
        await session.aclose()  # 逐出路径的终局：_closed = True

        with pytest.raises(RuntimeError, match="closed"):
            await session.update_state(template=CODER)
        with pytest.raises(RuntimeError, match="closed"):
            await session.switch_template(CODER)

        assert _workers() == 0

    @pytest.mark.asyncio
    async def test_evicted_session_refuses_a_state_write(self, sm):
        """`evict` 同步 `detach()` 封住落盘写口：此后的状态写必须失败。

        紧接着 `evict` 调用（拆解任务还没跑，`_closed` 仍是 False）——这正是
        「切换中被逐出」那一刻的判据：`_detached` 已经不让人相信这次写会落盘。
        """
        session = sm.create_session()
        assert sm.evict(session.session_id, "test")

        with pytest.raises(RuntimeError, match="detached"):
            await session.update_state(title="nope")
        with pytest.raises(RuntimeError, match="detached"):
            await session.update_state(template=CODER)
        with pytest.raises(RuntimeError, match="detached"):
            await session.switch_template(CODER)

        await _settle_teardowns(sm)
        assert _workers() == 0


class TestSwitchFailure:
    """切换中途炸掉：放锁、不置 `_closed`，语义保持现状。"""

    @pytest.mark.asyncio
    async def test_build_failure_keeps_old_agent_and_releases_lock(
        self, sm, monkeypatch
    ):
        """`_build_runtime` 失败 → 旧 agent 已 shutdown、新 agent 没建起来。

        本提案不改这条语义，只钉住两点：`async with` 退出即放锁（后续拆解不会
        被卡住），`_closed` 不变（会话仍可拆解，`aclose` 照常收尾）。
        """

        def _boom(*args, **kwargs):
            raise RuntimeError("build failed")

        session = sm.create_session()
        old_agent = session.agent
        monkeypatch.setattr(session_module, "_build_runtime", _boom)

        with pytest.raises(RuntimeError, match="build failed"):
            await session.update_state(template=CODER)

        assert session.agent is old_agent  # 新 agent 没建起来
        assert session.template_name == "default"
        assert old_agent._closing is True  # 旧的已经 shutdown
        assert session._closed is False
        assert _workers() == 0

        # 锁已释放：拆解照常（否则这里会挂在拿锁上）
        await asyncio.wait_for(session.aclose(), timeout=1.0)
        assert session._closed is True
