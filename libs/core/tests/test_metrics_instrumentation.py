"""Domain instrumentation records facts in the process registry."""

from __future__ import annotations

import asyncio
import json
import sqlite3
from contextlib import closing, suppress
from datetime import datetime, timedelta
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import httpx
import pytest
from fastapi.testclient import TestClient

from _support import (
    gateway_server,
    make_cm,
    openai_provider,
    png_bytes,
    wait_until_async,
)
from wing.background import BackgroundScheduler, PeriodicJob
from wing.chain import TrackedList
from wing.context import CompactionAborted, Compactor, ContextManager, PendingCompact
from wing.db import Database
from wing.event import EventTarget, NoticeEvent, TurnResultEvent, WingEvent
from wing.event_bus import event_bus
from wing.gateway.frames import Frame
from wing.gateway.remote_tools import RemoteToolManager
from wing.provider.base import ModelProvider
from wing.request_context import session_context
from wing.schema import (
    LLMResponse,
    LLMUsage,
    Message,
    TextBlock,
    ToolCallDelta,
    ToolError,
)
from wing.session import SessionManager
from wing.store import FileSessionStore, HistoryWriteUncertain, SessionMetadata
from wing.store.file import FileMessageLog
from wing.telemetry.registry import Registry, registry
from wing.wake import WakeCycleError, WakeService
from wing.wake.ports import WakePorts
from wing.wake.scheduler import TriggerSource, WakeScheduler
from wing.wake.store import WakeWriteLost

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")


def _samples(source: Registry = registry) -> dict[str, float]:
    return {
        key: float(value)
        for line in source.render().splitlines()
        if not line.startswith("#")
        for key, value in (line.rsplit(" ", 1),)
    }


def _delta(before: dict[str, float], sample: str) -> float:
    return _samples().get(sample, 0) - before.get(sample, 0)


@pytest.mark.asyncio
async def test_session_metrics_count_only_completed_lifecycle_changes(tmp_path: Path):
    store = FileSessionStore(tmp_path / "sessions")
    manager = SessionManager({"file": store})
    before = _samples()
    live = manager.create_session()
    sid = live.session_id
    live.context_manager.add_message(Message(role="user", content="hello"))
    try:
        assert manager.resume_session(sid) is live
        assert _delta(before, "wing_session_hydrations_total") == 0
        assert manager.release_session(sid)[0]
        assert not manager.release_session(sid)[0]
        await manager.wait_teardowns()

        resumed = manager.resume_session(sid)
        assert resumed is not live
        assert manager.resume_session(sid) is resumed
        assert _delta(before, "wing_session_hydrations_total") == 1
        assert _delta(before, "wing_session_hydration_seconds_count") == 1
        assert _delta(before, 'wing_sessions_evicted_total{reason="released"}') == 1

        assert manager.evict_idle_sessions(ttl_seconds=0) == [sid]
        assert manager.evict_idle_sessions(ttl_seconds=0) == []
        await manager.wait_teardowns()
        manager.resume_session(sid)
        assert manager.archive_session(sid)[0]
        assert not manager.archive_session(sid)[0]
        assert _delta(before, 'wing_sessions_evicted_total{reason="idle"}') == 1
        assert _delta(before, 'wing_sessions_evicted_total{reason="archived"}') == 1
        assert _delta(before, 'wing_sessions_archived_total{trigger="manual"}') == 1

        manager.create_session(session_id="extra")
        assert manager.evict("extra", reason="idle user-generated reason")
        assert _delta(before, 'wing_sessions_evicted_total{reason="other"}') == 1
        assert (
            'wing_sessions_evicted_total{reason="idle user-generated reason"}'
            not in _samples()
        )

        store.save_metadata(
            "old",
            SessionMetadata(
                last_interaction=(datetime.now() - timedelta(days=10)).isoformat()
            ),
        )
        store.open_log("old").append([{"role": "user", "content": "hi", "uuid": "msg"}])
        assert await manager.archive_stale_sessions(1) == ["old"]
        assert _delta(before, 'wing_sessions_archived_total{trigger="auto"}') == 1
        assert _delta(before, 'wing_sessions_archived_total{trigger="manual"}') == 1
    finally:
        await manager.wait_teardowns()


@pytest.mark.parametrize(
    ("outcome", "summary"),
    [
        ("applied", "<summary>compressed</summary>"),
        ("discarded", "<summary>compressed</summary>"),
        ("failed", "missing summary tags"),
        ("failed", None),
    ],
)
@pytest.mark.asyncio
async def test_auto_compaction_reports_result_and_usage(
    tmp_path: Path, outcome: str, summary: str | None
):
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="x" * 800))
    cm.add_message(
        Message(role="assistant", content_blocks=[TextBlock(text="y" * 800)])
    )
    cm.add_message(Message(role="user", content="z" * 800))
    provider = MagicMock(spec=ModelProvider)

    async def generate(*args: Any, **kwargs: Any):
        if summary is None:
            raise RuntimeError("fake provider failure")
        yield LLMResponse(
            content=summary,
            usage=LLMUsage(prompt_tokens=45, completion_tokens=7),
        )

    provider.generate = generate
    before = _samples()
    await cm.get_messages_for_llm("m", provider, list)
    task = cm._pending_compact_task
    assert task is not None
    await task

    if outcome == "applied":
        await cm.get_messages_for_llm("m", provider, list)
    elif outcome == "discarded":
        cm._discard_pending_compact()
        cm._discard_pending_compact()
    assert cm._pending_compact_result is None
    for label in ("applied", "discarded", "failed"):
        assert _delta(
            before, f'wing_compactions_total{{mode="auto",outcome="{label}"}}'
        ) == (label == outcome)
    assert _delta(before, 'wing_compaction_duration_seconds_count{mode="auto"}') == 1
    assert _delta(
        before, 'wing_compaction_tokens_total{mode="auto",kind="prompt"}'
    ) == (0 if summary is None else 45)
    assert _delta(
        before, 'wing_compaction_tokens_total{mode="auto",kind="completion"}'
    ) == (0 if summary is None else 7)


@pytest.mark.parametrize(
    ("prompt_tokens", "valid_summary", "counted_prompt"),
    [(23, True, 23), (-1, True, 0), (23, False, 23)],
)
@pytest.mark.asyncio
async def test_manual_compaction_records_usage_and_application(
    tmp_path: Path, prompt_tokens: int, valid_summary: bool, counted_prompt: int
):
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="hello"))
    provider = MagicMock(spec=ModelProvider)

    async def generate(*args: Any, **kwargs: Any):
        yield LLMResponse(
            content="<summary>compressed</summary>" if valid_summary else "bad summary",
            usage=LLMUsage(prompt_tokens=prompt_tokens, completion_tokens=4),
        )

    provider.generate = generate
    before = _samples()
    if valid_summary:
        assert await cm.do_manual_compact("m", provider, list) == (prompt_tokens, 4)
        assert "compressed" in (cm.get_context_window()[0].content or "")
    else:
        with pytest.raises(RuntimeError, match="can't extract summary"):
            await cm.do_manual_compact("m", provider, list)
        assert cm.get_context_window()[0].content == "hello"
    assert _delta(
        before, 'wing_compactions_total{mode="manual",outcome="applied"}'
    ) == int(valid_summary)
    assert _delta(before, 'wing_compaction_duration_seconds_count{mode="manual"}') == 1
    assert (
        _delta(before, 'wing_compaction_tokens_total{mode="manual",kind="prompt"}')
        == counted_prompt
    )
    assert (
        _delta(before, 'wing_compaction_tokens_total{mode="manual",kind="completion"}')
        == 4
    )


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("prompt_counts", "counted_prompt"),
    [
        ((2**31,), 2**31),
        ((10**309,), 0),
        ((2**53, 1, 1, 1, 1), 2**53 + 4),
    ],
    ids=["above-former-limit", "float-overflow", "exact-integer-accumulation"],
)
async def test_compaction_records_provider_token_kinds_independently(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    prompt_counts: tuple[int, ...],
    counted_prompt: int,
):
    isolated = Registry()
    family = "wing_compaction_tokens_total"
    monkeypatch.setattr(
        "wing.context.manager._compaction_tokens",
        isolated.counter(family, "Tokens used by compaction calls", ("mode", "kind")),
    )
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="hello"))
    provider = openai_provider("compaction")
    await provider._client.aclose()
    payload = {
        "choices": [{"message": {"content": "<summary>compressed</summary>"}}],
        "usage": {"prompt_tokens": 0, "completion_tokens": 7},
    }
    async with httpx.AsyncClient(
        base_url="https://api.example.com",
        transport=httpx.MockTransport(lambda _: httpx.Response(200, json=payload)),
    ) as client:
        provider._client = client
        for prompt_tokens in prompt_counts:
            payload["usage"] = {"prompt_tokens": prompt_tokens, "completion_tokens": 7}
            assert await cm.do_manual_compact("m", provider, list) == (prompt_tokens, 7)
    assert "compressed" in (cm.get_context_window()[0].content or "")
    samples = _samples(isolated)
    prompt_sample = f'{family}{{mode="manual",kind="prompt"}}'
    if counted_prompt:
        assert samples[prompt_sample] == counted_prompt
    else:
        assert prompt_sample not in samples
    assert samples[f'{family}{{mode="manual",kind="completion"}}'] == 7 * len(
        prompt_counts
    )


@pytest.mark.asyncio
async def test_compaction_survives_usage_callback_failure(tmp_path: Path, monkeypatch):
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="hello"))
    provider = MagicMock(spec=ModelProvider)
    usage = LLMUsage(prompt_tokens=45, completion_tokens=7)
    record_usage = MagicMock(side_effect=RuntimeError("observer failed"))
    monkeypatch.setattr("wing.context.manager._record_compaction_tokens", record_usage)

    async def generate(*args: Any, **kwargs: Any):
        yield LLMResponse(
            content="<summary>compressed</summary>",
            usage=usage,
        )

    provider.generate = generate
    before = _samples()
    assert await cm.do_manual_compact("m", provider, list) == (45, 7)
    assert "compressed" in (cm.get_context_window()[0].content or "")
    record_usage.assert_called_once_with("manual", usage)
    assert (
        _delta(before, 'wing_compactions_total{mode="manual",outcome="applied"}') == 1
    )


@pytest.mark.parametrize(
    ("error", "status"),
    [
        (TimeoutError(), 504),
        (Exception("failed"), 500),
        (LookupError(), 404),
        (RuntimeError("can't extract summary"), 400),
        (CompactionAborted("chain changed"), 409),
    ],
)
def test_manual_compaction_http_failure_mapping(
    tmp_path: Path, monkeypatch, error, status
):
    with gateway_server(tmp_path, monkeypatch) as server:
        monkeypatch.setattr(
            server.runtime, "compact_session", AsyncMock(side_effect=error)
        )
        before = _samples()
        response = TestClient(server._app).post(
            "/api/session/compact", json={"session_id": "metrics"}
        )
        assert response.status_code == status
        assert (
            _delta(before, 'wing_compactions_total{mode="manual",outcome="failed"}')
            == 0
        )


@pytest.mark.asyncio
async def test_manual_compaction_http_timeout_settles_actual_cancellation(
    tmp_path, monkeypatch
):
    provider_started = asyncio.Event()

    async def limited_wait(awaitable, *, timeout):
        assert timeout == 1200.0
        task = asyncio.create_task(awaitable)
        try:
            await asyncio.wait_for(provider_started.wait(), timeout=3)
        except BaseException:
            task.cancel()
            with suppress(asyncio.CancelledError):
                await task
            raise
        return await asyncio.wait_for(task, timeout=0)

    monkeypatch.setattr(
        "wing.gateway.routes.session.asyncio",
        SimpleNamespace(wait_for=limited_wait, TimeoutError=asyncio.TimeoutError),
    )

    async def hold_response(request):
        provider_started.set()
        await asyncio.Future()

    provider = openai_provider("compaction")
    await provider._client.aclose()
    async with httpx.AsyncClient(
        base_url="https://api.example.com", transport=httpx.MockTransport(hold_response)
    ) as provider_client:
        provider._client = provider_client
        with gateway_server(tmp_path, monkeypatch) as server:
            session = server.runtime.create_session()
            monkeypatch.setattr(
                type(session.agent), "model_provider", property(lambda _: provider)
            )
            cm = session.context_manager
            cm.add_message(Message(role="user", content="hello"))
            chain_before = [message.uuid for message in cm.get_context_window()]
            before = _samples()
            try:
                async with httpx.AsyncClient(
                    base_url="http://testserver",
                    transport=httpx.ASGITransport(app=server._app),
                ) as client:
                    response = await client.post(
                        "/api/session/compact", json={"session_id": session.session_id}
                    )
                assert provider_started.is_set()
                assert response.status_code == 504
                assert [
                    message.uuid for message in cm.get_context_window()
                ] == chain_before
                assert not session.agent.compacting
            finally:
                server.runtime.sm.release_session(session.session_id)
                await server.runtime.sm.wait_teardowns()

    assert (
        _delta(
            before,
            'wing_http_requests_total{method="POST",route="/api/session/compact",status="504"}',
        )
        == 1
    )
    assert _delta(before, 'wing_compaction_started_total{mode="manual"}') == 1
    assert (
        _delta(
            before,
            'wing_compaction_generation_total{mode="manual",outcome="cancelled"}',
        )
        == 1
    )
    assert (
        _delta(before, 'wing_compactions_total{mode="manual",outcome="cancelled"}') == 1
    )
    assert _delta(before, 'wing_compactions_total{mode="manual",outcome="failed"}') == 0


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("response", "outcome", "output_format", "throws"),
    [
        (None, "no_response", None, True),
        (
            LLMResponse(reasoning_content="<summary>hidden</summary>"),
            "missing_tags",
            "missing_tags",
            True,
        ),
        (
            LLMResponse(
                content="<summary><read-files></read-files></summary>",
                tool_attempted=True,
            ),
            "generated",
            "empty_summary",
            False,
        ),
        (
            LLMResponse(content="<summary>visible<summary>nested</summary></summary>"),
            "generated",
            "noncanonical",
            False,
        ),
        (
            LLMResponse(
                content="<summary>visible</summary>",
                tool_call_deltas=[ToolCallDelta(id="call", name="Read")],
            ),
            "generated",
            "tool_attempted",
            False,
        ),
        (
            LLMResponse(
                content="<summary>visible<last-user-message>copy</last-user-message></summary>"
            ),
            "generated",
            "noncanonical",
            False,
        ),
        (
            LLMResponse(content="<summary>valid text<read-files /></summary>"),
            "generated",
            "noncanonical",
            False,
        ),
        (
            LLMResponse(content='<summary>x<summary attr="bad">foo</summary>'),
            "generated",
            "noncanonical",
            False,
        ),
        (
            LLMResponse(
                content="<summary>visible<read-files /></summary>",
                tool_attempted=True,
            ),
            "generated",
            "tool_attempted",
            False,
        ),
        (
            LLMResponse(content="<summary>mentions <summary-example /></summary>"),
            "generated",
            "valid",
            False,
        ),
        (
            LLMResponse(
                content="<summary>visible</summary>", reasoning_content="hidden"
            ),
            "generated",
            "valid",
            False,
        ),
    ],
)
async def test_compaction_classifies_output_once(
    tmp_path, response, outcome, output_format, throws
):
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="hello"))
    provider = MagicMock(spec=ModelProvider)

    async def generate(*args, **kwargs):
        if response is not None:
            yield response

    provider.generate = generate
    before = _samples()
    if throws:
        with pytest.raises(RuntimeError, match="can't extract summary"):
            await cm.do_manual_compact("m", provider, list)
    else:
        await cm.do_manual_compact("m", provider, list)
    assert _delta(before, 'wing_compaction_started_total{mode="manual"}') == 1
    for label in (
        "generated",
        "no_response",
        "missing_tags",
        "provider_error",
        "cancelled",
        "internal_error",
    ):
        assert _delta(
            before,
            f'wing_compaction_generation_total{{mode="manual",outcome="{label}"}}',
        ) == (label == outcome)
    for label in (
        "valid",
        "noncanonical",
        "empty_summary",
        "tool_attempted",
        "missing_tags",
    ):
        assert _delta(
            before, f'wing_compaction_output_total{{mode="manual",format="{label}"}}'
        ) == (label == output_format)
    assert _delta(
        before, 'wing_compactions_total{mode="manual",outcome="applied"}'
    ) == (not throws)
    assert (
        _delta(before, 'wing_compactions_total{mode="manual",outcome="failed"}')
        == throws
    )


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", ["cleanup", "render", "sync_tools"])
async def test_compaction_separates_response_and_chain_outcomes(
    tmp_path, monkeypatch, failure
):
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="hello"))
    provider = MagicMock(spec=ModelProvider)
    error = RuntimeError("injected error")

    async def generate(*args, **kwargs):
        yield LLMResponse(
            content="<summary>visible</summary>", usage=LLMUsage(prompt_tokens=5)
        )
        if failure == "cleanup":
            raise error

    provider.generate = generate
    if failure == "render":
        monkeypatch.setattr(
            "wing.context.compaction.build_compact_node", MagicMock(side_effect=error)
        )
    if failure == "sync_tools":
        monkeypatch.setattr(cm, "_sync_declared_tools", MagicMock(side_effect=error))

    before = _samples()
    with pytest.raises(RuntimeError) as caught:
        await cm.do_manual_compact("m", provider, list)
    assert caught.value is error
    generation, disposition = {
        "cleanup": ("provider_error", "failed"),
        "render": ("internal_error", "failed"),
        "sync_tools": ("generated", "applied"),
    }[failure]
    assert (
        _delta(before, 'wing_compaction_output_total{mode="manual",format="valid"}')
        == 1
    )
    assert (
        _delta(before, 'wing_compaction_tokens_total{mode="manual",kind="prompt"}') == 5
    )
    assert (
        _delta(
            before,
            f'wing_compaction_generation_total{{mode="manual",outcome="{generation}"}}',
        )
        == 1
    )
    for label in ("applied", "failed"):
        assert _delta(
            before, f'wing_compactions_total{{mode="manual",outcome="{label}"}}'
        ) == (label == disposition)
    assert (cm.get_context_window()[0].sender == "compaction") == (
        disposition == "applied"
    )


def _pending_compaction_on_disk(tmp_path):
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="x" * 4000))
    message_uuid = cm.get_context_window()[0].uuid
    assert message_uuid is not None
    pending = PendingCompact("[Compact] summary", message_uuid, message_uuid)
    cm._pending_compact_result = pending
    cm._persist_pending_compact(pending)
    return cm, pending


def test_retryable_compaction_write_failure_preserves_pending(tmp_path, monkeypatch):
    cm, pending = _pending_compaction_on_disk(tmp_path)
    log = cm._messages._log
    assert isinstance(log, FileMessageLog)
    before = _samples()
    original_window = cm.get_context_window()
    error = OSError("injected append error")

    with monkeypatch.context() as patch:
        patch.setattr(log, "append", MagicMock(side_effect=error))
        with pytest.raises(OSError) as caught:
            cm.append_with_pending_compact(Message(role="user", content="next"), list)
        assert caught.value is error
    assert cm.get_context_window() == original_window
    assert cm._pending_compact_result == cm._load_pending_compact() == pending
    assert _delta(before, 'wing_compactions_total{mode="auto",outcome="failed"}') == 0

    assert cm.append_with_pending_compact(Message(role="user", content="next"), list)
    assert cm._pending_compact_result is None
    assert cm._load_pending_compact() is None
    assert cm.get_context_window()[0].uuid == pending.node_uuid
    assert _delta(before, 'wing_compaction_started_total{mode="auto"}') == 0
    assert _delta(before, 'wing_compaction_duration_seconds_count{mode="auto"}') == 0
    assert (
        _delta(before, 'wing_compaction_tokens_total{mode="auto",kind="prompt"}') == 0
    )
    assert _delta(before, 'wing_compactions_total{mode="auto",outcome="failed"}') == 0
    assert _delta(before, 'wing_compactions_total{mode="auto",outcome="applied"}') == 1


def test_set_tip_failure_has_one_final_disposition(tmp_path, monkeypatch):
    cm, pending = _pending_compaction_on_disk(tmp_path)
    error = ValueError("injected tip error")
    monkeypatch.setattr(cm._messages, "set_tip", MagicMock(side_effect=error))
    before = _samples()
    with pytest.raises(ValueError) as caught:
        cm.append_with_pending_compact(Message(role="user", content="next"), list)

    assert caught.value is error
    assert cm._messages.find(pending.node_uuid) is not None
    assert cm._pending_compact_result is None
    assert _delta(before, 'wing_compactions_total{mode="auto",outcome="failed"}') == 1
    assert _delta(before, 'wing_compactions_total{mode="auto",outcome="applied"}') == 0


def test_restored_compaction_does_not_settle_an_applied_candidate_twice(
    tmp_path, monkeypatch
):
    cm, pending = _pending_compaction_on_disk(tmp_path)
    log = cm._messages._log
    assert isinstance(log, FileMessageLog)
    unlink = Path.unlink

    def fail_pending_unlink(path, *args, **kwargs):
        if path.name == "pending_compact.json":
            raise PermissionError("injected cleanup failure")
        return unlink(path, *args, **kwargs)

    before = _samples()
    with monkeypatch.context() as patch:
        patch.setattr(Path, "unlink", fail_pending_unlink)
        assert cm.append_with_pending_compact(
            Message(role="user", content="next"), list
        )
        assert log.read_aux("pending_compact") is not None
        assert cm._pending_compact_result is None
        assert cm.get_context_window()[0].uuid == pending.node_uuid

    restored = ContextManager(
        cm.id, TrackedList.load(log, Message), "system", Compactor(200, 50)
    )
    assert restored.get_context_window()[0].uuid == pending.node_uuid
    assert restored._pending_compact_result is None
    assert log.read_aux("pending_compact") is None
    assert not restored.append_with_pending_compact(
        Message(role="user", content="again"), list
    )
    assert _delta(before, 'wing_compactions_total{mode="auto",outcome="applied"}') == 1
    assert (
        _delta(before, 'wing_compactions_total{mode="auto",outcome="discarded"}') == 0
    )
    assert _delta(before, 'wing_compactions_total{mode="auto",outcome="failed"}') == 0


@pytest.mark.parametrize("recovery", ["restart", "retry", "replace"])
def test_discard_persists_invalidation_when_unlink_fails(
    tmp_path, monkeypatch, recovery
):
    cm, pending = _pending_compaction_on_disk(tmp_path)
    log = cm._messages._log
    assert isinstance(log, FileMessageLog)
    before = _samples()
    discarded = 'wing_compactions_total{mode="auto",outcome="discarded"}'
    with monkeypatch.context() as patch:
        patch.setattr(Path, "unlink", MagicMock(side_effect=PermissionError))
        assert cm._discard_pending_compact()
        assert cm._pending_compact_result is None
        assert log.read_aux("pending_compact") == {"discarded": pending.node_uuid}
    assert _delta(before, discarded) == 1

    if recovery == "restart":
        cm = ContextManager(
            cm.id, TrackedList.load(log, Message), "system", Compactor(200, 50)
        )
    if recovery == "replace":
        replacement = PendingCompact(
            "[Compact] next", pending.start_uuid, pending.end_uuid
        )
        cm._persist_pending_compact(replacement)
        cm._pending_compact_result = replacement
        assert cm.append_with_pending_compact(
            Message(role="user", content="next"), list
        )
        assert (
            _delta(before, 'wing_compactions_total{mode="auto",outcome="applied"}') == 1
        )
    else:
        assert cm._load_pending_compact() is None
    assert _delta(before, discarded) == 1
    cm._discard_pending_compact()
    assert _delta(before, discarded) == 1


@pytest.mark.asyncio
async def test_failed_manual_compaction_cannot_revive_discarded_candidate(
    tmp_path, monkeypatch
):
    cm, pending = _pending_compaction_on_disk(tmp_path)
    log = cm._messages._log
    assert isinstance(log, FileMessageLog)
    provider = MagicMock(spec=ModelProvider)

    async def generate(*args, **kwargs):
        yield LLMResponse(content="missing summary tags")

    provider.generate = generate
    original_window = cm.get_context_window()
    before = _samples()
    with monkeypatch.context() as patch:
        patch.setattr(Path, "unlink", MagicMock(side_effect=PermissionError))
        with pytest.raises(RuntimeError, match="can't extract summary"):
            await cm.do_manual_compact("m", provider, list)
        assert cm._pending_compact_result is None
        assert cm.get_context_window() == original_window
        assert log.read_aux("pending_compact") == {"discarded": pending.node_uuid}

    restored_log = FileMessageLog(log.path)
    restored = ContextManager(
        cm.id, TrackedList.load(restored_log, Message), "system", Compactor(200, 50)
    )
    message = Message(role="user", content="next")
    assert not restored.append_with_pending_compact(message, list)
    restored.add_message(message)
    assert restored.get_context_window() == [*original_window, message]
    assert restored._messages.find(pending.node_uuid) is None
    assert restored_log.read_aux("pending_compact") is None
    for mode, expected in (("auto", "discarded"), ("manual", "failed")):
        for outcome in ("applied", "discarded", "failed", "cancelled"):
            assert _delta(
                before, f'wing_compactions_total{{mode="{mode}",outcome="{outcome}"}}'
            ) == (outcome == expected)


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", ["replace", "sealed"])
async def test_unconfirmed_discard_keeps_candidate_and_blocks_manual_generation(
    tmp_path, monkeypatch, failure
):
    cm, pending = _pending_compaction_on_disk(tmp_path)
    log = cm._messages._log
    assert isinstance(log, FileMessageLog)
    provider = MagicMock(spec=ModelProvider)
    original_window = cm.get_context_window()
    before = _samples()
    with monkeypatch.context() as patch:
        patch.setattr(Path, "unlink", MagicMock(side_effect=PermissionError))
        if failure == "sealed":
            log.seal()
        else:
            patch.setattr("wing.common.fs.os.replace", MagicMock(side_effect=OSError))
        with pytest.raises(CompactionAborted, match="could not confirm.*discard"):
            await cm.do_manual_compact("m", provider, list)
    provider.generate.assert_not_called()
    assert cm._pending_compact_result == cm._load_pending_compact() == pending
    assert cm.get_context_window() == original_window
    assert _delta(before, 'wing_compaction_started_total{mode="manual"}') == 0
    for mode in ("auto", "manual"):
        for outcome in ("applied", "discarded", "failed", "cancelled"):
            assert (
                _delta(
                    before,
                    f'wing_compactions_total{{mode="{mode}",outcome="{outcome}"}}',
                )
                == 0
            )

    restored_log = FileMessageLog(log.path)
    restored = ContextManager(
        cm.id, TrackedList.load(restored_log, Message), "system", Compactor(200, 50)
    )
    assert restored._pending_compact_result == pending
    assert restored._discard_pending_compact()
    assert restored_log.read_aux("pending_compact") is None
    assert restored._discard_pending_compact()
    assert (
        _delta(before, 'wing_compactions_total{mode="auto",outcome="discarded"}') == 1
    )


def test_stale_pending_compaction_warns_and_retries_unconfirmed_discard(
    tmp_path, monkeypatch
):
    cm, pending = _pending_compaction_on_disk(tmp_path)
    cm.rewind(pending.start_uuid)
    notice = MagicMock()
    cm.on_background_compaction_failure = notice
    before = _samples()
    discarded = 'wing_compactions_total{mode="auto",outcome="discarded"}'
    message = Message(role="user", content="next")
    with monkeypatch.context() as patch:
        patch.setattr(Path, "unlink", MagicMock(side_effect=PermissionError))
        patch.setattr("wing.common.fs.os.replace", MagicMock(side_effect=OSError))
        assert not cm.append_with_pending_compact(message, list)
        assert not cm.append_with_pending_compact(message, list)
        notice.assert_called_once_with()
        assert cm._pending_compact_result == cm._load_pending_compact() == pending
        assert _delta(before, discarded) == 0

    assert not cm.append_with_pending_compact(message, list)
    assert cm._pending_compact_result is None
    assert cm._load_pending_compact() is None
    assert _delta(before, discarded) == 1


@pytest.mark.asyncio
async def test_superseded_compaction_cannot_publish_a_late_pending_result(tmp_path):
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="x" * 1500))
    cm.add_message(
        Message(role="assistant", content_blocks=[TextBlock(text="response")])
    )
    started = asyncio.Event()
    provider = MagicMock(spec=ModelProvider)

    async def generate(*args, **kwargs):
        started.set()
        try:
            await asyncio.Future()
        except asyncio.CancelledError:
            yield LLMResponse(content="<summary>late</summary>")

    provider.generate = generate
    before = _samples()
    await cm.get_messages_for_llm("m", provider, list)
    task = cm._pending_compact_task
    assert task is not None
    await started.wait()
    cm._discard_pending_compact()
    await task
    assert cm._pending_compact_result is None
    assert cm._load_pending_compact() is None
    assert (
        _delta(
            before, 'wing_compaction_generation_total{mode="auto",outcome="generated"}'
        )
        == 1
    )
    assert (
        _delta(before, 'wing_compactions_total{mode="auto",outcome="discarded"}') == 1
    )
    assert (
        _delta(before, 'wing_compactions_total{mode="auto",outcome="cancelled"}') == 0
    )


@pytest.mark.asyncio
async def test_cancelling_after_generation_only_cancels_disposition(
    tmp_path, monkeypatch
):
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="hello"))
    provider = MagicMock(spec=ModelProvider)
    recording = asyncio.Event()

    async def generate(*args, **kwargs):
        yield LLMResponse(content="<summary>visible</summary>")

    async def record(*args, **kwargs):
        recording.set()
        await asyncio.Future()

    provider.generate = generate
    monkeypatch.setattr(cm, "_record_compact_call", record)
    before = _samples()
    task = asyncio.create_task(cm.do_manual_compact("m", provider, list))
    await recording.wait()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task

    assert cm.get_context_window()[0].content == "hello"
    assert (
        _delta(
            before,
            'wing_compaction_generation_total{mode="manual",outcome="generated"}',
        )
        == 1
    )
    assert (
        _delta(
            before,
            'wing_compaction_generation_total{mode="manual",outcome="cancelled"}',
        )
        == 0
    )
    assert (
        _delta(before, 'wing_compactions_total{mode="manual",outcome="cancelled"}') == 1
    )


@pytest.mark.asyncio
async def test_early_compaction_without_a_cut_does_not_start(tmp_path):
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="x" * 4000))
    provider = MagicMock(spec=ModelProvider)
    before = _samples()
    await cm.get_messages_for_llm("m", provider, list)
    assert cm._pending_compact_task is None
    provider.generate.assert_not_called()
    assert _delta(before, 'wing_compaction_started_total{mode="auto"}') == 0


def test_stale_pending_compaction_only_disposes_once(tmp_path):
    cm = make_cm(tmp_path, compactor=Compactor(200, 50))
    cm.add_message(Message(role="user", content="hello"))
    cm._pending_compact_result = PendingCompact(
        "[Compact] summary", "stale-start", "stale-end"
    )
    before = _samples()
    for _ in range(2):
        assert not cm.append_with_pending_compact(
            Message(role="user", content="next"), list
        )
    assert cm._pending_compact_result is None
    assert cm.get_context_window()[0].content == "hello"
    assert _delta(before, 'wing_compaction_started_total{mode="auto"}') == 0
    assert (
        _delta(before, 'wing_compactions_total{mode="auto",outcome="discarded"}') == 1
    )


@pytest.mark.asyncio
async def test_wake_metrics_count_held_events_and_delivery_attempts(tmp_path: Path):
    ports = MagicMock(spec=WakePorts)
    ports.session_exists.return_value = True
    ports.session_will_run_again.return_value = True
    ports.is_archived.return_value = False
    db = Database(tmp_path / "wing.db")
    try:
        wake = WakeService(ports, database=db, clock=lambda: 1000)
        wake.create(
            kind="session", target_session_id="parent", source_session_id="child"
        )
        wake.create(
            kind="session", target_session_id="other", source_session_id="child"
        )
        timer = wake.create(
            kind="timer", target_session_id="parent", spec="in:1s", prompt="wake up"
        ).trigger
        event = TurnResultEvent(
            subtype="success", num_turns=1, duration_ms=1, result="done"
        )
        before = _samples()
        await wake._dispatch("done", "child", event)
        ports.deliver.assert_not_awaited()
        assert _delta(before, "wing_wake_held_total") == 1
        assert (
            _delta(
                before, 'wing_wake_deliveries_total{kind="session",outcome="delivered"}'
            )
            == 0
        )

        ports.session_will_run_again.side_effect = RuntimeError(
            "cannot judge quiescence"
        )
        await wake._dispatch("done", "child", event)
        assert ports.deliver.await_count == 2
        assert (
            _delta(
                before, 'wing_wake_deliveries_total{kind="session",outcome="delivered"}'
            )
            == 2
        )
        assert (
            _delta(before, 'wing_errors_total{component="wake",kind="dispatch_failed"}')
            == 0
        )
        ports.deliver.side_effect = RuntimeError("delivery failed")
        await wake.fire_timer(timer, 2000)
        assert (
            _delta(before, 'wing_wake_deliveries_total{kind="timer",outcome="failed"}')
            == 1
        )
    finally:
        db.close()


def test_wake_cycle_guard_rejections_are_counted(tmp_path: Path):
    """防环拒绝是预期结局但必须可聚合：已知风险（ask 边累积）要能被趋势化观察。"""
    ports = MagicMock(spec=WakePorts)
    ports.session_exists.return_value = True
    ports.is_archived.return_value = False
    db = Database(tmp_path / "wing.db")
    try:
        wake = WakeService(ports, database=db, clock=lambda: 1000)
        wake.create(
            kind="session", target_session_id="parent", source_session_id="child"
        )
        before = _samples()
        with pytest.raises(WakeCycleError):
            wake.create(
                kind="session",
                target_session_id="child",
                source_session_id="parent",
                cycle_guard=True,
            )
        assert _delta(before, "wing_wake_cycles_rejected_total") == 1
        # 显式创建不做防环：照建，不计数。
        wake.create(
            kind="session", target_session_id="child", source_session_id="parent"
        )
        assert _delta(before, "wing_wake_cycles_rejected_total") == 1
    finally:
        db.close()


@pytest.mark.asyncio
async def test_wake_scheduler_counts_failed_dispatch_and_continues():
    source = MagicMock(spec=TriggerSource)
    triggers = [MagicMock(id=1), MagicMock(id=2)]
    source.due_timers.return_value = triggers
    source.fire_timer.side_effect = [RuntimeError("failed timer"), None]
    scheduler = WakeScheduler(source, clock=lambda: 1000)
    before = _samples()
    assert await scheduler.fire_due() == 2
    assert source.fire_timer.await_count == 2
    assert (
        _delta(before, 'wing_errors_total{component="wake",kind="dispatch_failed"}')
        == 1
    )


def test_store_metrics_use_committed_utf8_bytes(tmp_path: Path, monkeypatch):
    log = FileSessionStore(tmp_path).open_log("sample")
    records = [{"content": "中🙂"}, {"content": "hello"}]
    before = _samples()
    log.append([])
    log.append(records)
    written = (tmp_path / "sample" / "history.jsonl").read_bytes()
    assert _delta(before, "wing_store_written_bytes_total") == len(written)
    assert _delta(before, "wing_store_append_seconds_count") == 1

    def fsync_failed(_fd: int) -> None:
        raise OSError("cannot sync")

    monkeypatch.setattr("wing.store.file.os.fsync", fsync_failed)
    with pytest.raises(HistoryWriteUncertain):
        log.append(records)
    assert _delta(before, "wing_store_written_bytes_total") == len(written)
    assert (
        _delta(before, 'wing_errors_total{component="store",kind="write_uncertain"}')
        == 1
    )

    (tmp_path / "sample" / "bad.json").write_text("{", encoding="utf-8")
    assert log.read_aux("bad") is None
    assert (
        _delta(before, 'wing_errors_total{component="store",kind="aux_corrupt"}') == 1
    )
    log.seal()
    log.append(records)
    log.write_aux("bad", {})
    assert (
        _delta(before, 'wing_errors_total{component="store",kind="sealed_drop"}') == 2
    )
    assert _delta(before, "wing_store_append_seconds_count") == 1


def test_corrupt_archived_history_counts_archive_corrupt(tmp_path: Path):
    """坏 ``.gz`` 不静默：归档读口记 archive_corrupt，条目降级为无标题（不打挂列表）。"""
    import gzip

    store = FileSessionStore(tmp_path)
    bad = tmp_path / ".archive" / "bad"
    bad.mkdir(parents=True)
    (bad / "history.jsonl.gz").write_bytes(
        gzip.compress(b'{"role": "user", "content": "hi"}\n')[:12]
    )
    good = tmp_path / ".archive" / "good"
    good.mkdir(parents=True)
    (good / "history.jsonl.gz").write_bytes(
        gzip.compress(b'{"role": "user", "content": "ok"}\n')
    )

    before = _samples()
    entries = {entry.id: entry.name for entry in store.list_archived()}

    assert entries == {"bad": None, "good": "ok"}
    assert (
        _delta(before, 'wing_errors_total{component="store",kind="archive_corrupt"}')
        == 1
    )


def test_db_failures_and_wake_write_loss(tmp_path: Path, monkeypatch):
    before = _samples()
    db = Database(tmp_path / "wing.db")
    try:
        assert db.ready
        assert not db.execute("invalid SQL")
        with closing(sqlite3.connect(db.path)) as blocker:
            blocker.execute("BEGIN IMMEDIATE")
            with db.transaction(busy_timeout_ms=1) as handle:
                assert not handle.live
            assert not handle.committed
        assert _delta(before, 'wing_errors_total{component="db",kind="busy"}') == 1

        assert db.execute("PRAGMA foreign_keys = ON")
        assert db.execute("CREATE TABLE parent (id INTEGER PRIMARY KEY)")
        assert db.execute(
            "CREATE TABLE child (pid INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED)"
        )
        with db.transaction() as handle:
            assert handle.live
            assert db.execute("INSERT INTO child VALUES (1)")
        assert not handle.committed
        assert not db.query("SELECT * FROM child")
        assert (
            _delta(before, 'wing_errors_total{component="db",kind="write_failed"}') == 2
        )

        wake = WakeService(MagicMock(spec=WakePorts), database=db)
        trigger = wake.create(
            kind="timer", target_session_id="parent", spec="in:1s", prompt="wake up"
        ).trigger
        monkeypatch.setattr(db, "execute", lambda *_args: False)
        with pytest.raises(WakeWriteLost):
            wake._store.cancel(trigger.id)
        assert (
            _delta(before, 'wing_errors_total{component="wake",kind="write_lost"}') == 1
        )
    finally:
        db.close()
    assert not Database(tmp_path).ready
    assert _delta(before, 'wing_errors_total{component="db",kind="degraded"}') == 1


@pytest.mark.asyncio
async def test_background_job_latest_duration_and_success(monkeypatch):
    clock = 0.0
    succeeded = True

    async def callback() -> None:
        if not succeeded:
            raise RuntimeError("failed")

    scheduler = BackgroundScheduler(clock=lambda: clock)
    scheduler.add_job(
        PeriodicJob("test-periodic-job", 10, callback, initial_delay_seconds=0)
    )
    monkeypatch.setattr(
        "wing.background.scheduler.time",
        MagicMock(
            time=lambda: 1700000000, perf_counter=MagicMock(side_effect=[1, 2, 3, 5])
        ),
    )
    before = _samples()
    await scheduler._run_due_jobs()
    success = (
        'wing_background_job_last_success_timestamp_seconds{job="test-periodic-job"}'
    )
    duration = 'wing_background_job_duration_seconds{job="test-periodic-job"}'
    assert _samples()[success] == 1700000000
    assert _samples()[duration] == 1
    succeeded = False
    clock = 10
    await scheduler._run_due_jobs()
    assert _samples()[success] == 1700000000
    assert _samples()[duration] == 2
    assert (
        _delta(before, 'wing_background_job_failures_total{job="test-periodic-job"}')
        == 1
    )


def test_event_bus_metrics_preserve_routing_and_subscriber_isolation():
    before = _samples()
    received = []

    def broken(_event: WingEvent) -> None:
        raise RuntimeError("subscriber failure")

    event_bus.subscribe(broken)
    event_bus.subscribe(received.append)
    event_bus.route_attach("test-client", "test-session")
    with session_context("test-session"):
        event_bus.emit(
            NoticeEvent(message="hello", target=EventTarget(scope="session"))
        )
    event_bus.emit(WingEvent(type="unregistered-event"))

    assert len(received) == 2
    assert received[0].target == EventTarget(scope="client", client_ids=["test-client"])
    assert _delta(before, 'wing_event_bus_events_total{type="notice"}') == 1
    assert _delta(before, 'wing_event_bus_events_total{type="other"}') == 1
    assert 'wing_event_bus_events_total{type="unregistered-event"}' not in _samples()
    assert _delta(before, "wing_event_bus_fanout_seconds_count") == 2
    assert _delta(before, "wing_event_bus_subscriber_errors_total") == 2
    assert _delta(before, "wing_event_bus_subscribers") == 2
    event_bus.unsubscribe(broken)
    assert _delta(before, "wing_event_bus_subscribers") == 1


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("reason", "detail"),
    [
        ("backlog_exceeded", "event backlog exceeds byte limit"),
        ("send_failed", "send failed: private error text"),
        ("write_timeout", "write timeout after 60s"),
    ],
)
async def test_ws_recycling_counts_once_with_bounded_reason(
    tmp_path: Path, monkeypatch, reason, detail
):
    with gateway_server(tmp_path, monkeypatch) as server:
        ws = MagicMock(send_text=AsyncMock(), close=AsyncMock())
        server.clients["slow"] = ws
        server.ws_to_clients[ws] = "slow"
        server.remote_tools.attach("slow", ws)
        in_flight = asyncio.create_task(
            server.remote_tools._dispatch("slow", "tool", {})
        )
        await wait_until_async(lambda: ws.send_text.await_count == 1)
        before = _samples()
        if reason == "backlog_exceeded":
            monkeypatch.setattr("wing.gateway.server.MAX_PENDING_EVENT_BYTES", 0)
            assert not server._schedule_send(ws, [Frame("a", 1)], "notice")
            await wait_until_async(lambda: ws.close.await_count == 1)
        else:
            ws.send_text.side_effect = (
                TimeoutError()
                if reason == "write_timeout"
                else RuntimeError("private error text")
            )
            assert not await server._send_text(ws, Frame("a", 1))
        with pytest.raises(ToolError) as error:
            await asyncio.wait_for(in_flight, timeout=3)
        assert str(error.value) == f"remote tool call aborted: {detail}"
        await server._recycle_client(ws, reason=reason, detail=detail)
        assert (
            _delta(before, f'wing_ws_clients_recycled_total{{reason="{reason}"}}') == 1
        )
        assert _delta(before, "wing_ws_outbound_frames_total") == 0
        assert ws.close.await_count == 1


@pytest.mark.asyncio
async def test_ws_chunked_delivery_counts_encoded_wire_bytes(
    tmp_path: Path, monkeypatch
):
    with gateway_server(tmp_path, monkeypatch) as server:
        ws = MagicMock(send_text=AsyncMock(), close=AsyncMock())
        server.clients["sink"] = ws
        server.ws_to_clients[ws] = "sink"
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", 150)
        before = _samples()
        payload = json.dumps({"text": "中🙂" * 100}, ensure_ascii=False)
        assert server._send_session_list_frame(ws, "session_list_snapshot", payload)
        await wait_until_async(lambda: server._event_senders[ws].pending_bytes == 0)
        sent = [call.args[0] for call in ws.send_text.await_args_list]
        assert len(sent) > 1
        assert _delta(before, "wing_ws_events_chunked_total") == 1
        assert _delta(before, "wing_ws_outbound_frames_total") == len(sent)
        assert _delta(before, "wing_ws_outbound_bytes_total") == sum(
            len(text.encode()) for text in sent
        )
        assert _delta(before, "wing_ws_delivery_seconds_count") == 1

        monkeypatch.setattr("wing.gateway.server.HARD_LIMIT_BYTES", 4)
        assert server._schedule_send(
            ws, [Frame("too long", 8), Frame("中", 3)], "notice"
        )
        await wait_until_async(lambda: server._event_senders[ws].pending_bytes == 0)
        assert ws.send_text.await_args.args == ("中",)
        assert _delta(before, "wing_ws_delivery_seconds_count") == 1
        assert (
            _delta(before, 'wing_errors_total{component="ws",kind="frame_oversized"}')
            == 1
        )


@pytest.mark.asyncio
async def test_ws_broadcast_counts_one_chunked_event_for_two_subscribers(
    tmp_path: Path, monkeypatch
):
    with gateway_server(tmp_path, monkeypatch) as server:
        sockets = [MagicMock(send_text=AsyncMock()) for _ in range(2)]
        for i, ws in enumerate(sockets):
            client_id = f"client-{i}"
            server.clients[client_id] = ws
            server.ws_to_clients[ws] = client_id
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", 150)
        before = _samples()
        server._on_event(
            NoticeEvent(message="a" * 800, target=EventTarget(scope="global"))
        )
        await wait_until_async(
            lambda: all(server._event_senders[ws].pending_bytes == 0 for ws in sockets)
        )
        first, second = (ws.send_text.await_args_list for ws in sockets)
        assert first == second and len(first) > 1
        assert _delta(before, "wing_ws_events_chunked_total") == 1
        assert _delta(before, "wing_ws_outbound_frames_total") == 2 * len(first)
        assert _delta(before, "wing_ws_delivery_seconds_count") == 2


def test_ws_invalid_frames_and_media_uploads(tmp_path: Path, monkeypatch):
    with (
        gateway_server(tmp_path, monkeypatch) as server,
        TestClient(server._app) as client,
    ):
        created = client.post("/api/session/create", json={})
        assert created.status_code == 200
        sid = created.json()["session_id"]
        before = _samples()
        with client.websocket_connect("/ws") as ws:
            ws.receive_json()
            ws.send_text("{")
            ws.send_json({})
            assert ws.receive_json()["type"] == "error"
        assert (
            _delta(before, 'wing_errors_total{component="ws",kind="invalid_frame"}')
            == 2
        )
        url = f"/api/session/media?session_id={sid}"
        data = png_bytes()
        assert client.post(url, content=data).status_code == 200
        assert client.post(url, content=b"bad image").status_code == 400
        assert _delta(before, "wing_media_uploads_total") == 1
        assert _delta(before, "wing_media_upload_bytes_total") == len(data)


@pytest.mark.asyncio
async def test_remote_tool_errors_and_host_count():
    manager = RemoteToolManager(timeout=5.0)
    before = _samples()
    assert manager.host_count == 0
    with pytest.raises(ToolError, match="unavailable"):
        await manager._dispatch("host", "tool", {})
    socket = MagicMock(send_text=AsyncMock(side_effect=OSError("send failed")))
    manager.attach("host", socket, receives_events=False)
    assert manager.host_count == 1
    with pytest.raises(ToolError, match="failed to dispatch"):
        await manager._dispatch("host", "tool", {})
    socket.send_text.side_effect = None
    manager._timeout = 0
    with pytest.raises(ToolError, match="timed out"):
        await manager._dispatch("host", "tool", {})
    manager.fail_client("host", "disconnected")
    assert manager.host_count == 0
    for kind in ("remote_unavailable", "remote_send_failed", "remote_timeout"):
        assert (
            _delta(before, f'wing_errors_total{{component="tool",kind="{kind}"}}') == 1
        )
