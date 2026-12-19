"""Per-agent eligibility, cancellation and storage for incremental Dreaming."""

from __future__ import annotations

import asyncio
import json
import uuid
from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import datetime
from typing import TYPE_CHECKING, Any, Literal

from wing.aside import AsideResult, dream_spec
from wing.common.logger import log
from wing.event import NoticeEvent
from wing.memory.service import MemoryService, validate_note
from wing.memory.types import Document, InvalidMemory
from wing.request_context import reset_request_context, set_request_context

if TYPE_CHECKING:
    from .core import WingAgent
    from .react_loop import ReActLoop

_MIN_CALLS = 6
_MAX_NOTES = 3
_GENERATION_TIMEOUT_SECONDS = 120
_COMPLETE_STOPS = {"stop", "end_turn", "stop_sequence"}


@dataclass(frozen=True)
class DreamSettings:
    idle_seconds: float
    slot: asyncio.Lock


def _unique_fields(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise InvalidMemory("Duplicate candidate fields.")
    return fields


def _notes(result: AsideResult) -> list[tuple[str, str]]:
    if (
        result.tool_attempted
        or result.tools_ignored
        or result.stop_reason not in _COMPLETE_STOPS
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
        memory: MemoryService,
        settings: DreamSettings,
    ) -> None:
        self._agent = agent
        self._main_loop = main_loop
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
        async with self._settings.slot:
            if not self._eligible():
                return
            through = self._main_loop.successful_main_calls
            self._attempted_through = through
            request_id = uuid.uuid4().hex
            self._active_id = request_id
            token = set_request_context(
                request_id=request_id, session_id=self._agent.session_id
            )
            try:
                await self._dream(request_id, through)
            finally:
                reset_request_context(token)

    async def _dream(self, request_id: str, through: int) -> None:
        agent = self._agent
        count = through - self._reviewed_through
        try:
            workspace = str(agent.cwd) if agent.cwd is not None else None
            message_uuid = agent.context_manager.last_context_message_uuid()
            ts = datetime.now().isoformat()
            async with asyncio.timeout(_GENERATION_TIMEOUT_SECONDS) as deadline:
                result = await agent.aside(dream_spec(count), request_id=request_id)
            if deadline.expired():
                raise TimeoutError
            if self._active_id != request_id:
                return
            log.info(
                f"Dream usage: session={agent.session_id} request={request_id} through={through} "
                f"prompt={result.usage.prompt_tokens} cached={result.usage.cached_tokens} "
                f"completion={result.usage.completion_tokens}"
            )
            notes = _notes(result)
        except Exception as error:
            if self._active_id == request_id:
                log.warning(
                    f"Dream failed: session={agent.session_id} "
                    f"request={request_id} kind={type(error).__name__}"
                )
                message = (
                    "记忆整理超时，未保存记录。"
                    if isinstance(error, TimeoutError)
                    else "记忆整理失败，未保存记录。"
                )
                self._notice("warning", message)
            return

        attempted = written = failed = 0
        try:
            for index, (summary, content) in enumerate(notes):
                if self._active_id != request_id:
                    break
                document = Document(
                    id=f"m_{request_id}_{index}",
                    source="dream",
                    ts=ts,
                    session_id=agent.session_id,
                    message_uuid=message_uuid,
                    model_name=result.model,
                    workspace=workspace,
                    summary=summary,
                    content=content,
                )
                attempted += 1
                try:
                    await self._memory.save(document)
                except Exception as error:
                    if not isinstance(error, TimeoutError):
                        failed += 1
                    log.warning(
                        f"Dream save failed: session={agent.session_id} "
                        f"request={request_id} kind={type(error).__name__}"
                    )
                else:
                    written += 1
        finally:
            pending = attempted - written - failed
            if failed or pending or self._active_id == request_id:
                log.info(
                    f"Dream storage: session={agent.session_id} request={request_id} "
                    f"saved={written} failed={failed} unconfirmed={pending}"
                )
            if failed or pending:
                skipped = len(notes) - attempted
                message = f"记忆整理已保存 {written} 条，{failed} 条保存失败。"
                if pending:
                    message += f"{pending} 条提交结果未确认。"
                if skipped:
                    message += f"{skipped} 条未尝试。"
                self._notice("warning", message)

        if self._active_id == request_id and not (failed or pending):
            self._reviewed_through = through
            if written:
                self._notice("info", f"记忆整理已保存 {written} 条。")

    def _notice(self, level: Literal["info", "warning"], message: str) -> None:
        with self._agent.sink.best_effort():
            self._agent.emit(NoticeEvent(level=level, message=message))
