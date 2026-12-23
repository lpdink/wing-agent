"""List subscriptions share the gateway sender and retain their connection generation."""

import asyncio
import json
import threading
from pathlib import Path
from unittest.mock import Mock

from fastapi.testclient import TestClient
import pytest
from starlette.websockets import WebSocket

from wing.config import ApiKeyEntry, AuthConfig, Config
from wing.config.boot import BootResult
from wing.event import SessionInfo
from wing.gateway import session_list
from wing.gateway.server import GatewayServer

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")
BASE = "/api/session/list"


def test_session_list_http_contract(
    _isolate_config: Config, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    config = _isolate_config
    config.gateway.auth = AuthConfig(
        enabled=True,
        keys=[ApiKeyEntry(key="admin"), ApiKeyEntry(key="tool", role="tool_runtime")],
    )
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    server = GatewayServer(
        boot=BootResult(True, config, [], None, tmp_path / "config.yaml", None)
    )
    admin = {"Authorization": "Bearer admin"}
    tool = {"Authorization": "Bearer tool"}
    with TestClient(server._app, headers=admin) as client:
        with client.websocket_connect("/ws", headers=admin) as ws:
            hello = ws.receive_json()
            headers = {"X-Client-Id": hello["client_id"]}
            assert hello["session_list_watch"] == 1
            token = hello["session_list_token"]
            with client.websocket_connect("/ws", headers=admin) as second:
                wrong = second.receive_json()["session_list_token"]
                rejected = client.post(
                    f"{BASE}/unsubscribe",
                    json={"generation": 2**53 - 1, "token": wrong},
                    headers=headers,
                )
                assert rejected.status_code == 403
            with monkeypatch.context() as fault:
                fault.setattr(
                    server.runtime, "list_sessions", Mock(side_effect=OSError("I/O"))
                )
                assert client.get(BASE).status_code == 503
                assert (
                    client.post(
                        f"{BASE}/subscribe",
                        json={"generation": 1, "token": token},
                        headers=headers,
                    ).status_code
                    == 503
                )
                assert not server.session_list._scans
            result = client.post(
                f"{BASE}/subscribe",
                json={"generation": 1, "token": token},
                headers=headers,
            )
            assert result.json() == {"generation": 1, "seq": 0, "sessions": []}
            assert (
                client.post(
                    f"{BASE}/subscribe",
                    json={"generation": 1, "token": token},
                    headers=headers,
                ).status_code
                == 409
            )
            assert (
                client.post(
                    f"{BASE}/unsubscribe",
                    json={"generation": 2, "token": token},
                    headers=headers,
                ).status_code
                == 200
            )
            assert (
                client.post(
                    f"{BASE}/subscribe",
                    json={"generation": 2, "token": token},
                    headers=headers,
                ).status_code
                == 409
            )
        assert (
            client.post(
                f"{BASE}/subscribe",
                json={"generation": 3, "token": token},
                headers=headers,
            ).status_code
            == 400
        )
        with client.websocket_connect("/ws?client_id=tools", headers=tool) as ws:
            hello = ws.receive_json()
            assert "session_list_watch" not in hello
            assert "session_list_token" not in hello
            assert (
                client.post(
                    f"{BASE}/subscribe",
                    json={"generation": 1, "token": token},
                    headers={"X-Client-Id": "tools"},
                ).status_code
                == 400
            )
            assert (
                client.post(
                    f"{BASE}/subscribe",
                    json={"generation": 1, "token": token},
                    headers={**tool, "X-Client-Id": "tools"},
                ).status_code
                == 403
            )


@pytest.mark.asyncio
async def test_session_list_projects_dirty_ids_once_per_batch(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(session_list, "_COALESCE_SECONDS", 0)
    row = SessionInfo(id="one", status="working")
    peer = SessionInfo(id="two", status="waiting")
    read = Mock(side_effect=[row, peer, None, OSError("failed read")])
    sent: asyncio.Queue = asyncio.Queue()
    watch = session_list.SessionListWatch(
        read,
        lambda ws, kind, payload: (
            sent.put_nowait((ws, kind, json.loads(payload))) or True
        ),
    )
    a, b = Mock(spec=WebSocket), Mock(spec=WebSocket)
    watch.attach(a)
    watch.attach(b)
    watch.changed("unknown")
    read.assert_not_called()
    await watch.subscribe(a, 1, lambda: [row])
    await watch.subscribe(b, 4, list)
    watch.changed("one")
    watch.changed("one")
    watch.changed("two")
    watch.archive_changed()
    first = [await asyncio.wait_for(sent.get(), 1) for _ in range(2)]
    assert read.call_count == 2
    assert {frame[2]["generation"] for frame in first} == {1, 4}
    assert all(
        [r["id"] for r in frame[2]["upsert"]] == ["one", "two"] for frame in first
    )
    assert all(frame[2]["archive_changed"] and frame[2]["seq"] == 1 for frame in first)

    watch.changed("two")
    watch.detach(a)
    client, kind, payload = await asyncio.wait_for(sent.get(), 1)
    assert client is b and kind == "session_list_changed"
    assert payload["remove"] == ["two"] and payload["seq"] == 2
    watch.changed("one")
    client, kind, payload = await asyncio.wait_for(sent.get(), 1)
    assert client is b and kind == "session_list_reset"
    assert payload["seq"] == 3


@pytest.mark.asyncio
async def test_session_list_splits_large_batches_and_resets_for_an_oversized_row(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(session_list, "SOFT_LIMIT_BYTES", 700)
    monkeypatch.setattr(session_list, "_COALESCE_SECONDS", 0)
    read = Mock(
        side_effect=[
            SessionInfo(id="one", name="a" * 180),
            SessionInfo(id="two", name="b" * 180),
            SessionInfo(id="one", name="c" * 800),
        ]
    )
    sent: asyncio.Queue = asyncio.Queue()
    watch = session_list.SessionListWatch(
        read, lambda _ws, _kind, payload: sent.put_nowait(json.loads(payload)) or True
    )
    ws = Mock(spec=WebSocket)
    watch.attach(ws)
    await watch.subscribe(ws, 1, list)
    watch.changed("one")
    watch.changed("two")
    for seq, sid in [(1, "one"), (2, "two")]:
        payload = await asyncio.wait_for(sent.get(), 1)
        assert payload["seq"] == seq and [r["id"] for r in payload["upsert"]] == [sid]
    watch.changed("one")
    assert await asyncio.wait_for(sent.get(), 1) == {
        "type": "session_list_reset",
        "generation": 1,
        "seq": 3,
    }


@pytest.mark.asyncio
async def test_runtime_projects_live_and_cold_rows_and_defers_archive_notification(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from wing.runtime import WingRuntime

    observer = Mock()
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    runtime = WingRuntime(list_observer=observer)
    first = runtime.create_session(tags=["test"])
    first.set_title("visible")
    sid = first.session_id

    def listed() -> SessionInfo:
        row = runtime.read_list_session(sid)
        assert row is not None
        return row

    assert observer.changed.call_args.args == (sid,)
    first.agent._set_working(True)
    assert listed().status == "working"
    first.agent.sink.turn_result(subtype="success", num_turns=1, duration_ms=1)
    first.agent._set_working(False)
    row = listed()
    assert row == runtime.list_sessions()[0]
    assert row.last_turn_end and row.last_turn_subtype == "success"

    assert runtime.release_session(sid)[0]
    assert listed().status == "inactive"
    resumed = runtime.resume_session(sid)
    assert listed().status == "idle"
    assert runtime.release_session(sid)[0]
    runtime.set_session_tags(sid, add=["pin"])
    assert listed().tags == ["test", "pin"]
    with runtime.sm._batch_archive_notifications():
        assert runtime.archive_session(sid)[0]
        assert runtime.read_list_session(sid) is None
        observer.archive_changed.assert_not_called()
    observer.archive_changed.assert_called_once()
    assert runtime.unarchive_session(sid)[0]
    assert listed().last_turn_end == row.last_turn_end
    assert observer.archive_changed.call_count == 2
    runtime.sm.reload_templates()
    observer.reset.assert_called_once()
    await runtime.sm.wait_teardowns()
    assert resumed.store.exists(sid)


@pytest.mark.asyncio
async def test_list_snapshot_and_delta_choose_the_same_store_for_duplicate_ids(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from wing.runtime import WingRuntime
    from wing.store import SessionMetadata

    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    runtime = WingRuntime()
    file_store = runtime.sm._stores["file"]
    memory_store = runtime.sm._stores["memory"]
    live = runtime.create_session(backend="memory", session_id="present", tags=["live"])
    live.set_title("live memory")
    file_store.save_metadata(
        "present", SessionMetadata(session_name="duplicate file", tags=["file"])
    )
    file_store.save_metadata(
        "cold", SessionMetadata(session_name="cold file", tags=["file"])
    )
    memory_store.save_metadata(
        "cold", SessionMetadata(session_name="duplicate memory", tags=["memory"])
    )
    rows = runtime.list_sessions()
    assert [row.name for row in rows] == ["live memory", "cold file"]
    assert all(runtime.read_list_session(row.id) == row for row in rows)
    await live.aclose()


@pytest.mark.asyncio
async def test_list_watch_continues_in_order_after_a_projection_batch(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(session_list, "_COALESCE_SECONDS", 0)
    sent: asyncio.Queue = asyncio.Queue()
    watch = session_list.SessionListWatch(
        lambda sid: SessionInfo(id=sid),
        lambda _ws, _kind, payload: sent.put_nowait(json.loads(payload)) or True,
    )
    ws = Mock(spec=WebSocket)
    watch.attach(ws)
    await watch.subscribe(ws, 1, list)
    ids = [f"session-{i}" for i in range(session_list._ROWS_PER_BATCH + 1)]
    for sid in ids:
        watch.changed(sid)
    first = await asyncio.wait_for(sent.get(), 1)
    second = await asyncio.wait_for(sent.get(), 1)
    assert (first["seq"], second["seq"]) == (1, 2)
    assert [row["id"] for row in first["upsert"] + second["upsert"]] == ids
    assert len(second["upsert"]) == 1
    assert "archive_changed" not in first and "archive_changed" not in second


@pytest.mark.asyncio
async def test_list_watch_cancels_queued_changes_and_resets_after_rejected_send(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(session_list, "_COALESCE_SECONDS", 0)
    sent: asyncio.Queue = asyncio.Queue()
    read = Mock(side_effect=lambda sid: SessionInfo(id=sid))

    def send(_ws: WebSocket, kind: str, payload: str) -> bool:
        sent.put_nowait(json.loads(payload))
        return kind == "session_list_reset"

    watch = session_list.SessionListWatch(read, send)
    ws = Mock(spec=WebSocket)
    watch.attach(ws)
    await watch.subscribe(ws, 1, list)
    watch.changed("old")
    watch.archive_changed()
    watch.unsubscribe(ws, 1)
    await watch.subscribe(ws, 2, list)
    watch.changed("new")
    failed = await asyncio.wait_for(sent.get(), 1)
    reset = await asyncio.wait_for(sent.get(), 1)
    read.assert_called_once_with("new")
    assert "archive_changed" not in failed
    assert (failed["generation"], failed["seq"]) == (2, 1)
    assert reset == {"type": "session_list_reset", "generation": 2, "seq": 1}


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "action", ["change", "unsubscribe", "detach", "reset", "replace"]
)
async def test_list_scan_keeps_loop_responsive_and_rechecks_subscription(
    action: str,
) -> None:
    loop = asyncio.get_running_loop()
    started = asyncio.Event()
    release = threading.Event()
    sent: asyncio.Queue = asyncio.Queue()
    watch = session_list.SessionListWatch(
        lambda sid: None if sid == "old" else SessionInfo(id=sid),
        lambda _ws, _kind, payload: sent.put_nowait(json.loads(payload)) or True,
    )
    ws = Mock(spec=WebSocket)
    watch.attach(ws)

    def scan() -> list[SessionInfo]:
        loop.call_soon_threadsafe(started.set)
        assert release.wait(5)
        return [SessionInfo(id="old")]

    peer = Mock(spec=WebSocket)
    watch.attach(peer)
    await watch.subscribe(peer, 3, list)
    task = asyncio.create_task(watch.subscribe(ws, 1, scan))
    try:
        await asyncio.wait_for(started.wait(), 2)
        watch.changed("old")
        watch.changed("new")
        watch.archive_changed()
        first = await asyncio.wait_for(sent.get(), 1)
        assert first["generation"] == 3 and first["archive_changed"]
        if action == "unsubscribe":
            watch.unsubscribe(ws, 1)
        elif action == "detach":
            watch.detach(ws)
        elif action == "reset":
            watch.reset()
        elif action == "replace":
            await watch.subscribe(ws, 2, list)
    finally:
        release.set()
    if action == "change":
        assert (await task).seq == 0
        frame = await asyncio.wait_for(sent.get(), 1)
        assert frame["generation"] == 1 and sent.empty()
        assert frame["seq"] == 1 and frame["archive_changed"]
        assert frame["remove"] == ["old"]
        assert [row["id"] for row in frame["upsert"]] == ["new"]
    else:
        with pytest.raises(ValueError, match="invalidated"):
            await task
        assert (ws in watch._active) == (action == "replace")
    assert not watch._scans


@pytest.mark.asyncio
async def test_queued_scan_skips_disk_after_detach(monkeypatch):
    ready, resume = asyncio.Event(), asyncio.Event()

    async def deferred(func):
        ready.set()
        await resume.wait()
        return func()

    monkeypatch.setattr(asyncio, "to_thread", deferred)
    read = Mock(return_value=[])
    watch = session_list.SessionListWatch(Mock(), Mock())
    ws = Mock(spec=WebSocket)
    watch.attach(ws)
    task = asyncio.create_task(watch.subscribe(ws, 1, read))
    await ready.wait()
    watch.detach(ws)
    resume.set()
    with pytest.raises(ValueError, match="invalidated"):
        await task
    read.assert_not_called()


def test_list_metadata_stat_failure_is_not_a_removal(tmp_path, monkeypatch):
    from wing.store import FileSessionStore, SessionMetadata

    store = FileSessionStore(tmp_path)
    store.save_metadata("live", SessionMetadata(session_name="live"))
    stat = Path.stat

    def failing_stat(path, **kwargs):
        if path.name == "metadata.json":
            raise OSError("injected I/O failure")
        return stat(path, **kwargs)

    with monkeypatch.context() as fault:
        fault.setattr(Path, "stat", failing_stat)
        with pytest.raises(OSError, match="injected"):
            store.read_summary("live")
    assert store.read_summary("live") is not None


@pytest.mark.asyncio
async def test_unreadable_history_resets_live_subscribers_without_removing_rows(
    tmp_path, monkeypatch
):
    from wing.store import FileSessionStore

    store = FileSessionStore(tmp_path)
    (tmp_path / "cold").mkdir()
    (tmp_path / "cold" / "history.jsonl").write_text(
        '{"role":"user","content":"title"}\n'
    )

    def read(sid):
        summary = store.read_summary(sid)
        return SessionInfo(id=sid, name=summary.first_user_message) if summary else None

    sent = asyncio.Queue()
    watch = session_list.SessionListWatch(
        read, lambda ws, kind, payload: sent.put_nowait((ws, kind)) or True
    )
    peers = [Mock(spec=WebSocket), Mock(spec=WebSocket)]
    for ws in peers:
        watch.attach(ws)
        await watch.subscribe(ws, 1, lambda: [read("cold")])
    stat = Path.stat

    def deny(path, **kwargs):
        if path.name == "history.jsonl":
            raise PermissionError("locked history")
        return stat(path, **kwargs)

    with monkeypatch.context() as fault:
        fault.setattr(Path, "stat", deny)
        with pytest.raises(PermissionError):
            await watch.subscribe(peers[0], 2, lambda: [read("cold")])
        assert not watch._scans and len(watch._active) == 2
        watch.changed("cold")
        frames = [await asyncio.wait_for(sent.get(), 1) for _ in peers]
        assert set(frames) == {(ws, "session_list_reset") for ws in peers}
        assert sent.empty()
    for ws in peers:
        snapshot = await watch.subscribe(ws, 3, lambda: [read("cold")])
        assert snapshot.sessions[0].name == "title"
