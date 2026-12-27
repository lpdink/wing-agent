"""Live receipts and subsequent model context when history cannot be appended."""

import asyncio
import signal
from collections.abc import Generator
from contextlib import contextmanager

import pytest
from _compact_metrics import (
    assert_compaction_delta,
    compaction_metrics,
    register_compaction_script,
)
from _session_helpers import midjoin_snapshot
from aiohttp.web import Request

from wing_probe import (
    PENDING_KEY,
    DriverHttp,
    DriverHttpError,
    Probe,
    Session,
    Turn,
    Usage,
)

MODEL = "probe/session-settlement"
pytestmark = pytest.mark.asyncio


@contextmanager
def _block_history(session: Session) -> Generator[None, None, None]:
    history = session.session_dir / "history.jsonl"
    saved = history.rename(history.with_suffix(".saved"))
    history.mkdir()
    try:
        yield
    finally:
        history.rmdir()
        saved.rename(history)


@contextmanager
def _hold_summary(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> Generator[asyncio.Event, None, None]:
    reached, release = asyncio.Event(), asyncio.Event()

    # Only the non-streaming summary has a delay in these scripts.
    async def wait_for_release(request: Request, seconds: float) -> None:
        reached.set()
        await asyncio.wait_for(release.wait(), 20)

    monkeypatch.setattr(probe.provider, "_wait_delay", wait_for_release)
    try:
        yield reached
    finally:
        release.set()


@pytest.mark.probe_env(models=[MODEL])
async def test_interrupt_reports_dropped_input_despite_history_failure(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="never finished"),
        Turn.of(text="side"),
        Turn.of(text="recovered"),
    )
    session = await probe.session(model=MODEL)

    async def ask_aside() -> None:
        with pytest.raises(DriverHttpError) as failure:
            await session.aside("question", request_id="side")
        assert failure.value.status == 409

    with probe.provider.hold_first_content(MODEL) as main:
        await session.send("original")
        await asyncio.wait_for(main.wait(), 10)
        queued = await session.send("obsolete")
        await session.watch.expect(
            "user_message_queued", where={"origin_request_id": queued}
        )
        with probe.provider.hold_first_content(MODEL) as side:
            async with asyncio.TaskGroup() as group:
                group.create_task(ask_aside())
                await asyncio.wait_for(side.wait(), 10)
                with _block_history(session):
                    assert (await session.interrupt())["ok"]

    # The two cancellations can finish in either order.
    kinds = ["interrupted", "aside_failed"]
    await session.watch.expect(kinds)
    await session.watch.expect(kinds)
    (interrupted,) = session.watch.events("interrupted")
    assert interrupted.data["dropped_request_ids"] == [queued]
    (failed,) = session.watch.events("aside_failed")
    assert failed.data["request_id"] == "side"
    assert failed.data["message"] == "interrupted"
    session.watch.assert_never(["turn_result", "done", "aside_done"])
    async with midjoin_snapshot(probe, session.session_id) as snapshot:
        assert snapshot["status"] == "idle"
        assert snapshot["pending_user_messages"] == []
        assert [m["content"] for m in snapshot["messages"]] == ["original"]
        assert not any(e["type"] == "interrupted" for e in snapshot["events"])
    await session.driver.websocket.send_request(
        session.session_id, "retry", request_id=queued
    )
    assert (await session.watch.expect("turn_result")).data["result"] == "recovered"
    assert [m.content for m in probe.last_request(MODEL).context().messages] == [
        "original",
        "retry",
    ]


@pytest.mark.probe_env(models=[MODEL])
async def test_failed_summary_and_queued_input_release_the_batch(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="saved"),
        Turn.of(text="<summary>unwritten</summary>", first_delay=1),
        Turn.of(text="recovered"),
    )
    session = await probe.session(model=MODEL)
    await session.chat("original")
    await session.watch.expect("done")
    metrics = await compaction_metrics(probe)
    before = session.history.records
    start = session.watch.cursor

    async def compact() -> None:
        with pytest.raises(DriverHttpError) as failure:
            await session.compact()
        assert failure.value.status == 500

    with _block_history(session):
        async with asyncio.TaskGroup() as group:
            with _hold_summary(probe, monkeypatch) as reached:
                group.create_task(compact())
                await asyncio.wait_for(reached.wait(), 10)
                ids = [await session.send(text) for text in ("one", "two")]
                await session.watch.expect(
                    "user_message_queued", where={"origin_request_id": ids[-1]}
                )
        dropped = await session.watch.expect("user_messages_dropped")
        assert dropped.data["origin_request_ids"] == ids
        result = await session.watch.expect("turn_result")
        assert result.data["request_id"] == ids[0]
        assert result.data["subtype"] == "error_during_execution"
        assert result.data["is_error"] and result.data["errors"]
        await session.watch.expect("error", where={"request_id": ids[0]})
        await session.watch.expect("done", where={"request_id": ids[0]})
    assert not session.timeline.events(
        ["compact_done", "user_message_committed", "turn_started"], since=start
    )
    assert_compaction_delta(
        metrics,
        await compaction_metrics(probe),
        mode="manual",
        started=1,
        generation="generated",
        output_format="valid",
        disposition="failed",
    )
    assert session.history.records == before
    assert probe.requests.count(MODEL) == 2
    await session.driver.websocket.send_request(
        session.session_id, "retry", request_id=ids[-1]
    )
    assert (await session.watch.expect("turn_result")).data["result"] == "recovered"
    assert [m.content for m in probe.last_request(MODEL).context().messages] == [
        "original",
        "saved",
        "retry",
    ]


@pytest.mark.probe_env(
    models=[MODEL], context_window_tokens=1000, keep_recent_tokens=400
)
async def test_late_summary_cannot_replace_a_retried_rewind(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    register_compaction_script(
        probe,
        monkeypatch,
        MODEL,
        [
            Turn.of(text="first", usage=Usage(300, 5)),
            Turn.of(text="second", usage=Usage(900, 5)),
            Turn.of(text="third", usage=Usage(1200, 5)),
            Turn.of(text="new branch"),
        ],
        Turn.of(text="<summary>stale</summary>", first_delay=1),
    )
    session = await probe.session(model=MODEL)
    await session.chat("alpha")
    await session.chat("beta")
    with _hold_summary(probe, monkeypatch) as reached:
        await session.chat("gamma")
        await session.watch.expect("done")
        await asyncio.wait_for(reached.wait(), 10)
        before = (await session.get())["messages"]
        target = before[2]["uuid"]
        # An unhandled storage error may close the HTTP connection after the 500.
        async with DriverHttp(probe.env.gateway_url) as client:
            with _block_history(session), pytest.raises(DriverHttpError) as failed:
                await client.rewind_session(session.session_id, target)
        assert failed.value.status == 500
        assert (await session.get())["messages"] == before
        assert (await session.rewind(target))["draft"] == "beta"

    # A stale summary may be discarded on arrival or at the next context assembly.
    discarded = ("wing_compactions_total", (("mode", "auto"), ("outcome", "discarded")))
    async with asyncio.timeout(10):
        while not session.history.aux(PENDING_KEY):
            metrics = await compaction_metrics(probe)
            sample = metrics.samples.get(discarded)
            if sample and sample.value:
                break
            await asyncio.sleep(0.05)
    assert (await session.chat("replacement")).data["result"] == "new branch"
    assert [m.content for m in probe.last_request(MODEL).context().messages] == [
        "alpha",
        "first",
        "replacement",
    ]
    assert session.history.aux(PENDING_KEY) is None
    metrics = await compaction_metrics(probe)
    assert metrics.samples[discarded].value == 1


@pytest.mark.probe_env(models=[MODEL])
async def test_close_during_unwritable_partial_turn(probe: Probe) -> None:
    probe.register(
        MODEL, Turn.of(thinking="partial", text="held"), Turn.of(text="after restart")
    )
    session = await probe.session(model=MODEL)
    process = probe.env.process
    assert process is not None
    with probe.provider.hold_first_content(MODEL) as reached:
        await session.send("original")
        await asyncio.wait_for(reached.wait(), 10)
        await session.watch.expect("reasoning")
        queued = await session.send("pending")
        await session.watch.expect(
            "user_message_queued", where={"origin_request_id": queued}
        )
        with _block_history(session):
            await probe.restart_gateway()
    assert process.returncode == -signal.SIGTERM
    resumed = await probe.resume(session.session_id)
    state = (await resumed.watch.expect("sync_session")).data
    assert "--- probe: terminate() ---" not in probe.env.log_tail(max_lines=200)
    assert (await resumed.info())["usage"]["turns"] == 0
    assert state["status"] == "idle" and state["pending_user_messages"] == []
    assert [m["content"] for m in state["messages"]] == ["original"]
    assert (await resumed.chat("continue")).data["result"] == "after restart"
    assert [m.content for m in probe.last_request(MODEL).context().messages] == [
        "original",
        "continue",
    ]
