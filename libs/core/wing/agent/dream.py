"""Per-agent eligibility, cancellation and storage for incremental Dreaming."""

from __future__ import annotations

import asyncio
import json
import uuid
from collections import Counter
from collections.abc import AsyncGenerator, Callable, Generator
from contextlib import asynccontextmanager, contextmanager
from dataclasses import dataclass, field
from datetime import UTC, datetime
from typing import TYPE_CHECKING, Any, Literal

from wing.aside import AsideResult, dream_spec
from wing.common.logger import log
from wing.event import NoticeEvent
from wing.memory.service import MemoryService, validate_note
from wing.memory.types import DreamNote, InvalidMemory, MemoryWriteUnconfirmed
from wing.request_context import reset_request_context, set_request_context
from wing.schema.llm import TEXT_STOP_REASONS
from wing.telemetry import registry

if TYPE_CHECKING:
    from .aside import AsideChannel
    from .core import WingAgent
    from .react_loop import ReActLoop

_MIN_CALLS = 6
_MAX_NOTES = 3
_GENERATION_TIMEOUT_SECONDS = 120

_DREAM_STARTED = registry.counter("wing_dream_started_total", "Dream batches admitted")
_DREAM_FINISHED = registry.counter(
    "wing_dream_finished_total",
    "Dream batch outcomes (timeout means the Dream generation deadline expired)",
    ("outcome",),
)
_DREAM_NOTES = registry.counter(
    "wing_dream_notes_total", "Dream candidate note outcomes", ("outcome",)
)
_DREAM_STARTED.inc(0)
for _outcome in (
    "timeout",
    "cancelled",
    "generation_error",
    "invalid",
    "empty",
    "unconfirmed",
    "partial",
    "write_error",
    "saved",
):
    _DREAM_FINISHED.inc(0, outcome=_outcome)
for _outcome in ("inserted", "failed", "unconfirmed", "skipped"):
    _DREAM_NOTES.inc(0, outcome=_outcome)


class DreamSlot:
    """A gateway-wide slot that stays closed until a cancelled transport has exited."""

    def __init__(self) -> None:
        self._lock = asyncio.Lock()
        self._draining: asyncio.Task[AsideResult] | None = None
        self._cancellations: set[asyncio.Task[None]] = set()
        self._waiters: set[Callable[[bool], None]] = set()

    @asynccontextmanager
    async def acquire(self, notify: Callable[[bool], None]) -> AsyncGenerator[None]:
        self._waiters.add(notify)
        try:
            if self._draining is not None:
                notify(True)
            async with self._lock:
                if self._draining is not None:
                    await asyncio.wait((self._draining,))
                self._waiters.discard(notify)
                yield
        finally:
            self._waiters.discard(notify)

    def drain(
        self, task: asyncio.Task[AsideResult], cleanup: asyncio.Task[None]
    ) -> None:
        self._cancellations.add(cleanup)
        cleanup.add_done_callback(self._cancellations.discard)
        self._draining = task
        task.add_done_callback(self._resume)
        for notify in self._waiters:
            notify(True)

    async def finish_cancellations(self, timeout: float) -> None:
        """Let retry workers finish within the gateway's remaining shutdown budget."""
        if self._cancellations:
            _, pending = await asyncio.wait(tuple(self._cancellations), timeout=timeout)
            if pending:
                for cleanup in pending:
                    cleanup.cancel()
                await asyncio.gather(*pending, return_exceptions=True)
        if self._draining is not None and not self._draining.done():
            log.warning(
                "Dream shutdown: provider still running after the cancellation budget"
            )

    def _resume(self, task: asyncio.Task[AsideResult]) -> None:
        if self._draining is task:
            self._draining = None
            for notify in self._waiters:
                notify(False)


@dataclass(frozen=True)
class DreamSettings:
    idle_seconds: float
    slot: DreamSlot = field(default_factory=DreamSlot)


def _unique_fields(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise InvalidMemory("Duplicate candidate fields.")
    return fields


def _notes(result: AsideResult) -> list[tuple[str, str]]:
    if (
        result.tool_attempted
        or result.tools_ignored
        or result.stop_reason not in TEXT_STOP_REASONS
    ):
        raise InvalidMemory("Dream output did not finish as plain text.")
    data = json.loads(result.content, object_pairs_hook=_unique_fields)
    if not isinstance(data, list) or len(data) > _MAX_NOTES:
        raise InvalidMemory("Dream output must be an array of at most three notes.")
    notes: list[tuple[str, str]] = []
    for entry in data:
        if not isinstance(entry, dict) or entry.keys() != {"summary", "content"}:
            raise InvalidMemory("Dream notes require only summary and content.")
        summary, content = entry["summary"], entry["content"]
        validate_note(summary, content)
        notes.append((summary, content))
    return notes


class Dreaming:
    def __init__(
        self,
        agent: WingAgent,
        main_loop: ReActLoop,
        aside: AsideChannel,
        memory: MemoryService,
        settings: DreamSettings,
    ) -> None:
        self._agent = agent
        self._main_loop = main_loop
        self._aside = aside
        self._memory = memory
        self._settings = settings
        self._attempted_through = 0
        self._reviewed_through = 0
        self._idle_since: float | None = None
        self._task: asyncio.Task[None] | None = None
        self._active_id: str | None = None
        self._stopped = False
        self._turn_eligible = False
        self._interrupts = 0

    def start_turn(self) -> None:
        self.leave_idle()
        self._turn_eligible = self._interrupts == 0

    def enter_idle(self) -> None:
        if self._turn_eligible and self._is_idle():
            self._idle_since = asyncio.get_running_loop().time()
            self._schedule()

    def leave_idle(self) -> None:
        self._idle_since = None
        self.pause_idle()

    def pause_idle(self) -> None:
        if self._active_id is None and self._task is not None:
            self._task.cancel()

    def resume_idle(self) -> None:
        if self._idle_since is not None:
            self.enter_idle()

    @contextmanager
    def interrupting(self) -> Generator[None]:
        self._interrupts += 1
        self._invalidate()
        try:
            yield
        finally:
            self._interrupts -= 1

    def _invalidate(self) -> None:
        self._turn_eligible = False
        self._idle_since = None
        self._active_id = None
        if self._task is not None:
            self._task.cancel()

    def reset(self) -> None:
        self._invalidate()
        self._main_loop.successful_main_calls = 0
        self._attempted_through = self._reviewed_through = 0

    def stop(self) -> asyncio.Task[None] | None:
        self._stopped = True
        self._invalidate()
        return self._task

    def _is_idle(self) -> bool:
        agent = self._agent
        return (
            not self._stopped
            and self._interrupts == 0
            and agent.status == "idle"
            and not agent.has_pending_input
            and not agent.compacting
            and not agent.closing
        )

    def _eligible(self) -> bool:
        return (
            self._idle_since is not None
            and self._main_loop.successful_main_calls - self._attempted_through
            >= _MIN_CALLS
            and self._is_idle()
        )

    def _schedule(self) -> None:
        if self._task is not None or not self._eligible():
            return
        assert self._idle_since is not None
        loop = asyncio.get_running_loop()
        deadline = self._idle_since + self._settings.idle_seconds
        self._task = loop.create_task(self._run(deadline))
        self._task.add_done_callback(self._finished)

    def _finished(self, task: asyncio.Task[None]) -> None:
        self._task = None
        self._active_id = None
        if not task.cancelled() and (error := task.exception()) is not None:
            self._idle_since = None
            log.error(
                f"Dream task failed: session={self._agent.session_id} kind={type(error).__name__}"
            )
        self._schedule()

    async def _run(self, deadline: float) -> None:
        loop = asyncio.get_running_loop()
        while (delay := deadline - loop.time()) > 0:
            await asyncio.sleep(delay)
        async with self._settings.slot.acquire(self._queue_notice):
            if not self._eligible():
                return
            through = self._main_loop.successful_main_calls
            self._attempted_through = through
            _DREAM_STARTED.inc()
            outcome = "generation_error"
            try:
                request_id = uuid.uuid4().hex
                self._active_id = request_id
                token = set_request_context(
                    request_id=request_id, session_id=self._agent.session_id
                )
                try:
                    outcome = await self._dream(request_id, through)
                finally:
                    reset_request_context(token)
            except asyncio.CancelledError:
                outcome = "cancelled"
                raise
            finally:
                _DREAM_FINISHED.inc(outcome=outcome)

    async def _dream(self, request_id: str, through: int) -> str:
        agent = self._agent
        count = through - self._reviewed_through
        outcome = "generation_error"
        try:
            workspace = str(agent.cwd) if agent.cwd is not None else None
            message_uuid = agent.context_manager.last_context_message_uuid()
            if message_uuid is None:
                raise InvalidMemory("Dream requires a source message UUID.")
            ts = datetime.now(UTC).isoformat()
            loop = asyncio.get_running_loop()
            deadline = loop.time() + _GENERATION_TIMEOUT_SECONDS
            generation = self._aside.start(dream_spec(count), request_id)
            try:
                _, pending = await asyncio.wait(
                    (generation,), timeout=deadline - loop.time()
                )
            except asyncio.CancelledError:
                self._drain(generation)
                raise
            if pending or loop.time() >= deadline:
                self._active_id = None
                self._notice("warning", "记忆整理超时，未保存记录。")
                log.warning(
                    f"Dream generation timed out: session={agent.session_id} request={request_id}"
                )
                self._drain(generation)
                return "timeout"
            result = generation.result()
            if self._active_id != request_id:
                return "cancelled"
            log.info(
                f"Dream usage: session={agent.session_id} request={request_id} through={through} "
                f"prompt={result.usage.prompt_tokens} cached={result.usage.cached_tokens} "
                f"completion={result.usage.completion_tokens}"
            )
            outcome = "invalid"
            notes = _notes(result)
        except Exception as error:
            if self._active_id != request_id:
                return "cancelled"
            log.warning(
                f"Dream failed: session={agent.session_id} "
                f"request={request_id} kind={type(error).__name__}"
            )
            message = (
                "记忆整理生成失败（调用超时），未保存记录。"
                if isinstance(error, TimeoutError)
                else "记忆整理失败，未保存记录。"
            )
            self._notice("warning", message)
            return outcome

        if not notes:
            self._reviewed_through = through
            return "empty"
        outcome = await self._store_notes(
            request_id,
            [
                DreamNote(
                    ts=ts,
                    session_id=agent.session_id,
                    message_uuid=message_uuid,
                    model_name=result.model,
                    workspace=workspace,
                    summary=summary,
                    content=content,
                )
                for summary, content in notes
            ],
        )
        if outcome == "saved":
            self._reviewed_through = through
            self._notice("info", f"记忆整理已保存 {len(notes)} 条。")
        return outcome

    async def _store_notes(self, request_id: str, notes: list[DreamNote]) -> str:
        outcomes: Counter[str] = Counter()
        try:
            for index, note in enumerate(notes, start=1):
                if self._active_id != request_id:
                    break
                outcome = "unconfirmed"
                try:
                    await self._memory.create_dream(note)
                except Exception as error:
                    if not isinstance(error, (TimeoutError, MemoryWriteUnconfirmed)):
                        outcome = "failed"
                    log.warning(
                        f"Dream save failed: session={self._agent.session_id} "
                        f"request={request_id} candidate={index} kind={type(error).__name__}"
                    )
                else:
                    outcome = "inserted"
                finally:
                    outcomes[outcome] += 1
                    _DREAM_NOTES.inc(outcome=outcome)
        finally:
            skipped = len(notes) - outcomes.total()
            if skipped:
                _DREAM_NOTES.inc(skipped, outcome="skipped")
            written = outcomes["inserted"]
            failed = outcomes["failed"]
            unconfirmed = outcomes["unconfirmed"]
            if failed or unconfirmed or self._active_id == request_id:
                log.info(
                    f"Dream storage: session={self._agent.session_id} request={request_id} "
                    f"saved={written} failed={failed} unconfirmed={unconfirmed}"
                )
            if failed or unconfirmed:
                message = f"记忆整理已保存 {written} 条，{failed} 条保存失败。"
                if unconfirmed:
                    message += f"{unconfirmed} 条提交结果未确认。"
                if skipped:
                    message += f"{skipped} 条未尝试。"
                self._notice("warning", message)

        if self._active_id != request_id:
            return "cancelled"
        if unconfirmed:
            return "unconfirmed"
        if failed:
            return "partial" if written else "write_error"
        return "saved"

    def _drain(self, generation: asyncio.Task[AsideResult]) -> None:
        if not generation.done():
            cleanup = self._aside.cancel_in_background(generation)
            self._settings.slot.drain(generation, cleanup)

    def _queue_notice(self, paused: bool) -> None:
        if not self._eligible():
            return
        token = set_request_context(session_id=self._agent.session_id)
        try:
            if paused:
                self._notice("warning", "记忆整理队列已暂停，正在等待前一批旁路退出。")
            else:
                self._notice("info", "前一批旁路已退出，记忆整理队列已恢复。")
        finally:
            reset_request_context(token)

    def _notice(self, level: Literal["info", "warning"], message: str) -> None:
        with self._agent.sink.best_effort():
            self._agent.emit(NoticeEvent(level=level, message=message))
