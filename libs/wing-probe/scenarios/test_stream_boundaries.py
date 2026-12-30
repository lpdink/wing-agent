"""Delivery, cancellation and recovery across the gateway's HTTP and WebSocket streams."""

import asyncio
import json
import os
from email.parser import BytesParser
from email.policy import default

import pytest
from _probe_media_images import object_names, png, sha256
from test_session_list_watch import ListWatch
from websockets.asyncio.client import connect

from wing_probe import DriverHttpError, Probe, ToolCall, Turn, ws_url

MODEL = "probe/stream-boundaries"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


async def test_late_reply_cannot_complete_next_call_after_interrupt(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    url = ws_url(probe.env.gateway_url) + "?client_id=notes"
    async with connect(url, proxy=None) as host, asyncio.timeout(20):
        assert json.loads(await host.recv())["client_id"] == "notes"
        headers = {"X-Client-Id": "notes"}
        route = "/api/tools/register"
        param = {"name": "text", "type": "string"}
        tool = {"name": "Add Note", "llm_name": "add_note"}

        async def register(spec: dict) -> dict:
            return await http.request(
                "POST",
                route,
                headers=headers,
                body={"tools": [{"name": "Reset"}, spec]},
            )

        with pytest.raises(DriverHttpError) as unaliased:
            await register({"name": "Add Note"})
        assert unaliased.value.status == 422
        assert "LLM-visible name" in unaliased.value.call.response["detail"]
        with pytest.raises(DriverHttpError) as invalid:
            await register(tool | {"params": [param | {"required": 0.5}]})
        assert invalid.value.status == 422
        assert "boolean" in invalid.value.call.response["detail"]
        assert not any(
            t["namespace"] == "notes" for t in (await http.list_tools())["tools"]
        )
        receipt = await register(tool | {"params": [param | {"required": 1}]})
        assert receipt["registered"] == ["notes.Reset", "notes.Add Note"]
        probe.register(
            MODEL,
            Turn.of(tool_calls=[ToolCall("add_note", {"text": "old"}, id="first")]),
            Turn.of(tool_calls=[ToolCall("add_note", {"text": "new"}, id="second")]),
            Turn.of(text="saved"),
        )
        session = await probe.session(model=MODEL, tools=["notes.Add Note"], yolo=True)

        async def dispatch(text: str) -> str:
            await session.send(text)
            frame = json.loads(await host.recv())
            assert frame["type"] == "tool_call_request" and frame["name"] == "Add Note"
            assert frame["arguments"] == {"text": text}
            return frame["call_id"]

        old = await dispatch("old")
        assert (await session.interrupt())["ok"]
        interrupted = await session.watch.expect("interrupted")
        cancel = json.loads(await host.recv())
        assert cancel == {"type": "tool_call_cancel", "call_id": old}
        current = await dispatch("new")
        assert old != current
        await host.send(json.dumps({"call_id": old, "result": "late"}))
        await host.send(json.dumps({"call_id": current, "result": ["invalid"]}))
        error = json.loads(await host.recv())
        assert error["type"] == "error" and error["message"]
        await host.send(json.dumps({"call_id": current, "result": "saved 📝"}))
        assert (await session.watch.expect("turn_result")).data["result"] == "saved"
        first, second = session.watch.events("tool_call_result")
        assert first.data["tool_call_id"] == "first" and not first.data["tool_success"]
        assert second.data["tool_call_id"] == "second" and second.data["tool_success"]
        assert second.data["tool_result"] == "saved 📝"
        history = probe.history(session)
        history.assert_tool_pairing()
        assert [m["content"] for m in history.messages() if m["role"] == "tool"] == [
            "Tool call interrupted by user.",
            "saved 📝",
        ]
        assert first.index < interrupted.index < second.index
        assert len(probe.requests_for(MODEL)) == 3


async def test_failed_eviction_delta_invalidates_list_until_resubscribe(
    probe: Probe,
) -> None:
    session = await probe.session(model=MODEL, subscribe=False)
    http = session.driver.http
    sid = session.session_id
    await http.update_session(sid, title="pending release")
    # Use the advertised generation bound when replacing a failed subscription.
    headers = {"Accept-Encoding": "identity"}
    head, empty = await http.request_raw("HEAD", "/openapi.json", headers=headers)
    _, raw = await http.request_raw("GET", "/openapi.json", headers=headers)
    assert not empty and int(head.response_headers["content-length"]) == len(raw)
    schemas = json.loads(raw)["components"]["schemas"]
    fields = schemas["SessionListSubscriptionRequest"]["properties"]
    maximum = int(fields["generation"]["maximum"])
    assert maximum == 2**53 - 1
    async with connect(ws_url(probe.env.gateway_url), proxy=None) as ws:
        watch = ListWatch(ws, http, json.loads(await ws.recv()))
        await watch.subscribe(1)
        assert watch.rows[sid]["status"] == "idle"
        with pytest.raises(DriverHttpError) as invalid:
            await watch.post("unsubscribe", maximum + 1)
        assert invalid.value.status == 422
        metadata = session.session_dir / "metadata.json"
        saved = metadata.rename(metadata.with_suffix(".saved"))
        metadata.mkdir()
        try:
            assert (await session.release())["released"]
            assert (await watch.next())["type"] == "session_list_reset"
        finally:
            metadata.rmdir()
            saved.rename(metadata)
        with pytest.raises(DriverHttpError) as stale:
            await watch.subscribe(1)
        assert stale.value.status == 409
        await watch.subscribe(maximum)
        assert watch.rows[sid]["status"] == "inactive"
        assert watch.rows[sid]["name"] == "pending release"
        await watch.assert_snapshot_parity()

        async def archive(flag: int | float) -> dict:
            return await http.request(
                "POST",
                "/api/session/archive",
                body={"session_id": sid, "archived": flag},
            )

        with pytest.raises(DriverHttpError) as ambiguous:
            await archive(2)
        assert ambiguous.value.status == 422
        assert (await archive(1.0))["changed"]
        assert (await watch.next())["remove"] == [sid]
        assert (await archive(0))["changed"]
        assert (await watch.expect_status(sid, "inactive"))["name"] == "pending release"
        await watch.assert_snapshot_parity()


async def test_rejected_frames_do_not_displace_filtered_turn_receipts(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="received", chunk=1))
    session = await probe.session(model=MODEL)
    sid = session.session_id
    http = session.driver.http
    async with (
        connect(ws_url(probe.env.gateway_url), proxy=None) as ws,
        asyncio.timeout(15),
    ):
        client = json.loads(await ws.recv())["client_id"]
        headers = {"X-Client-Id": client}
        route = "/api/session/subscribe"
        selection = {"session_id": sid, "replay": 0, "kinds": ["turn_result", "done"]}
        with pytest.raises(DriverHttpError) as missing_client:
            await http.request("POST", route, body=selection)
        assert missing_client.value.status == 400
        assert "X-Client-Id" in missing_client.value.call.response["detail"]
        await http.request("POST", route, headers=headers, body=selection)
        assert json.loads(await ws.recv())["type"] == "session_init"
        assert json.loads(await ws.recv())["type"] == "context_stats"
        with pytest.raises(DriverHttpError) as rejected:
            await http.request(
                "POST",
                route,
                headers=headers,
                body={"session_id": sid, "replay": None, "kinds": []},
            )
        assert rejected.value.status == 422

        message = {"session_id": sid, "request_id": "draft", "content": "📝"}
        with pytest.raises(DriverHttpError) as malformed:
            await http.request(
                "POST",
                "/api/session/send",
                content=json.dumps(message).encode()[:-1],
                headers={"Content-Type": "application/json"},
            )
        assert (
            malformed.value.status == 422
            and "JSON" in malformed.value.call.response["detail"]
        )
        # A malformed batch has no request identity. A rejected message does.
        await ws.send(json.dumps([message]))
        error = json.loads(await ws.recv())
        assert error["type"] == "error" and error["request_id"] != "draft"
        await ws.send(json.dumps(message | {"content": "\udc00"}))
        error = json.loads(await ws.recv())
        assert error["type"] == "error" and error["status_code"] == 400
        assert error["request_id"] == "draft" and error["session_id"] == sid
        assert "UTF-8" in error["message"]
        assert not probe.requests_for(MODEL)

        await ws.send(json.dumps(message))
        committed = await session.watch.expect("user_message_committed")
        assert committed.data["origin_request_ids"] == ["draft"]
        assert committed.data["content"] == "📝"
        result = await session.watch.expect("turn_result")
        assert json.loads(await ws.recv()) == result.data
        assert (
            result.data["request_id"] == "draft" and result.data["result"] == "received"
        )
        assert json.loads(await ws.recv())["type"] == "done"
        assert len(probe.requests_for(MODEL)) == 1


async def test_late_terminal_viewer_gets_complete_tail_before_exit(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    # Leave eight bytes in the history window so the final lines evict the entire long line.
    half = b"x" * ((4 << 20) - 4)
    (probe.workspace / "block").write_bytes(half)
    shell = probe.workspace / "emit"
    shell.write_text(
        "#!/bin/sh\nread -r start\nstty -echo\nprintf 'old\\n'\ncat block\n"
        "read -r next\ncat block\nprintf '\\ncomplete\\nlast'\nexit 23\n",
        encoding="utf-8",
    )
    shell.chmod(0o700)
    options = {"cols": 80, "rows": 24, "shell": str(shell), "cwd": str(probe.workspace)}
    with pytest.raises(DriverHttpError) as invalid:
        await http.request(
            "POST", "/api/terminal/create", body=options | {"session_id": "bad/id"}
        )
    assert (
        invalid.value.status == 400
        and "session_id" in invalid.value.call.response["detail"]
    )
    assert (await http.request("GET", "/api/terminal/list"))["terminals"] == []
    term = (await http.request("POST", "/api/terminal/create", body=options))[
        "terminal"
    ]
    url = ws_url(probe.env.gateway_url) + f"/term?id={term['id']}&cols=80&rows=24"
    exit_frame = {"type": "exit", "code": 23, "signal": None}
    try:
        async with asyncio.timeout(20):
            async with connect(url, proxy=None, compression=None) as live:
                assert json.loads(await live.recv())["pid"] == term["pid"]
                assert isinstance(await live.recv(), bytes)
                await live.send(b"start\r")
                output = bytearray()
                # Drain half the line before releasing the rest, well below the live queue limit.
                while len(output) < len(half):
                    part = await live.recv()
                    assert isinstance(part, bytes)
                    output.extend(part)
                await live.send(b"continue\r")
                while isinstance(part := await live.recv(), bytes):
                    output.extend(part)
                assert json.loads(part) == exit_frame
                assert output.endswith(b"old\r\n" + half * 2 + b"\r\ncomplete\r\nlast")
                await live.wait_closed()
                assert live.close_code == 1000
            with pytest.raises(DriverHttpError) as rejected:
                await http.request(
                    "POST", "/api/terminal/close", body={"id": [term["id"]]}
                )
            assert rejected.value.status == 422
            async with connect(url, proxy=None) as late:
                hello = json.loads(await late.recv())
                assert hello["replayed"] and hello["pid"] == term["pid"]
                replay = await late.recv()
                assert isinstance(replay, bytes)
                assert "更早的历史已滚出" in replay.decode()
                assert replay.split(b"\r\n")[1:] == [b"complete", b"last"]
                assert json.loads(await late.recv()) == exit_frame
                await late.wait_closed()
                assert late.close_code == 1000
    finally:
        await http.request("POST", "/api/terminal/close", body={"id": term["id"]})


async def test_sparse_read_preserves_requested_ranges_and_file_identity(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    base = probe.workspace / "preview"
    base.mkdir()
    path = base / "data.txt"
    path.write_bytes(b"header..middle..tail")
    os.utime(path, (1_700_000_000, 1_700_000_000))
    with pytest.raises(DriverHttpError) as invalid:
        await http.request(
            "GET",
            "/api/workspace/list",
            params={"path": str(base), "offset": "1.5", "limit": "1001"},
        )
    assert invalid.value.status == 422
    detail = invalid.value.call.response["detail"]
    assert "integer" in detail and "1000" in detail
    page = await http.request(
        "GET",
        "/api/workspace/list",
        params={"path": str(base), "offset": "0.0", "limit": "1"},
    )
    (entry,) = page["entries"]
    assert entry["path"] == str(path)
    params = {"path": entry["path"]}
    route = "/api/workspace/read"
    head, data = await http.request_raw("HEAD", route, params=params)
    assert (
        not data and int(head.response_headers["content-length"]) == entry["size"] == 20
    )
    etag = head.response_headers["etag"]
    with pytest.raises(DriverHttpError) as reversed_range:
        await http.request_raw(
            "GET", route, params=params, headers={"Range": "bytes=16-19,5-0"}
        )
    assert reversed_range.value.status == 400
    response, body = await http.request_raw(
        "GET",
        route,
        params=params,
        headers={"If-Range": etag, "Range": "bytes=-4,0-2,2-5"},
    )
    headers = response.response_headers
    assert response.status == 206 and headers["etag"] == etag
    assert "content-encoding" not in headers
    message = BytesParser(policy=default).parsebytes(
        f"Content-Type: {headers['content-type']}\r\n\r\n".encode() + body
    )
    assert message.get_content_type() == "multipart/byteranges"
    assert [
        (p["Content-Range"], p.get_payload(decode=True)) for p in message.iter_parts()
    ] == [("bytes 0-5/20", b"header"), ("bytes 16-19/20", b"tail")]


async def test_media_transfer_uses_last_session_parameter_without_crossing_stores(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    first = (await probe.session(model=MODEL)).session_id
    second = (await probe.session(model=MODEL)).session_id
    data = png()
    media_id = sha256(data)
    route = "/api/session/media"
    with pytest.raises(DriverHttpError) as missing_session:
        await http.request_raw("POST", route, content=data)
    assert missing_session.value.status == 422
    target = f"{route}?session_id={first}&session_id={second}"
    receipt = await http.request("POST", target, content=data)
    assert receipt["media"]["id"] == media_id
    assert object_names(probe, first) == []
    assert object_names(probe, second) == [media_id]
    with pytest.raises(DriverHttpError) as missing_id:
        await http.request_raw("GET", target)
    assert missing_id.value.status == 422
    with pytest.raises(DriverHttpError) as wrong_session:
        await http.request_raw(
            "GET", f"{target}&session_id={first}&media_id={media_id}"
        )
    assert wrong_session.value.status == 404
    assert "etag" not in wrong_session.value.call.response_headers
    response, body = await http.request_raw("GET", f"{target}&media_id={media_id}")
    assert response.response_headers["etag"] == f'"{media_id}"' and body == data
