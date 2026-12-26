import json
from collections import deque

from wing.event import (
    EventTarget,
    SessionHistoryRefreshedEvent,
    SessionInitEvent,
    StreamCursor,
    TextEvent,
    wire_dump,
)
from wing.event_stream import EventStreamRegistry
from wing.chain import TrackedList


def _text(session_id: str, content: str = "x") -> TextEvent:
    return TextEvent(
        session_id=session_id,
        content=content,
        target=EventTarget(scope="session"),
    )


def test_stream_assigns_cursor_and_replays_preencoded_events() -> None:
    stream = EventStreamRegistry(session_event_limit=4, session_byte_limit=10_000)
    event = _text("s-1", "hello")

    stream.observe(event)
    cursor = event.cursor
    assert cursor is not None
    assert cursor.seq == 1
    assert wire_dump(event)["cursor"] == cursor.model_dump(mode="json")

    replay = stream.recovery(
        "s-1",
        StreamCursor(
            epoch=cursor.epoch,
            session_id="s-1",
            generation=0,
            seq=0,
        ),
    )
    assert len(replay.events) == 1
    assert json.loads(replay.events[0].payload) == wire_dump(event)


def test_transport_metadata_does_not_enter_history_records() -> None:
    stream = EventStreamRegistry()
    event = _text("s-1")
    stream.observe(event)

    record = TrackedList._to_record(event)
    assert "cursor" not in record
    assert "baseline_cursor" not in record
    assert "bootstrap_id" not in record
    assert "fallback_reason" not in record


def test_event_count_and_byte_eviction_falls_back_explicitly() -> None:
    stream = EventStreamRegistry(session_event_limit=2, session_byte_limit=1_000)
    events = [_text("s-1", str(index)) for index in range(3)]
    for event in events:
        stream.observe(event)

    assert len(stream._global) <= 2
    first = events[0].cursor
    assert first is not None
    result = stream.recovery(
        "s-1",
        StreamCursor(
            epoch=first.epoch,
            session_id="s-1",
            generation=0,
            seq=0,
        ),
    )
    assert result.fallback_reason == "evicted"


def test_non_session_and_non_replayable_events_are_ignored() -> None:
    stream = EventStreamRegistry()
    stream.observe(TextEvent(content="global"))
    stream.observe(TextEvent(target=EventTarget(scope="session"), content="no id"))
    stream.observe(
        SessionInitEvent(session_id="s-1", target=EventTarget(scope="session"))
    )
    assert not stream._streams["s-1"].entries


def test_recovery_none_high_water_and_empty_window() -> None:
    stream = EventStreamRegistry()
    assert stream.recovery("s-1", None).fallback_reason is None
    event = _text("s-1")
    stream.observe(event)
    assert event.cursor is not None
    assert stream.recovery("s-1", event.cursor).completion_cursor == event.cursor
    stream._streams["s-1"].entries.clear()
    assert (
        stream.recovery(
            "s-1",
            StreamCursor(epoch=stream.epoch, session_id="s-1", generation=0, seq=0),
        ).fallback_reason
        == "evicted"
    )


def test_recovery_detects_a_gap_inside_the_replay_window() -> None:
    stream = EventStreamRegistry()
    events = [_text("s-1", str(index)) for index in range(3)]
    for event in events:
        stream.observe(event)
    entries = stream._streams["s-1"].entries
    stream._streams["s-1"].entries = deque((entries[0], entries[2]))
    assert events[0].cursor is not None
    assert (
        stream.recovery(
            "s-1",
            StreamCursor(epoch=stream.epoch, session_id="s-1", generation=0, seq=0),
        ).fallback_reason
        == "evicted"
    )


def test_invalid_and_high_water_cursors_return_explicit_results() -> None:
    stream = EventStreamRegistry()
    event = _text("s-1")
    stream.observe(event)
    assert event.cursor is not None
    base = StreamCursor(
        epoch=event.cursor.epoch,
        session_id="s-1",
        generation=0,
        seq=0,
    )
    assert (
        stream.recovery(
            "s-1",
            StreamCursor(
                epoch=base.epoch,
                session_id=base.session_id,
                generation=base.generation,
                seq=2,
            ),
        ).fallback_reason
        == "invalid"
    )
    assert stream.recovery("s-1", base).completion_cursor is not None
    assert (
        stream.recovery(
            "s-1",
            StreamCursor(
                epoch=base.epoch,
                session_id="other",
                generation=base.generation,
                seq=base.seq,
            ),
        ).fallback_reason
        == "invalid"
    )


def test_total_byte_budget_evicts_oldest_entry_across_sessions() -> None:
    stream = EventStreamRegistry(
        session_event_limit=10,
        session_byte_limit=10_000,
        total_byte_limit=500,
    )
    first = _text("s-1", "first")
    second = _text("s-2", "second")
    third = _text("s-2", "third")
    for event in (first, second, third):
        stream.observe(event)

    assert first.cursor is not None
    result = stream.recovery(
        "s-1",
        StreamCursor(
            epoch=first.cursor.epoch,
            session_id="s-1",
            generation=0,
            seq=0,
        ),
    )
    assert result.fallback_reason == "evicted"


def test_generation_reset_rejects_old_cursor() -> None:
    stream = EventStreamRegistry(session_event_limit=4, session_byte_limit=10_000)
    event = _text("s-1")
    stream.observe(event)
    old = event.cursor
    assert old is not None

    refresh = SessionHistoryRefreshedEvent(
        session_id="s-1",
        pending_user_messages=[],
        status="idle",
        target=EventTarget(scope="session"),
    )
    stream.observe(refresh)
    assert refresh.baseline_cursor is not None
    assert refresh.baseline_cursor.generation == 1
    assert stream.recovery("s-1", old).fallback_reason == "generation"


def test_epoch_and_session_mismatch_are_invalid_fallbacks() -> None:
    stream = EventStreamRegistry()
    event = _text("s-1")
    stream.observe(event)
    cursor = event.cursor
    assert cursor is not None

    assert (
        stream.recovery(
            "s-1",
            StreamCursor(
                epoch="old",
                session_id="s-1",
                generation=0,
                seq=0,
            ),
        ).fallback_reason
        == "epoch"
    )
    assert (
        stream.recovery(
            "s-1",
            StreamCursor(
                epoch=cursor.epoch,
                session_id="s-2",
                generation=0,
                seq=0,
            ),
        ).fallback_reason
        == "invalid"
    )
