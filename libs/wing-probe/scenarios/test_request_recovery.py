"""Interrupted transfers and incomplete drafts must leave the intended action retryable."""

import asyncio
import json
from urllib.parse import urlencode, urlsplit

import pytest
from _probe_media_images import png
from test_session_list_watch import ListWatch
from websockets.asyncio.client import connect

from wing_probe import DriverHttpError, Probe, ToolCall, Turn, ws_url

MODEL = "probe/request-recovery"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


async def _interrupt_post(probe: Probe, path: str, body: bytes, mime: str) -> None:
    """Wait for the gateway to start reading, then lose the final byte."""
    endpoint = urlsplit(probe.env.gateway_url)
    async with asyncio.timeout(10):
        reader, writer = await asyncio.open_connection(endpoint.hostname, endpoint.port)
        try:
            writer.write(
                (
                    f"POST {path} HTTP/1.1\r\nHost: {endpoint.netloc}\r\n"
                    f"Content-Type: {mime}\r\nContent-Length: {len(body)}\r\n"
                    "Expect: 100-continue\r\nConnection: close\r\n\r\n"
                ).encode()
            )
            await writer.drain()
            interim = await reader.readuntil(b"\r\n\r\n")
            assert interim.startswith(b"HTTP/1.1 100 "), interim
            writer.write(body[:-1])
            await writer.drain()
            writer.write_eof()
            # The peer can close on EOF or send a parse error before closing.
            response = await reader.read()
            assert not response or response.startswith(b"HTTP/1.1 400 "), response
        finally:
            writer.close()
            await writer.wait_closed()


async def test_interrupted_upload_does_not_claim_the_filename(probe: Probe) -> None:
    session = await probe.session(model=MODEL)
    path = "/api/session/files"
    params = {"session_id": session.session_id, "name": "report.csv"}
    data = b"item,count\nparts,19"
    await _interrupt_post(probe, f"{path}?{urlencode(params)}", data, "text/csv")
    files = session.session_dir / "files"
    assert not (files / params["name"]).exists()
    retry = await session.driver.http.request("POST", path, params=params, content=data)
    (saved,) = files.iterdir()
    assert saved.name == retry["file"]["name"] == params["name"]
    assert saved.read_bytes() == data


async def test_archive_requires_a_complete_body_before_changing_the_list(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    headers = {"Accept-Encoding": "identity"}
    head, empty = await http.request_raw("HEAD", "/docs", headers=headers)
    _, page = await http.request_raw("GET", "/docs", headers=headers)
    assert not empty
    if "content-length" in head.response_headers:
        assert int(head.response_headers["content-length"]) == len(page)
    assert b"/openapi.json" in page
    spec = await http.request("GET", "/openapi.json")
    path = "/api/session/archive"
    methods = spec["paths"][path]
    assert "get" in methods
    body = methods["post"]["requestBody"]["content"]["application/json"]
    assert body["schema"]["$ref"] == "#/components/schemas/ArchiveRequest"
    fields = spec["components"]["schemas"]["ArchiveRequest"]["properties"]
    assert fields["archived"]["type"] == "boolean"
    assert fields["archived"]["default"] is True

    session = await probe.session(model=MODEL, subscribe=False)
    sid = session.session_id
    await http.update_session(sid, title="quarterly report")
    target = {"session_id": sid}
    async with connect(ws_url(probe.env.gateway_url), proxy=None) as ws:
        watch = ListWatch(ws, http, json.loads(await ws.recv()))
        await watch.subscribe(1)
        assert sid in watch.rows
        # The prefix is already valid JSON and omitting archived would move the session.
        await _interrupt_post(
            probe, path, json.dumps(target).encode() + b"\n", "application/json"
        )
        with pytest.raises(DriverHttpError) as invalid:
            await http.request("POST", path, body=target | {"archived": "toggle"})
        assert (
            invalid.value.status == 422
            and "boolean" in invalid.value.call.response["detail"]
        )
        assert (await http.request("GET", path))["sessions"] == []
        await watch.assert_snapshot_parity()

        # A stringified generation must neither stop the stream nor consume generation 2.
        with pytest.raises(DriverHttpError) as rejected:
            await http.request(
                "POST",
                "/api/session/list/unsubscribe",
                headers=watch.headers,
                body={"generation": "2", "token": watch.token},
            )
        assert rejected.value.status == 422
        assert (await http.request("POST", path, body=target))["changed"]
        assert (await watch.next())["remove"] == [sid]
        await watch.subscribe(2)
        assert sid not in watch.rows
        (archived,) = (await http.request("GET", path))["sessions"]
        assert archived["id"] == sid and archived["name"] == "quarterly report"


async def test_partial_media_cannot_settle_a_pending_answer(probe: Probe) -> None:
    question = {
        "id": "pick",
        "header": "Pick",
        "question": "Which?",
        "options": [{"label": "A"}],
    }
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("AskUserQuestion", {"questions": [question]})]),
        Turn.of(text="confirmed"),
    )
    session = await probe.session(model=MODEL)
    http = session.driver.http
    sid = session.session_id
    ref = (await http.upload_media(sid, png(), name="draft.png"))["media"]
    other = (await http.upload_media(sid, png(3, 2), name="other.png"))["media"]
    await session.send("choose one")
    ask = await session.watch.expect("ask")
    answer = {
        "session_id": sid,
        "request_id": "choice",
        "tool_call_id": ask.data["tool_call_id"],
    }
    draft = answer | {"content": "unfinished"}
    partial = {"id": other["id"], "width": "3px", "height": other["height"]}
    with pytest.raises(DriverHttpError) as invalid:
        await http.request(
            "POST", "/api/session/send", body=draft | {"media": [ref, partial]}
        )
    assert invalid.value.status == 422
    detail = invalid.value.call.response["detail"]
    assert "Field required" in detail and "integer" in detail

    async with (
        connect(ws_url(probe.env.gateway_url), proxy=None) as ws,
        asyncio.timeout(15),
    ):
        assert json.loads(await ws.recv())["type"] == "connected"
        await ws.send(json.dumps(draft | {"media": [ref, {"id": other["id"]}]}))
        error = json.loads(await ws.recv())
        assert error["type"] == "error" and "media" in error["message"].lower()
        assert (await session.info())["status"] == "waiting"
        assert len(probe.requests_for(MODEL)) == 1
        await ws.send(json.dumps(answer | {"content": "Pick: A"}))
        settled = await session.watch.expect("ask_settled")
        assert settled.data["tool_call_id"] == answer["tool_call_id"]
        assert settled.data["answer"] == "Pick: A"
        receipt = await session.watch.expect("tool_call_result")
        assert receipt.data["tool_result"] == "A"
        assert (await session.watch.expect("turn_result")).data["result"] == "confirmed"
    await session.watch.expect("done")
    assert len(probe.requests_for(MODEL)) == 2
    assert len(session.watch.events("ask_settled")) == 1
    assert [
        m["content"] for m in session.history.messages() if m["role"] == "user"
    ] == ["choose one"]


async def test_failed_unsubscribe_keeps_both_tabs_live(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="still connected"))
    driver = probe.driver_required
    http = driver.http
    first = await probe.session(model=MODEL)
    created = await http.request(
        "POST",
        "/api/session/create",
        body={
            "session_id": "review-图",
            "workspace": str(probe.workspace),
            "agent": {"model_id": MODEL},
        },
    )
    assert created["session_id"] == "review-图"
    second = await driver.attach(created["session_id"])
    path = "/api/session/unsubscribe"
    headers = {"X-Client-Id": driver.client_id}
    tabs = [{"session_id": s.session_id} for s in (first, second)]
    with pytest.raises(DriverHttpError) as batch:
        await http.request("POST", path, headers=headers, body=tabs)
    assert batch.value.status == 422
    with pytest.raises(DriverHttpError) as pinned:
        await first.release()
    assert (
        pinned.value.status == 409
        and "subscribed" in pinned.value.call.response["detail"]
    )
    await http.unsubscribe(first.session_id, driver.client_id)
    assert (await first.release())["released"]

    # The second single-tab request ends inside the last UTF-8 character.
    raw = json.dumps(tabs[1], ensure_ascii=False).encode()
    with pytest.raises(DriverHttpError) as cut:
        await http.request(
            "POST",
            path,
            headers=headers | {"Content-Type": "application/json"},
            content=raw[:-3],
        )
    assert cut.value.status == 400
    reply = await second.chat("continue the review", within=15)
    assert reply.data["result"] == "still connected"
    await second.watch.expect("done")
    await http.unsubscribe(second.session_id, driver.client_id)
    assert (await second.release())["released"]
