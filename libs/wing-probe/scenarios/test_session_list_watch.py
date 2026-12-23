"""Observe session list updates independently of chat delivery and provider health."""

import asyncio
import json
from dataclasses import replace
from typing import Any

import pytest
from websockets.asyncio.client import ClientConnection, connect

from wing_probe import DriverHttpError, Probe, ToolCall, Turn, ws_url
from wing_probe.driver import DriverHttp

MODEL = "probe/session-list-watch"
BASE = "/api/session/list"
ASK = ToolCall(
    "AskUserQuestion",
    {
        "questions": [
            {
                "id": "color",
                "header": "Color",
                "question": "Which color?",
                "options": [{"label": "red"}],
            }
        ]
    },
)
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


class ListWatch:
    def __init__(self, ws: ClientConnection, http: DriverHttp, hello: dict) -> None:
        assert hello["session_list_watch"] == 1
        self.token = hello["session_list_token"]
        self.ws = ws
        self.http = http
        self.headers = {"X-Client-Id": hello["client_id"]}
        self.generation = 0
        self.seq = 0
        self.rows = {}

    async def post(self, action: str, generation: int) -> Any:
        return await self.http.request(
            "POST",
            f"{BASE}/{action}",
            headers=self.headers,
            body={"generation": generation, "token": self.token},
        )

    async def subscribe(self, generation: int) -> None:
        snapshot = await self.post("subscribe", generation)
        assert snapshot["generation"] == generation and snapshot["seq"] == 0
        self.generation = generation
        self.seq = 0
        self.rows = {row["id"]: row for row in snapshot["sessions"]}

    async def next(self) -> dict:
        frame = json.loads(await asyncio.wait_for(self.ws.recv(), timeout=7))
        assert frame["type"] in {"session_list_changed", "session_list_reset"}, frame
        assert frame["generation"] == self.generation, frame
        self.seq += 1
        assert frame["seq"] == self.seq, frame
        for row in frame.get("upsert", []):
            self.rows[row["id"]] = row
        for sid in frame.get("remove", []):
            self.rows.pop(sid, None)
        return frame

    async def expect_status(self, sid: str, status: str) -> dict:
        async with asyncio.timeout(8):
            while True:
                frame = await self.next()
                for row in frame.get("upsert", []):
                    if row["id"] == sid and row["status"] == status:
                        return row

    async def assert_snapshot_parity(self) -> None:
        response = await self.http.request("GET", BASE)
        actual = sorted(
            self.rows.values(),
            key=lambda row: (row["status"] == "inactive", -row["sort_time"], row["id"]),
        )
        assert [
            {k: v for k, v in row.items() if k != "sort_time"} for row in actual
        ] == response["sessions"]


@pytest.mark.parametrize("backend", ["file", "memory"])
async def test_list_stream_observes_turns_and_store_changes(
    probe: Probe, backend: str
) -> None:
    probe.register(
        MODEL,
        Turn.of(tool_calls=[replace(ASK, id="ask-a"), replace(ASK, id="ask-b")]),
        Turn.of(text="both answers"),
        Turn.of(tool_calls=[replace(ASK, id="ask-c")]),
    )
    session = await probe.session(model=MODEL, backend=backend)
    http = session.driver.http
    sid = session.session_id
    async with connect(ws_url(probe.env.gateway_url), proxy=None) as ws:
        watch = ListWatch(ws, http, json.loads(await ws.recv()))
        await watch.subscribe(1)
        assert sid not in watch.rows

        await session.send("first question")
        await session.watch.expect("ask")
        await session.watch.expect("ask")
        row = await watch.expect_status(sid, "waiting")
        assert row["name"] == "first question"
        await session.answer("ask-a", "red")
        await session.watch.expect("tool_call_result", where={"tool_call_id": "ask-a"})
        await watch.expect_status(sid, "waiting")
        with probe.provider.hold_first_content(MODEL) as reached:
            await session.answer("ask-b", "red")
            await asyncio.wait_for(reached.wait(), timeout=5)
            await watch.expect_status(sid, "working")
        completed = await watch.expect_status(sid, "idle")
        assert (
            completed["last_turn_subtype"] == "success" and completed["last_turn_end"]
        )

        await session.send("interrupt this one")
        await session.watch.expect("ask", where={"tool_call_id": "ask-c"})
        await watch.expect_status(sid, "waiting")
        await session.interrupt()
        interrupted = await watch.expect_status(sid, "idle")
        assert interrupted["last_turn_end"] == completed["last_turn_end"]
        await watch.assert_snapshot_parity()

        if backend == "file":
            await http.unsubscribe(sid, session.driver.websocket.client_id)
            assert (await session.release())["released"]
            cold = await watch.expect_status(sid, "inactive")
            assert cold["last_turn_end"] == completed["last_turn_end"]
            await http.request(
                "POST",
                "/api/session/tag",
                body={"session_id": sid, "add": ["pin"]},
            )
            assert (await watch.expect_status(sid, "inactive"))["tags"] == ["pin"]
            await http.request("POST", "/api/session/archive", body={"session_id": sid})
            archived = await watch.next()
            assert archived["remove"] == [sid] and archived["archive_changed"] is True
            await watch.assert_snapshot_parity()
            await http.request(
                "POST",
                "/api/session/archive",
                body={"session_id": sid, "archived": False},
            )
            assert (await watch.expect_status(sid, "inactive"))["tags"] == ["pin"]
            await watch.assert_snapshot_parity()

        await watch.post("unsubscribe", 3)
        with pytest.raises(DriverHttpError) as rejected:
            await watch.subscribe(2)
        assert rejected.value.status == 409
        await watch.subscribe(4)
        await watch.post("unsubscribe", 2)
        await http.request("POST", "/api/system/reload", body={})
        reset = await watch.next()
        assert reset["type"] == "session_list_reset"
        await watch.subscribe(5)
        await watch.assert_snapshot_parity()


@pytest.mark.probe_env(
    models=[{"name": MODEL, "display_name": "List Watch Model"}],
    provider_extra={"base_url": "http://127.0.0.1:invalid-port/v1"},
)
async def test_list_stream_survives_provider_construction_failure(probe: Probe) -> None:
    """Check list queries, snapshots and deltas after a loaded session fails a turn."""
    driver = probe.driver_required
    http = driver.http
    session = await probe.session(model=MODEL, subscribe=False)
    sid = session.session_id
    await http.request(
        "POST",
        "/api/session/subscribe",
        headers={"X-Client-Id": driver.client_id},
        body={"session_id": sid, "replay": False},
    )
    await session.send("materialize the session")
    turn = await session.watch.expect("turn_result")
    assert turn.data["subtype"] == "error_during_execution", turn.data
    assert any(err.startswith("InvalidURL:") for err in turn.data["errors"])

    async with connect(ws_url(probe.env.gateway_url), proxy=None) as ws:
        watch = ListWatch(ws, http, json.loads(await ws.recv()))
        listing = await http.list_sessions()
        row = next(row for row in listing["sessions"] if row["id"] == sid)
        assert row["status"] == "idle"
        assert row["model_id"] == MODEL
        assert row["model_name"] == MODEL
        assert row["provider_name"] == "probe"
        assert row["model_display_name"] == "List Watch Model"

        await watch.subscribe(1)
        await watch.assert_snapshot_parity()
        await http.request(
            "POST", "/api/session/update", body={"session_id": sid, "title": "renamed"}
        )
        updated = await watch.expect_status(sid, "idle")
        assert updated["name"] == "renamed"
        assert updated["model_display_name"] == row["model_display_name"]
        await watch.assert_snapshot_parity()


async def test_list_subscription_token_belongs_to_one_connection(probe: Probe) -> None:
    url = ws_url(probe.env.gateway_url)
    http = probe.driver_required.http
    async with (
        connect(url, proxy=None) as first,
        connect(url, proxy=None) as second,
        asyncio.timeout(10),
    ):
        watcher = ListWatch(first, http, json.loads(await first.recv()))
        other = ListWatch(second, http, json.loads(await second.recv()))
        assert watcher.token != other.token
        await watcher.subscribe(1)
        with pytest.raises(DriverHttpError) as mismatch:
            await http.request(
                "POST",
                f"{BASE}/unsubscribe",
                headers=watcher.headers,
                body={"generation": 2, "token": other.token},
            )
        assert mismatch.value.status == 403
        assert (
            "invalid session list subscription token"
            in mismatch.value.call.response["detail"]
        )
        await other.subscribe(1)
        probe.register(MODEL, Turn.of(text="listed"))
        session = await probe.session(model=MODEL)
        assert (await session.chat("listed for both subscribers")).data[
            "subtype"
        ] == "success"
        for watch in (watcher, other):
            assert (await watch.expect_status(session.session_id, "idle"))["name"] == (
                "listed for both subscribers"
            )


async def test_subscribe_while_turn_is_running(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="done"))
    session = await probe.session(model=MODEL)
    async with connect(ws_url(probe.env.gateway_url), proxy=None) as ws:
        watch = ListWatch(ws, session.driver.http, json.loads(await ws.recv()))
        with probe.provider.hold_first_content(MODEL) as reached:
            await session.send("live snapshot")
            await asyncio.wait_for(reached.wait(), 5)
            await watch.subscribe(1)
            assert watch.rows[session.session_id]["status"] == "working"
            await watch.assert_snapshot_parity()
        await watch.expect_status(session.session_id, "idle")
        await watch.assert_snapshot_parity()


async def test_unreadable_metadata_rejects_snapshot_then_recovers(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="ok"))
    session = await probe.session(model=MODEL)
    await session.chat("visible")
    metadata = session.session_dir / "metadata.json"
    async with connect(ws_url(probe.env.gateway_url), proxy=None) as ws:
        watch = ListWatch(ws, session.driver.http, json.loads(await ws.recv()))
        await watch.subscribe(1)
        assert session.session_id in watch.rows
        saved = metadata.rename(metadata.with_suffix(".saved"))
        metadata.mkdir()
        try:
            with pytest.raises(DriverHttpError) as listing:
                await watch.http.request("GET", BASE)
            assert listing.value.status == 503
            with pytest.raises(DriverHttpError) as failure:
                await watch.subscribe(2)
            assert failure.value.status == 503
        finally:
            metadata.rmdir()
            saved.rename(metadata)
        await watch.subscribe(3)
        assert session.session_id in watch.rows
