"""Per-agent eligibility, cancellation and storage for incremental Dreaming."""

from __future__ import annotations

import asyncio
import json
import uuid
from dataclasses import dataclass
from datetime import datetime
from typing import TYPE_CHECKING, Any, Literal

from wing.aside import AsideResult, dream_spec
from wing.common.logger import log
from wing.event import NoticeEvent
from wing.memory.service import MemoryService, validate_note
from wing.memory.types import Document, InvalidMemory

if TYPE_CHECKING:
    from .core import WingAgent
    from .react_loop import ReActLoop

_MIN_CALLS = 6
_MAX_NOTES = 3
_COMPLETE_STOPS = {None, "stop", "end_turn", "stop_sequence"}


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
    if result.tools_ignored or result.stop_reason not in _COMPLETE_STOPS:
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

    def enter_idle(self) -> None:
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

    def invalidate(self) -> None:
        self._idle_since = None
        self._active_id = None
        if self._task is not None:
            self._task.cancel()

    def reset(self) -> None:
        self.invalidate()
        self._main_loop.successful_main_calls = 0
        self._attempted_through = self._reviewed_through = 0

    def stop(self) -> asyncio.Task[None] | None:
        self._stopped = True
        self.invalidate()
        return self._task

    def _eligible(self) -> bool:
        agent = self._agent
        return (
            not self._stopped
            and self._idle_since is not None
            and self._main_loop.successful_main_calls - self._attempted_through
            >= _MIN_CALLS
            and agent.status == "idle"
            and not agent.has_pending_input
            and not agent.compacting
            and not agent.closing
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
            await self._dream(request_id, through)

    async def _dream(self, request_id: str, through: int) -> None:
        agent = self._agent
        count = through - self._reviewed_through
        written = 0
        failed = 0
        try:
            workspace = str(agent.cwd) if agent.cwd is not None else None
            message_uuid = agent.context_manager.last_context_message_uuid()
            ts = datetime.now().isoformat()
            result = await agent.aside(dream_spec(count), request_id=request_id)
            if self._active_id != request_id:
                return
            log.info(
                f"Dream usage: session={agent.session_id} request={request_id} through={through} "
                f"prompt={result.usage.prompt_tokens} cached={result.usage.cached_tokens} "
                f"completion={result.usage.completion_tokens}"
            )
            notes = _notes(result)
            for index, (summary, content) in enumerate(notes):
                if self._active_id != request_id:
                    return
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
                try:
                    await self._memory.save(document)
                except Exception as error:
                    failed += 1
                    log.warning(
                        f"Dream save failed: session={agent.session_id} "
                        f"request={request_id} kind={type(error).__name__}"
                    )
                else:
                    written += 1
        except Exception as error:
            if self._active_id == request_id:
                log.warning(
                    f"Dream failed: session={agent.session_id} "
                    f"request={request_id} kind={type(error).__name__}"
                )
                self._notice(request_id, "warning", "记忆整理失败，未保存记录。")
            return
        if self._active_id != request_id:
            return
        log.info(
            f"Dream storage: session={agent.session_id} request={request_id} saved={written} failed={failed}"
        )
        if failed:
            self._notice(
                request_id,
                "warning",
                f"记忆整理已保存 {written} 条，{failed} 条保存失败。",
            )
        else:
            self._reviewed_through = through
            if written:
                self._notice(request_id, "info", f"记忆整理已保存 {written} 条。")

    def _notice(
        self, request_id: str, level: Literal["info", "warning"], message: str
    ) -> None:
        with self._agent.sink.best_effort():
            self._agent.emit(
                NoticeEvent(level=level, message=message, request_id=request_id)
            )
