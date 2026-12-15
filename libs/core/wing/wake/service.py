"""wing/wake/service.py — 唤醒服务：校验、生命周期、事件分发、投递、重启恢复。

三块职责的协调者（存储 / 调度 / 信封在各自模块里，这里只编排）：

  - **创建**：校验（可解析的 source / target、非自指、spec 与 times 的合法组合、
    指向自己的登记的防环 ``cycle_guard``）→ 落库 → 叫醒调度器；
  - **触发**：事件驱动（``TurnResultEvent`` / ``InterruptedEvent`` / ``AskEvent``，**同步
    handler 只投递 task**）与时间驱动
    （调度器到点调 :meth:`fire_timer`）；
  - **投递**：``ports.deliver``（新 ``request_id``，会话型带触发源 id）；失败一律 ``state=failed``
    + 一行 WARN，**异常绝不外溢**——唤醒失败永不影响 source 会话。

不变量：

  - done 信封送达后 done 配额 −1，归零即 ``state=done``（整条终结，不再留 ask 空转）；
  - ask 事件不消耗配额；
  - 三态终局（done / canceled / failed）不再武装、不再重试；
  - 错过的定时触发只补偿一次（一次性补发、周期型重新对齐），绝不追债式连发。
"""

from __future__ import annotations

import asyncio
import time
import uuid
from collections.abc import Iterator
from dataclasses import dataclass
from typing import Callable

from wing.common.logger import log
from wing.db import Database
from wing.event import AskEvent, InterruptedEvent, TurnResultEvent, WingEvent
from wing.event_bus import event_bus
from wing.telemetry.errors import record_error
from wing.telemetry.registry import registry
from wing.wake import envelope
from wing.wake.cycles import closes_cycle
from wing.wake.model import (
    DEFAULT_ON_EVENTS,
    EVENT_ASK,
    EVENT_DONE,
    KIND_SESSION,
    KINDS,
    STATE_FAILED,
    WakeTrigger,
    parse_on_events,
)
from wing.wake.ports import WakePorts
from wing.wake.quiescence import will_move_again
from wing.wake.scheduler import WakeScheduler
from wing.wake.spec import (
    SpecError,
    WakeSpec,
    advance_fire_at_ms,
    first_fire_at_ms,
    parse_spec,
)
from wing.wake.store import WakeStore, WakeWriteLost

#: 失败文案的落库上限（``last_error``）：异常可能带很长的栈描述，库列只留结论。
ERROR_LIMIT = 500


_wake_deliveries = registry.counter(
    "wing_wake_deliveries_total", "Wake message delivery attempts", ("kind", "outcome")
)
_wake_held = registry.counter(
    "wing_wake_held_total", "Settle events held by the quiescence check"
)
_wake_cycles_rejected = registry.counter(
    "wing_wake_cycles_rejected_total",
    "Self-directed wake registrations rejected by the cycle guard",
)


class WakeUnavailableError(RuntimeError):
    """``wing.db`` 不可用——唤醒触发器无法持久化（路由回 503）。

    与「不武装」配套：DB 打不开时 ``install()`` 什么都不做（订阅都不装），创建因此必须
    如实失败，而不是返回一条谁也读不到的触发器。
    """


class WakeCycleError(RuntimeError):
    """``cycle_guard`` 登记会在唤醒图上闭环（路由回 409 ``wake_cycle``）。

    只可能发生在**指向自己的登记**（`wing run` 目标为调用者自身）上：指向别的
    会话的显式创建不带 guard。拒绝的登记不写入触发器。
    `wing run` 把它降级成 ``notify_off`` 一行说明，prompt 照发（子会话向父传
    消息的能力不受影响）。
    """


@dataclass(frozen=True)
class CreatedWake:
    """``create()`` 的结果：那条触发器，以及本次是**新建**还是**刷新**。

    ``created=False`` 的意思是「这条订阅本来就在武装，本次只是把配额 / 正文刷成我
    现在要的」。调用方**不得**把它当成自己的东西去撤销：``wing run`` 在 send 失败时
    的补偿取消只允许撤掉**本次新建**的那一行——撤一条刷新过的订阅等于销毁用户显式
    `wing watch --times N -p "..."` 建立的状态，子会话收口时再也无人被叫醒。
    """

    trigger: WakeTrigger
    created: bool


def _default_clock_ms() -> int:
    return int(time.time() * 1000)


class WakeService:
    """唤醒触发器服务（进程单例，由 ``WingRuntime`` 持有）。"""

    def __init__(
        self,
        ports: WakePorts,
        *,
        database: Database | None = None,
        clock: Callable[[], int] = _default_clock_ms,
    ) -> None:
        self._ports = ports
        self._clock = clock
        self._store = WakeStore(database)
        self._scheduler = WakeScheduler(self, clock=clock)
        self._installed = False
        self._stalled: set[int] = set()
        """本进程**暂不重试**的触发器 id（记账写失败，见 :meth:`_stall`）。"""

    # ── 生命周期 ─────────────────────────────────

    def install(self) -> None:
        """订阅 EventBus（幂等）。DB 不可用 → 一行 ERROR + **整体不武装**。

        同步、无循环依赖：由 ``WingRuntime.__init__`` 调用（那里没有事件循环）。
        """
        if self._installed:
            return
        database = self._store.database()
        if not database.ready:
            log.error(f"wake disabled: wing.db unavailable at {database.path}")
            return
        event_bus.subscribe(self._on_event)
        self._installed = True
        log.info("wake service installed")

    def uninstall(self) -> None:
        """撤销 EventBus 事件订阅（幂等）。调度循环由 ``stop`` 停止。"""
        if not self._installed:
            return
        event_bus.unsubscribe(self._on_event)
        self._installed = False

    def start(self) -> None:
        """启动调度循环（幂等；需在运行中的事件循环内调用）。

        与 ``BackgroundScheduler.start`` 同层生命周期：由 gateway lifespan 调用。第一棒是
        重启恢复（见 :meth:`recover_missed`）——它要 await 投递，只能在循环里跑。
        """
        if not self._installed:
            return
        self._scheduler.start()

    async def stop(self) -> None:
        """停止调度循环（幂等；lifespan shutdown 调用）。"""
        await self._scheduler.stop()

    # ── 创建 / 取消 / 查询 ───────────────────────

    def create(
        self,
        *,
        kind: str,
        target_session_id: str,
        source_session_id: str | None = None,
        on_events: str | None = None,
        spec: str | None = None,
        prompt: str | None = None,
        times: int | None = None,
        created_by: str | None = None,
        cycle_guard: bool = False,
    ) -> CreatedWake:
        """校验 + 落库（或刷新同源订阅）+ 叫醒调度器。

        Args:
            cycle_guard: 仅 ``kind=session`` 合法。``True`` = 指向调用者自己的登记
                （`wing run` 缺省 notify 或 `--notify-to` 点名自己），会闭环则拒绝
                （判据原理见 ``cycles.py``）；指向别的会话不置位——明确意图不做防环。

        Returns:
            :class:`CreatedWake`——``created=False`` 表示命中了一条已在武装的同源
            订阅（本次只刷新，没有新增行）。

        Raises:
            ValueError: kind / on_events / spec / times 非法或组合非法（含 target == source）
            LookupError: source 或 target 不可解析（不是会话 / 已归档 / id 不合规）
            WakeCycleError: ``cycle_guard`` 登记会闭环（指向自己的登记的防环）
            WakeUnavailableError: ``wing.db`` 不可用
        """
        database = self._store.database()
        if not database.ready:
            raise WakeUnavailableError(
                f"wake unavailable: wing.db not usable at {database.path}"
            )

        kind = (kind or "").strip()
        if kind not in KINDS:
            raise ValueError(f"unknown wake kind {kind!r} (expected session|timer)")

        target = (target_session_id or "").strip()
        self._require_session(target, field="target_session_id")

        events = parse_on_events(DEFAULT_ON_EVENTS if on_events is None else on_events)

        if kind == KIND_SESSION:
            source = (source_session_id or "").strip()
            if not source:
                raise ValueError("session wake requires source_session_id")
            if spec:
                raise ValueError("spec only applies to timer wakes")
            if source == target:
                raise ValueError(
                    "source_session_id and target_session_id must differ"
                    "（唤醒自己会立刻再触发一轮，一律拒绝）"
                )
            self._require_session(source, field="source_session_id")
            budget = self._budget(times, default=1)
            next_fire_at_ms = None
            spec_text = None
        else:
            if source_session_id:
                raise ValueError("timer wake does not take source_session_id")
            if cycle_guard:
                raise ValueError("cycle_guard only applies to session wakes")
            parsed = self._parse_spec(spec)
            if not (prompt or "").strip():
                raise ValueError("timer wake requires a prompt")
            if times is not None and parsed.one_shot:
                raise ValueError(
                    f"times only applies to recurring specs (every/daily);"
                    f" {parsed.kind} fires once"
                )
            budget = self._budget(times, default=1 if parsed.one_shot else None)
            next_fire_at_ms = first_fire_at_ms(parsed, self._clock())
            spec_text = parsed.text

        # 防环须先于刷新，拒绝时保留原触发器的配额。
        if kind == KIND_SESSION and cycle_guard:
            self._reject_if_cyclic(source=str(source), target=target)

        prompt_text = prompt if prompt and prompt.strip() else None
        if kind == KIND_SESSION:
            refreshed = self._refresh_existing(
                source=str(source),
                target=target,
                on_events=events,
                times=times,
                prompt=prompt_text,
            )
            if refreshed is not None:
                return CreatedWake(trigger=refreshed, created=False)

        trigger = self._store.insert(
            kind=kind,
            target_session_id=target,
            source_session_id=(source if kind == KIND_SESSION else None),
            on_events=events,
            spec=spec_text,
            next_fire_at_ms=next_fire_at_ms,
            remaining_done=budget,
            prompt=prompt_text,
            created_at_ms=self._clock(),
            created_by=created_by,
        )
        if trigger is None:
            raise WakeUnavailableError("wake unavailable: failed to persist trigger")
        log.info(
            f"wake: created #{trigger.id} kind={kind} target={target} "
            f"source={trigger.source_session_id or '-'} spec={spec_text or '-'}"
        )
        self._scheduler.notify()
        return CreatedWake(trigger=trigger, created=True)

    def _refresh_existing(
        self,
        *,
        source: str,
        target: str,
        on_events: str,
        times: int | None,
        prompt: str | None,
    ) -> WakeTrigger | None:
        """同源重复登记 = **刷新**那条 active 订阅（不是再插一行）。

        一条 active 的 session 订阅表达的是「下一次完成时告诉我」这个**状态**，不是队列：
        同一 (source, target, on_events) 上再登记一次，语义只能是「把配额与内容重置成我
        现在要的」。否则每登记一次就多一条投递路径——`ask` 不消耗配额，于是同一个提问 /
        同一个收口会被投递多次（父会话照着两条信封各答一次时，第二次答复会被网关拒绝：
        那个 waiter 已经结算失效）。

        隐式刷新（`wing run -r` 的 notify 登记）不覆盖**显式意图**，两条不变量同源：
        ``times`` 与 ``prompt`` 在刷新路径上都是三态——``None`` = 保持不变，不是
        「重置成缺省」（配额会从 `--times 3` 剩下的降成 1、自定义正文会被清回内置信封）。
        新建路径的缺省仍然是「配额 1 / 内置信封」；想主动清掉自定义正文只能取消重建。
        """
        existing = self._store.find_active_session(
            source_session_id=source,
            target_session_id=target,
            on_events=on_events,
        )
        if existing is None:
            return None
        budget = existing.remaining_done if times is None else times
        text = existing.prompt if prompt is None else prompt
        if not self._store.refresh(existing.id, remaining_done=budget, prompt=text):
            raise WakeUnavailableError(
                f"wake unavailable: failed to refresh trigger #{existing.id}"
            )
        # 刷新 = 这条订阅重新开始工作：之前因记账写失败被撤出调度的，现在重新武装。
        if existing.id in self._stalled:
            self._stalled.discard(existing.id)
            log.info(f"wake: re-armed stalled #{existing.id} after refresh")
        self._scheduler.notify()
        refreshed = self._store.get(existing.id)
        if refreshed is None:
            raise WakeUnavailableError(
                f"wake unavailable: trigger #{existing.id} vanished after refresh"
            )
        log.info(
            f"wake: refreshed #{refreshed.id} (same subscription "
            f"{source} → {target}, on {on_events})"
        )
        return refreshed

    def cancel(self, trigger_id: int) -> bool:
        """取消一条触发器。

        Returns:
            ``True`` = 本次取消生效；``False`` = 已终结（幂等 no-op）。

        Raises:
            LookupError: 该 id 不存在
            WakeUnavailableError: 状态写没落库（"取消没生效"不是"它早完了"）
        """
        database = self._store.database()
        if not database.ready:
            # 降级库里"查不到"与"库坏了"同形，但结论完全不同：前者是 404，后者是
            # 503（唤醒整体不可用，别再投一条谁也读不到的取消）。
            raise WakeUnavailableError(
                f"wake unavailable: wing.db not usable at {database.path}"
            )
        try:
            canceled = self._store.cancel(trigger_id)
        except WakeWriteLost as exc:
            raise WakeUnavailableError(f"wake unavailable: {exc}") from exc
        if canceled is None:
            raise LookupError(f"wake trigger not found: {trigger_id}")
        if canceled:
            log.info(f"wake: canceled #{trigger_id}")
            self._scheduler.notify()
        return canceled

    def list_triggers(self, *, include_finished: bool = False) -> list[WakeTrigger]:
        """列出触发器（``include_finished`` 为假只看 ``active``）。"""
        return self._store.list_triggers(include_finished=include_finished)

    def cancel_for_session(self, session_id: str) -> int:
        """归档联动：source 或 target 命中该会话的 ``active`` 触发器全部取消。

        写丢失**不抛**（归档不能因为唤醒记账失败而失败），但必须出声——一次真的没写成
        的联动会留下一行到点往归档会话投递的触发器（那边会以 ``failed`` 收场）。
        """
        written, matched = self._store.cancel_for_session(session_id)
        if written:
            log.info(f"wake: canceled {written} trigger(s) for session {session_id}")
            self._scheduler.notify()
        elif matched:
            log.warning(
                f"wake: failed to cancel {matched} trigger(s) for session "
                f"{session_id}（wing.db write lost）"
            )
        return written

    # ── 调度器接口 ───────────────────────────────

    def due_timers(self, now_ms: int) -> list[WakeTrigger]:
        return self._store.due_timers(now_ms, exclude=frozenset(self._stalled))

    def next_due_ms(self) -> int | None:
        return self._store.next_due_ms(exclude=frozenset(self._stalled))

    async def fire_timer(self, trigger: WakeTrigger, now_ms: int) -> None:
        """到点触发一条 timer：投递 → 记账（配额 / 下次排期 / 终态）。"""
        content = envelope.timer_envelope(
            spec=trigger.spec or "",
            ordinal=trigger.fire_count + 1,
            prompt=trigger.prompt or "",
        )
        if not await self._deliver(trigger, content):
            return
        parsed = self._stored_spec(trigger)
        if parsed is None:
            return
        # 一次性 spec 的预算是 1（创建期落库），所以"预算归零即终结"对它与对
        # `--times N` 的周期型是同一条规则——记账在一条 SQL 里原子完成（见 store）。
        self._write(
            trigger.id,
            "record fire",
            lambda: self._store.record_fire(
                trigger.id,
                fired_at_ms=now_ms,
                decrement=1,
                next_fire_at_ms=advance_fire_at_ms(parsed, now_ms),
            ),
        )
        self._scheduler.notify()

    async def recover_missed(self) -> int:
        """重启恢复：处理启动时已经错过的 timer。

        - 一次性（``in`` / ``at``）：立刻补发一次，然后 ``done``；
        - 周期型（``every`` / ``daily``）：**不补发**，从 now 重新对齐下一次。

        多条 missed 不会连发：一次性只有一次投递，周期型一次都不投。

        Returns:
            本次处理的（曾错过的）触发器条数。
        """
        now = self._clock()
        missed = self.due_timers(now)
        for trigger in missed:
            parsed = self._stored_spec(trigger)
            if parsed is None:
                continue
            if parsed.one_shot:
                log.info(f"wake: compensating missed one-shot #{trigger.id}")
                await self.fire_timer(trigger, now)
            else:
                aligned = advance_fire_at_ms(parsed, now)
                self._write(
                    trigger.id,
                    "realign",
                    lambda: self._store.reschedule(trigger.id, aligned),
                )
                log.info(
                    f"wake: realigned recurring #{trigger.id} "
                    f"(missed, no catch-up) next={aligned}"
                )
        return len(missed)

    # ── 事件驱动 ─────────────────────────────────

    def _on_event(self, event: WingEvent) -> None:
        """EventBus 订阅者（**同步**）：只判类型 + 投递 task，绝不在 emit 栈里投递。

        在 emit 调用栈里同步投递等于让 source 的收口写入和 target 的一整轮 LLM 抢同一次
        调用栈——收口记录必须先落地（``create_task`` 把它推到下个 tick）。
        """
        if not self._installed:
            return
        if isinstance(event, TurnResultEvent):
            kind = EVENT_DONE
        elif isinstance(event, InterruptedEvent):
            # 中断也是收口：它不发 turn_result（core.interrupt / shutdown 都不收口），而那次
            # 打断之后会话静息（判据自己会判：还压着输入 / worker 没停住时照样押住）。两个
            # 发射点都走这里，且都按 settle 处理（有意，不区分来源）：
            #   ① runtime.interrupt_session（显式 `wing interrupt` / TUI 的 Esc）
            #   ② Session.switch_template → old_agent.shutdown(notify=…)（一轮进行中切模板）
            # 区分来源要给 InterruptedEvent 加字段 = 广播事件的协议变更（跨语言契约 fixture +
            # Rust 镜像），代价远大于收益；dropped_request_ids 也区分不了（两处都会带）。
            # 空转的 interrupt（会话本来就 idle）同样发这个事件、吃掉一格 done 配额：接受 ——
            # 那一刻它确实不会再自己动（发射侧的事实钉在 tests/test_interrupt_commit.py）。
            kind = EVENT_DONE
        elif isinstance(event, AskEvent):
            # 结算是另一支类型（`AskSettledEvent`），不落到这里。
            kind = EVENT_ASK
        else:
            return
        session_id = event.session_id
        if not session_id:
            return
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            log.warning(
                f"wake: no running event loop; dropped {kind} wake for {session_id}"
            )
            return
        loop.create_task(self._dispatch(kind, session_id, event))

    async def _dispatch(self, kind: str, session_id: str, event: WingEvent) -> None:
        """把一条事件投给所有订阅它的 ``active`` 触发器（单条失败不影响其它）。"""
        try:
            triggers = [
                trigger
                for trigger in self._store.active_for_source(session_id)
                if kind in trigger.events and trigger.id not in self._stalled
            ]
        except Exception:
            record_error("wake", "dispatch_failed")
            log.exception(f"wake: failed to load triggers for {session_id}")
            return
        if not triggers:
            return
        # done 的静息判据是**事件**的属性（只依赖事件来自哪个会话），所以在分发前算一次：
        # 同一 source 的 `done` 与 `done,ask` 是两条订阅，不该各查一遍整张图。
        if kind == EVENT_DONE and self._held_by_quiescence(session_id, len(triggers)):
            return
        for trigger in triggers:
            try:
                await self._dispatch_one(trigger, kind, event)
            except Exception:
                record_error("wake", "dispatch_failed")
                log.exception(f"wake: dispatch for #{trigger.id} failed")

    async def _dispatch_one(
        self, trigger: WakeTrigger, kind: str, event: WingEvent
    ) -> None:
        if not trigger.active:
            return
        if kind == EVENT_DONE and isinstance(event, InterruptedEvent):
            envelope_text = envelope.interrupted_envelope(
                session_id=trigger.source_session_id or "",
            )
        elif kind == EVENT_DONE:
            assert isinstance(event, TurnResultEvent)
            envelope_text = envelope.done_envelope(
                session_id=trigger.source_session_id or "",
                subtype=event.subtype,
                num_turns=event.num_turns,
                duration_ms=event.duration_ms,
                result=event.result,
            )
        else:
            assert isinstance(event, AskEvent)
            envelope_text = envelope.ask_envelope(
                session_id=trigger.source_session_id or "",
                tool_call_id=event.tool_call_id,
                questions=event.questions,
            )
        content = envelope.session_payload(trigger, envelope_text)
        if not await self._deliver(trigger, content):
            return

        # done 事件扣一次配额（归零即终结）；ask 事件不扣（decrement=0）。
        self._write(
            trigger.id,
            "record fire",
            lambda: self._store.record_fire(
                trigger.id,
                fired_at_ms=self._clock(),
                decrement=1 if kind == EVENT_DONE else 0,
                next_fire_at_ms=None,
            ),
        )

    def _held_by_quiescence(self, session_id: str, trigger_count: int) -> bool:
        """这一层还会不会再自己动（``True`` = 这一次 done 押住）。

        判据自身出问题一律**当成已静息**（返回 ``False``，照旧投递）：唤醒这条路径上，
        宁可多叫一次也不能不叫——判据是"少叫一次"的优化，不该成为丢信号的新失败面。
        """
        try:
            if not self._source_will_move_again(session_id):
                return False
        except Exception:
            log.exception("wake: failed to judge quiescence; delivering anyway")
            return False
        # 这一层还会自己再动：done 不成立。**不投递、不扣配额、保持武装**——它下一次收口会
        # 重新判（子会话的收口沿唤醒图把它叫醒），终态因此自底向上收敛，一次静息都不需要
        # 额外定时器（见 ``wing/wake/quiescence.py``）。
        _wake_held.inc()
        log.info(
            f"wake: held done for {session_id} (it is still moving); "
            f"the next settle fires {trigger_count} trigger(s)"
        )
        return True

    def _source_will_move_again(self, session_id: str) -> bool:
        """``done`` 的静息判据（语义与边界见 ``wing/wake/quiescence.py``）。

        图用生成器送进去：source 自己还在跑时判据会提前返回，那次整表查询因此根本不发生
        （中间层每收口一次就省一次扫）。"本进程已 stalled 的触发器"不进图：它的投递不会
        再发生，当成"还会动"会把整棵树挂住。
        """

        def edges() -> Iterator[tuple[str, str]]:
            yield from self._store.active_done_edges(exclude=frozenset(self._stalled))

        return will_move_again(
            session_id,
            will_run=self._ports.session_will_run_again,
            edges=edges(),
        )

    # ── 投递 ─────────────────────────────────────

    async def _deliver(self, trigger: WakeTrigger, content: str) -> bool:
        """投递一条消息；任何异常都折成 ``state=failed`` + 一行 WARN（绝不外溢）。"""
        try:
            await self._ports.deliver(
                session_id=trigger.target_session_id,
                content=content,
                request_id=uuid.uuid4().hex,
                origin_session_id=(
                    trigger.source_session_id if trigger.kind == KIND_SESSION else None
                ),
            )
        except Exception as exc:
            if trigger.kind in KINDS:
                _wake_deliveries.inc(kind=trigger.kind, outcome="failed")
            reason = self._describe_failure(trigger.target_session_id, exc)
            log.warning(
                f"wake: deliver #{trigger.id} → {trigger.target_session_id} failed: {reason}"
            )
            self._write(
                trigger.id,
                "record failure",
                lambda: self._store.set_state(
                    trigger.id, STATE_FAILED, error=reason[:ERROR_LIMIT]
                ),
            )
            return False
        if trigger.kind in KINDS:
            _wake_deliveries.inc(kind=trigger.kind, outcome="delivered")
        return True

    def _write(self, trigger_id: int, what: str, write: Callable[[], bool]) -> None:
        """执行一次记账写入；**写不进去就把这条触发器撤出重试**。

        ``wing.db`` 的契约是"写失败静默返回 False"（磁盘满 / 只读 / 长锁）。到点的
        timer 若记账没落库，状态上仍是 ``active AND next_fire_at_ms <= now``——
        调度器下一轮（``_MIN_TICK_SECONDS`` = 10ms）会把它再捞出来，于是同一条消息被
        反复 ``runtime.post`` 进目标会话（实测 ~83 次/秒）。投递成功但记不下来时，
        这一进程不再碰它：留一行 ERROR，本进程内永不重试（重启后按库里的旧排期重新
        判断，那时库可能已经好了）。
        """
        try:
            ok = write()
        except Exception:
            ok = False
        if ok:
            return
        self._stall(trigger_id, what)

    def _stall(self, trigger_id: int, what: str) -> None:
        if trigger_id in self._stalled:
            return
        self._stalled.add(trigger_id)
        log.error(
            f"wake: #{trigger_id} stalled ({what} failed: wing.db write lost); "
            f"it will not fire again in this process"
        )
        self._scheduler.notify()

    def _describe_failure(self, session_id: str, exc: BaseException) -> str:
        """ "已归档" 是可行动结论（提示恢复），其余异常如实带出类型与文案。"""
        if self._ports.is_archived(session_id):
            return f"target session {session_id} is archived (restore it to resume wake-ups)"
        return f"{type(exc).__name__}: {exc}"

    # ── 校验辅助 ─────────────────────────────────

    def _require_session(self, session_id: str, *, field: str) -> None:
        if not session_id:
            raise ValueError(f"{field} is required")
        if not self._ports.session_exists(session_id):
            if self._ports.is_archived(session_id):
                raise LookupError(f"{field} {session_id!r} is archived")
            raise LookupError(f"{field} {session_id!r} not found")

    def _reject_if_cyclic(self, *, source: str, target: str) -> None:
        """指向自己的登记的防环：新边 ``source → target`` 会闭环则抛 :class:`WakeCycleError`。

        图 = 所有 active 会话订阅（含 ask 常驻订阅，见 ``cycles.py``）。**不排除**
        本进程 stalled 的触发器：stalled 只是「本进程不再投递」，库里那行仍是
        active，重启即复活——防环是创建期的持久承诺，必须按持久图判（静息判据
        排除 stalled 是另一回事：那是运行时事实，不排除会把树挂住）。
        """
        edges = self._store.active_session_edges()
        if not closes_cycle(source, target, edges=edges):
            return
        _wake_cycles_rejected.inc()
        log.info(
            f"wake: cycle-guard rejected self-directed registration {source} → {target}"
        )
        # 拒绝的可能是一次**刷新**：那条既有订阅是显式建的，本次拒绝不解除它的
        # 武装——回执必须说清，否则调用者以为「没人会叫我」改去短轮询。
        armed = any(
            trigger.target_session_id == target
            for trigger in self._store.active_for_source(source)
        )
        suffix = "; the existing subscription stays armed" if armed else ""
        raise WakeCycleError(
            f"active wakes already lead {target} back to {source}; "
            f"arming {source} → {target} would loop them{suffix}"
        )

    def _stored_spec(self, trigger: WakeTrigger) -> WakeSpec | None:
        """库里的 spec → ``WakeSpec``；坏 spec 在此一次性落 ``failed`` 并返回 ``None``。

        库里的 spec 坏了是**一次性的事故**，不该让它每 tick 重试：落一个终态，
        之后 ``active`` 查询再也捞不到它。
        """
        try:
            return parse_spec(trigger.spec or "")
        except SpecError as exc:
            # `exc` 在 except 块结束时被删除（Python 语义）：先取出文案再闭包。
            error = str(exc)
            self._write(
                trigger.id,
                "spec failed",
                lambda: self._store.set_state(trigger.id, STATE_FAILED, error=error),
            )
            return None

    def _parse_spec(self, spec: str | None) -> WakeSpec:
        if not (spec or "").strip():
            raise ValueError("timer wake requires a spec (in/at/every/daily)")
        return parse_spec(spec or "")

    @staticmethod
    def _budget(times: int | None, *, default: int | None) -> int | None:
        """``times`` → 剩余预算（``None`` = 无限，只有 timer 允许）。"""
        if times is None:
            return default
        if not isinstance(times, int):
            raise ValueError(f"times must be an integer, got {times!r}")
        if times <= 0:
            raise ValueError(f"times must be >= 1, got {times}")
        return times


__all__ = ["CreatedWake", "WakeCycleError", "WakeService", "WakeUnavailableError"]
