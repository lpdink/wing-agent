"""A reconnect gets a fresh snapshot and only the live events it requested."""

import asyncio
import json
from contextlib import AsyncExitStack

import pytest
from websockets.asyncio.client import ClientConnection, connect
from websockets.exceptions import InvalidStatus

from wing_probe import DriverHttpError, Probe, Turn, ws_url

MODEL = "probe/subscription-reconnect"


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_reconnect_during_turn_replaces_live_filter(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="after reconnect", chunk=2))
    session = await probe.session(model=MODEL)
    sid = session.session_id
    http = session.driver.http
    client_id = "turn-observer"
    url = f"{ws_url(probe.env.gateway_url)}?client_id={client_id}"
    headers = {"X-Client-Id": client_id}

    async def subscribe(**fields: object) -> None:
        await http.request(
            "POST",
            "/api/session/subscribe",
            headers=headers,
            body={"session_id": sid, **fields},
        )

    async def frame(ws: ClientConnection, kind: str) -> dict:
        event = json.loads(await ws.recv())
        assert event["type"] == kind and event["session_id"] == sid, event
        return event

    async with asyncio.timeout(25), AsyncExitStack() as stack:
        with probe.provider.hold_first_content(MODEL) as reached:
            async with connect(url, proxy=None) as old:
                hello = json.loads(await old.recv())
                assert hello["client_id"] == client_id
                await subscribe(replay="off", kinds=["turn_started", "text"])
                await frame(old, "session_init")
                await frame(old, "context_stats")
                with pytest.raises(InvalidStatus) as duplicate:
                    async with connect(url, proxy=None):
                        pytest.fail("duplicate connection replaced a live subscriber")
                assert duplicate.value.response.status_code == 403
                request_id = await session.send("stream once")
                assert (await frame(old, "turn_started"))["request_id"] == request_id
                await reached.wait()

            # A close handshake can finish before the server releases the client ID.
            last_rejection = None
            try:
                async with asyncio.timeout(5):
                    while True:
                        try:
                            new = await stack.enter_async_context(
                                connect(url, proxy=None)
                            )
                            break
                        except InvalidStatus as exc:
                            if exc.response.status_code != 403:
                                raise
                            last_rejection = str(exc)
                            await asyncio.sleep(0.05)
            except TimeoutError as exc:
                if last_rejection is not None:
                    exc.add_note(
                        f"Last handshake rejection for {client_id}: {last_rejection}"
                    )
                raise
            fresh = json.loads(await new.recv())
            assert fresh["client_id"] == client_id
            assert fresh["session_list_token"] != hello["session_list_token"]
            with pytest.raises(DriverHttpError) as stale:
                await http.request(
                    "POST",
                    "/api/session/list/subscribe",
                    headers=headers,
                    body={"generation": 1, "token": hello["session_list_token"]},
                )
            assert stale.value.status == 403
            with pytest.raises(DriverHttpError) as invalid:
                await subscribe(replay="on", kinds=["turn_result", None])
            assert invalid.value.status == 422
            await subscribe(replay="on", kinds=["turn_result", "done"])
            sync = await frame(new, "sync_session")
            assert sync["status"] == "working" and sync["turn_started_at"]
            await frame(new, "session_init")
            await frame(new, "context_stats")

        result = await frame(new, "turn_result")
        assert result == (await session.watch.expect("turn_result")).data
        assert (
            result["request_id"] == request_id and result["result"] == "after reconnect"
        )
        await frame(new, "done")
        assert (
            "".join(event.data["content"] for event in session.watch.events("text"))
            == result["result"]
        )
        assert len(probe.requests_for(MODEL)) == 1


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_failed_refresh_preserves_previous_list_stream(probe: Probe) -> None:
    session = await probe.session(model=MODEL)
    sid = session.session_id
    http = session.driver.http
    await http.update_session(sid, title="before")
    metadata = session.session_dir / "metadata.json"
    async with (
        connect(ws_url(probe.env.gateway_url), proxy=None) as ws,
        asyncio.timeout(15),
    ):
        hello = json.loads(await ws.recv())

        async def refresh(generation: int) -> dict:
            return await http.request(
                "POST",
                "/api/session/list/subscribe",
                headers={"X-Client-Id": hello["client_id"]},
                body={"generation": generation, "token": hello["session_list_token"]},
            )

        async def rename(title: str, generation: int) -> None:
            await http.update_session(sid, title=title)
            change = json.loads(await ws.recv())
            assert (
                change["type"] == "session_list_changed"
                and change["generation"] == generation
            )
            assert change["seq"] == 1
            assert [(row["id"], row["name"]) for row in change["upsert"]] == [
                (sid, title)
            ]

        assert (await refresh(1))["sessions"][0]["name"] == "before"
        saved = metadata.rename(metadata.with_suffix(".saved"))
        metadata.mkdir()
        try:
            with pytest.raises(DriverHttpError) as failed:
                await refresh(2)
            assert failed.value.status == 503
        finally:
            metadata.rmdir()
            saved.rename(metadata)
        await rename("still subscribed", 1)
        retry = await refresh(2)
        assert (retry["generation"], retry["seq"]) == (2, 0)
        assert retry["sessions"][0]["name"] == "still subscribed"
        await rename("after retry", 2)
