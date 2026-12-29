"""Remote tool replies over a real host socket and public session APIs."""

from __future__ import annotations

import asyncio
import base64
import fcntl
import hashlib
import json
import os
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager

import pytest
from _probe_media_images import png, png_padded
from websockets.asyncio.client import ClientConnection, connect

from wing_probe import Probe, ToolCall, Turn
from wing_probe.driver import DriverHttpError, ws_url

MODEL = "probe/remote-media"
VISION = {"name": MODEL, "capabilities": {"vision": True}}
TOOL = "Capture"
pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(60)]


@asynccontextmanager
async def connected_host(
    probe: Probe, owner: str = "camera"
) -> AsyncGenerator[ClientConnection]:
    url = probe.env.gateway_url
    async with connect(f"{ws_url(url)}?client_id={owner}", proxy=None) as ws:
        assert json.loads(await ws.recv())["type"] == "connected"
        response = await probe.driver_required.http.request(
            "POST",
            "/api/tools/register",
            headers={"X-Client-Id": owner},
            body={
                "tools": [
                    {"name": TOOL, "description": "take screenshot", "params": []}
                ]
            },
        )
        assert response["registered"] == [f"{owner}.{TOOL}"]
        yield ws


async def receive_call(ws: ClientConnection) -> str:
    async with asyncio.timeout(10):
        while True:
            frame = json.loads(await ws.recv())
            if frame["type"] == "tool_call_request":
                assert frame["name"] == TOOL
                return frame["call_id"]


def image(data: bytes) -> dict[str, str]:
    return {"mime": "image/png", "data": base64.b64encode(data).decode("ascii")}


def reply(call_id: str, **fields: object) -> str:
    return json.dumps({"type": "tool_call_result", "call_id": call_id, **fields})


@pytest.mark.probe_env(models=[VISION])
async def test_remote_missing_call_id_is_correctable(probe: Probe) -> None:
    probe.register(
        MODEL, Turn.of(tool_calls=[ToolCall(TOOL, {})]), Turn.of(text="done")
    )
    async with connected_host(probe) as ws:
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        await session.send("capture")
        call_id = await receive_call(ws)
        await ws.send(json.dumps({"type": "tool_call_result", "result": "wrong"}))
        rejected = json.loads(await asyncio.wait_for(ws.recv(), timeout=5))
        assert rejected["type"] == "error" and "call_id required" in rejected["message"]
        await ws.send(reply(call_id, result="corrected", media=[image(png())]))
        await session.watch.expect("turn_result")
        (event,) = session.watch.events("tool_call_result")
        assert event.data["tool_success"] and event.data["tool_result"] == "corrected"
        assert len(event.data["tool_media"]) == 1


@pytest.mark.probe_env(models=[VISION])
@pytest.mark.parametrize("failed", [False, True])
async def test_remote_image_reply(probe: Probe, failed: bool) -> None:
    raw = png()
    payload = image(raw)
    digest = hashlib.sha256(raw).hexdigest()
    probe.register(
        MODEL, Turn.of(tool_calls=[ToolCall(TOOL, {})]), Turn.of(text="done")
    )
    async with connected_host(probe) as ws:
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        await session.send("capture")
        call_id = await receive_call(ws)
        await ws.send(reply(call_id, result="screen", is_error=failed, media=[payload]))
        assert (await session.watch.expect("turn_result")).data["subtype"] == "success"
        (event,) = session.watch.events(type="tool_call_result")
        assert event.data["tool_success"] is not failed
        assert event.data["tool_result"] == "screen"
        (ref,) = event.data["tool_media"]
        assert ref["id"] == digest
        assert (ref["width"], ref["height"], ref["bytes"], ref["mime"]) == (
            2,
            2,
            len(raw),
            "image/png",
        )
        assert (
            probe.env.session_dir(session.session_id) / "media" / digest
        ).read_bytes() == raw
        (message,) = [m for m in session.history.messages() if m["role"] == "tool"]
        assert message["media"][0]["id"] == digest
        assert message["tool_success"] is not failed
        assert payload["data"] not in session.history.path.read_text()
        messages = probe.request(MODEL, 1).body["messages"]
        assert messages[-2]["role"] == "tool"
        assert messages[-2]["content"] == (
            "[tool error] screen" if failed else "screen"
        )
        assert (
            messages[-1]["content"][-1]["image_url"]["url"]
            == "data:image/png;base64," + payload["data"]
        )


@pytest.mark.probe_env(models=[VISION], provider_extra={"protocol": "anthropic"})
async def test_remote_failure_images_survive_restart(probe: Probe) -> None:
    data = [png(tint=1), png(tint=2)]
    payloads = [image(item) for item in data]
    probe.register(
        MODEL, Turn.of(tool_calls=[ToolCall(TOOL, {}, id="snap")]), Turn.of(text="done")
    )
    async with connected_host(probe) as ws:
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        await session.send("capture")
        await ws.send(
            reply(
                await receive_call(ws), result="partial", is_error=True, media=payloads
            )
        )
        await session.watch.expect("turn_result")
        (event,) = session.watch.events("tool_call_result")
        refs = event.data["tool_media"]
        assert [r["id"] for r in refs] == [
            hashlib.sha256(item).hexdigest() for item in data
        ]
        assert not event.data["tool_success"]
        (block,) = probe.request(MODEL, 1).body["messages"][-1]["content"]
        assert block["type"] == "tool_result" and block["tool_use_id"] == "snap"
        assert block["is_error"] is True
        text, *images = block["content"]
        assert text["text"] == "partial"
        assert [item["source"]["data"] for item in images] == [
            item["data"] for item in payloads
        ]
    await probe.env.kill_gateway()
    await probe.restart_gateway()
    async with connected_host(probe):
        resumed = await probe.resume(session.session_id)
        replay = (await resumed.watch.expect("sync_session")).data["messages"]
        assert replay == (await resumed.get())["messages"]
        (saved,) = [m for m in replay if m["role"] == "tool"]
        assert saved["media"] == refs and saved["tool_success"] is False
        assert saved["tool_call_id"] == "snap" and saved["content"] == "partial"
        for ref, raw in zip(refs, data, strict=True):
            _, body = await resumed.driver.http.request_raw(
                "GET",
                "/api/session/media",
                params={"session_id": resumed.session_id, "media_id": ref["id"]},
            )
            assert body == raw


@pytest.mark.probe_env(models=[{"name": MODEL, "capabilities": {"vision": False}}])
async def test_remote_image_without_vision(probe: Probe) -> None:
    probe.register(
        MODEL, Turn.of(tool_calls=[ToolCall(TOOL, {})]), Turn.of(text="done")
    )
    async with connected_host(probe) as ws:
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        await session.send("capture")
        await ws.send(reply(await receive_call(ws), result="", media=[image(png())]))
        await session.watch.expect("turn_result")
        (event,) = session.watch.events("tool_call_result")
        assert event.data["tool_success"] and len(event.data["tool_media"]) == 1
        last = probe.request(MODEL, 1).body["messages"][-1]
        assert last["role"] == "tool"
        (placeholder,) = last["content"]
        assert placeholder["type"] == "text"
        assert (
            placeholder["text"]
            == "(image omitted: this model does not accept image input)"
        )


@pytest.mark.probe_env(models=[VISION])
async def test_remote_images_bound_to_invoking_session(probe: Probe) -> None:
    probe.register(
        MODEL,
        *(Turn.of(tool_calls=[ToolCall(TOOL, {})]) for _ in range(2)),
        Turn.of(text="second"),
        Turn.of(text="first"),
    )
    async with connected_host(probe) as owner, connected_host(probe, "other") as other:
        first = await probe.session(model=MODEL, tools=["camera.Capture"])
        second = await probe.session(model=MODEL, tools=["camera.Capture"])
        await first.send("first")
        one = await receive_call(owner)
        await second.send("second")
        two = await receive_call(owner)
        assert one != two
        foreign = image(png(tint=1))
        await other.send(reply(one, result="wrong host", media=[foreign]))
        # Wait for the next frame to be processed on the foreign connection.
        await other.send(reply(one, content=[foreign]))
        assert json.loads(await other.recv())["type"] == "error"
        await owner.send(reply(two, result="second", media=[image(png(tint=2))]))
        await owner.send(reply(two, result="duplicate", media=[foreign]))
        await owner.send(reply(one, result="first", media=[image(png(tint=3))]))
        for session, label, tint in [(second, "second", 2), (first, "first", 3)]:
            await session.watch.expect("turn_result")
            (event,) = session.watch.events("tool_call_result")
            assert event.data["tool_result"] == label
            digest = hashlib.sha256(png(tint=tint)).hexdigest()
            assert [r["id"] for r in event.data["tool_media"]] == [digest]
            store = probe.env.session_dir(session.session_id) / "media"
            assert [p.name for p in store.iterdir()] == [digest]
        with pytest.raises(DriverHttpError) as missing:
            await second.driver.http.request_raw(
                "GET",
                "/api/session/media",
                params={"session_id": second.session_id, "media_id": digest},
            )
        assert missing.value.status == 404


@pytest.mark.probe_env(models=[VISION])
async def test_interrupted_and_invalid_images_never_persist(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(TOOL, {})]),
        Turn.of(tool_calls=[ToolCall(TOOL, {})]),
        Turn.of(text="done"),
    )
    async with connected_host(probe) as ws:
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        await session.send("cancel this")
        old = await receive_call(ws)
        await session.interrupt()
        interrupted = await session.watch.expect("interrupted")
        await session.send("new call")
        current = await receive_call(ws)
        valid = image(png())
        await ws.send(reply(old, result="late", media=[valid]))
        await ws.send(
            reply(
                current,
                result="bad",
                media=[valid, valid | {"path": "/tmp/file", "id": "0" * 64}],
            )
        )
        await session.watch.expect("turn_result")
        cancelled, bad = session.watch.events("tool_call_result")
        assert cancelled.index < interrupted.index < bad.index
        for event in (cancelled, bad):
            assert not event.data["tool_success"] and event.data["tool_media"] == []
        assert "remote tool image 2" in bad.data["tool_result"]
        assert not list((probe.env.session_dir(session.session_id) / "media").glob("*"))
        assert valid["data"] not in session.history.path.read_text()


@pytest.mark.probe_env(
    models=[VISION],
    auth={
        "enabled": True,
        "keys": [
            {"key": "probe-admin"},
            {"key": "probe-camera", "role": "tool_runtime"},
        ],
    },
    api_key="probe-admin",
)
async def test_sdk_image_output_and_history_readback(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    import httpx
    from _sdk_helpers import host_running
    from wing_sdk import ToolHost, ToolImage, ToolOutput
    from wing_sdk.http_client import GatewayClient

    monkeypatch.setenv("NO_PROXY", "127.0.0.1,localhost")
    host = ToolHost("camera", probe.env.gateway_url, api_key="probe-camera")
    raw = png()

    @host.tool(name=TOOL)
    async def capture() -> ToolOutput:
        return ToolOutput("partial", media=[ToolImage("image/png", raw)], is_error=True)

    probe.register(
        MODEL, Turn.of(tool_calls=[ToolCall(TOOL, {})]), Turn.of(text="done")
    )
    async with (
        host_running(host),
        GatewayClient(probe.env.gateway_url, api_key="probe-admin") as http,
    ):
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        assert (await session.chat("capture")).data["subtype"] == "success"
        response = await http.get_session(session.session_id)
        (tool,) = [msg for msg in response["messages"] if msg["role"] == "tool"]
        assert tool["content"] == "partial" and not tool["tool_success"]
        (ref,) = tool["media"]
        assert ref["id"] == hashlib.sha256(raw).hexdigest()
        assert await http.read_media(session.session_id, ref["id"]) == raw
        async with GatewayClient(
            probe.env.gateway_url, api_key="probe-camera"
        ) as runtime:
            with pytest.raises(httpx.HTTPStatusError) as forbidden:
                await runtime.read_media(session.session_id, ref["id"])
            assert forbidden.value.response.status_code == 403


@pytest.mark.probe_env(models=[VISION])
@pytest.mark.parametrize(
    "damage",
    ["corrupt", "truncated", "unreadable", "inaccessible", "symlink", "redirected"],
)
async def test_remote_image_cannot_reuse_invalid_session_object(
    probe: Probe, damage: str
) -> None:
    if damage in {"unreadable", "inaccessible"} and os.geteuid() == 0:
        pytest.skip("requires ordinary file permissions")
    raw = png()
    digest = hashlib.sha256(raw).hexdigest()
    probe.register(
        MODEL, Turn.of(tool_calls=[ToolCall(TOOL, {})]), Turn.of(text="done")
    )
    async with connected_host(probe) as ws:
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        await session.send("capture")
        call = await receive_call(ws)
        obj = probe.env.session_dir(session.session_id) / "media" / digest
        if damage == "redirected":
            obj.parent.symlink_to(probe.workspace, target_is_directory=True)
        else:
            obj.parent.mkdir(exist_ok=True)
        if damage == "symlink":
            target = probe.workspace / "outside.png"
            target.write_bytes(raw)
            obj.symlink_to(target)
        elif damage in {"unreadable", "inaccessible"}:
            obj.write_bytes(raw)
            (obj if damage == "unreadable" else obj.parent).chmod(0)
        elif damage == "corrupt":
            obj.write_bytes(b"x" * len(raw))
        elif damage == "truncated":
            obj.write_bytes(raw[:8])
        try:
            await ws.send(reply(call, result="capture", media=[image(raw)]))
            await session.watch.expect("turn_result")
            (event,) = session.watch.events("tool_call_result")
            assert not event.data["tool_success"], damage
            assert "failed to persist image" in event.data["tool_result"]
            assert event.data["tool_media"] == []
            assert digest not in session.history.path.read_text()
        finally:
            if damage == "unreadable":
                obj.chmod(0o600)
            if damage == "inaccessible":
                obj.parent.chmod(0o700)
        assert obj.is_symlink() is (damage == "symlink")
        if damage == "redirected":
            assert not (probe.workspace / digest).exists()
        elif damage == "truncated":
            assert obj.read_bytes() == raw[:8]
        else:
            assert obj.read_bytes() == (b"x" * len(raw) if damage == "corrupt" else raw)


@pytest.mark.parametrize(
    "protocol",
    [
        pytest.param(
            protocol,
            marks=pytest.mark.probe_env(
                models=[VISION],
                images={"max_images": 3, "count_quantum": 1},
                provider_extra={"protocol": protocol, "image_delivery": "followup"},
            ),
        )
        for protocol in ["openai", "anthropic"]
    ],
)
@pytest.mark.parametrize("split", [1, 2])
async def test_remote_followup_groups_delivered_images_and_keeps_summary_errors(
    probe: Probe, protocol: str, split: int
) -> None:
    from _sdk_helpers import host_running
    from wing_sdk import ToolHost, ToolImage, ToolOutput

    host = ToolHost("camera", probe.env.gateway_url)
    raw = [png(tint=tint) for tint in range(4)]
    groups = {"omitted": raw[:1], "left": raw[1 : 1 + split], "right": raw[1 + split :]}

    @host.tool(name=TOOL)
    async def capture(side: str) -> ToolOutput:
        return ToolOutput(
            side,
            [ToolImage("image/png", data) for data in groups[side]],
            is_error=side == "left",
        )

    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(TOOL, {"side": key}, id=key) for key in groups]),
        Turn.of(text="done"),
        Turn.of(text="<summary>Capture complete</summary>"),
    )
    async with host_running(host):
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        assert (await session.chat("capture")).data["subtype"] == "success"
        messages = probe.request(MODEL, 1).body["messages"]
        content = messages[-1]["content"]
        if protocol == "anthropic":
            omitted, left, right, guide, *parts = content
            assert [part["tool_use_id"] for part in (omitted, left, right)] == list(
                groups
            )
            assert left["is_error"] and left["content"] == "left"
        else:
            omitted, left, right = messages[-4:-1]
            assert [part["tool_call_id"] for part in (omitted, left, right)] == list(
                groups
            )
            assert left["content"] == "[tool error] left"
            guide, *parts = content
        assert "image budget" in omitted["content"][-1]["text"]
        assert (
            guide["text"]
            == "Images read by the preceding tool results are attached below."
        )
        for key in ["left", "right"]:
            assert parts.pop(0)["text"] == f'Images for tool call "{key}"'
            for data in groups[key]:
                part = parts.pop(0)
                encoded = image(data)["data"]
                if protocol == "anthropic":
                    assert part["source"]["data"] == encoded
                else:
                    assert (
                        part["image_url"]["url"] == "data:image/png;base64," + encoded
                    )
        assert not parts
        await session.compact()
        await session.watch.expect("compact_done", within=15)
        compact = probe.request(MODEL, 2)
        assert not compact.stream
        body = json.dumps(compact.body)
        assert "Images for tool call" not in body
        assert all(image(data)["data"] not in body for data in raw)
        summary = compact.body["messages"]
        if protocol == "anthropic":
            (failure,) = [
                part
                for message in summary
                for part in message["content"]
                if part.get("tool_use_id") == "left"
            ]
            assert failure["is_error"] and failure["content"] == "left"
        else:
            (failure,) = [m for m in summary if m.get("tool_call_id") == "left"]
            assert failure["content"] == "[tool error] left"


@pytest.mark.probe_env(models=[VISION], images={"max_bytes": 128, "max_edge": 8})
async def test_remote_rejects_invalid_images_without_poisoning_next_call(
    probe: Probe,
) -> None:
    valid = image(png())
    cases = [
        (valid, "array"),
        ([valid] * 9, "8 images"),
        ([valid, image(png_padded(132))], "128 byte per-image limit"),
        ([valid, image(png(width=9))], "8 px long-edge limit"),
        ([valid, valid | {"data": "not base64"}], "invalid base64"),
        ([valid, valid | {"mime": "image/gif"}], "MIME does not match"),
    ]
    probe.register(
        MODEL,
        *(
            Turn.of(tool_calls=[ToolCall(TOOL, {}, id=f"capture-{i}")])
            for i in range(len(cases) + 1)
        ),
        Turn.of(text="recovered"),
    )
    async with connected_host(probe) as ws:
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        await session.send("capture")
        for images, diagnosis in cases:
            await ws.send(reply(await receive_call(ws), result="invalid", media=images))
            event = await session.watch.expect("tool_call_result")
            assert (
                event.data["tool_success"] is False and event.data["tool_media"] == []
            )
            assert diagnosis in event.data["tool_result"]
            assert not list(
                (probe.env.session_dir(session.session_id) / "media").glob("*")
            )
        await ws.send(reply(await receive_call(ws), result="good", media=[valid]))
        final = await session.watch.expect("tool_call_result")
        assert final.data["tool_success"] and len(final.data["tool_media"]) == 1
        assert (await session.watch.expect("turn_result")).data["result"] == "recovered"


@pytest.mark.probe_env(models=[VISION])
@pytest.mark.parametrize("over", [1, 3])
async def test_remote_rejects_total_image_overflow_before_any_write(
    probe: Probe, over: int
) -> None:
    # One extra byte can still fit the same base64 length. Both must be rejected.
    half = 4 * 1024 * 1024
    images = [image(png_padded(half)), image(png_padded(half + over))]
    probe.register(
        MODEL, Turn.of(tool_calls=[ToolCall(TOOL, {})]), Turn.of(text="done")
    )
    async with connected_host(probe) as ws:
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        await session.send("capture")
        await ws.send(reply(await receive_call(ws), result="invalid", media=images))
        await session.watch.expect("turn_result")
        (event,) = session.watch.events("tool_call_result")
        assert event.data["tool_success"] is False and event.data["tool_media"] == []
        assert "8388608 bytes" in event.data["tool_result"]
        assert not list((probe.env.session_dir(session.session_id) / "media").glob("*"))


@pytest.mark.probe_env(models=[VISION])
@pytest.mark.skipif(
    not hasattr(fcntl, "F_SETLEASE"), reason="requires Linux file leases"
)
async def test_remote_deadline_includes_reusing_an_image(probe: Probe) -> None:
    http = probe.driver_required.http
    config = await http.request("GET", "/api/settings/get")
    document = config["values"]
    document["gateway"]["remote_tool_timeout"] = 2
    updated = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": config["fingerprint"], "document": document},
    )
    assert updated["ok"] and updated["reload"]["ok"]
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(TOOL, {}, id="blocked")]),
        Turn.of(tool_calls=[ToolCall(TOOL, {}, id="retry")]),
        Turn.of(text="recovered"),
    )
    async with connected_host(probe) as ws:
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        await session.send("capture")
        first = await receive_call(ws)
        raw, extra = png(tint=5), png(tint=6)
        store = probe.env.session_dir(session.session_id) / "media"
        store.mkdir(exist_ok=True)
        obj = store / hashlib.sha256(raw).hexdigest()
        obj.write_bytes(raw)
        # Re-uploading an identical file reads it under the session lock. Hold
        # that read until the remote result's persistence deadline has passed.
        lock_file = store.parent / "files" / "busy"
        lock_file.parent.mkdir(exist_ok=True)
        lock_file.write_bytes(b"busy")
        async with asyncio.TaskGroup() as tasks:
            with lock_file.open("r+b") as locked:
                fcntl.fcntl(locked, fcntl.F_SETLEASE, fcntl.F_WRLCK)
                # Poll the lease instead of sending SIGIO.
                fcntl.fcntl(locked, fcntl.F_SETOWN, 0)
                upload = tasks.create_task(
                    http.request(
                        "POST",
                        "/api/session/files",
                        params={
                            "session_id": session.session_id,
                            "name": lock_file.name,
                        },
                        content=b"busy",
                    )
                )
                async with asyncio.timeout(5):
                    while fcntl.fcntl(locked, fcntl.F_GETLEASE) == fcntl.F_WRLCK:
                        await asyncio.sleep(0.01)
                await ws.send(
                    reply(first, result="late", media=[image(raw), image(extra)])
                )
                await asyncio.sleep(2.1)
                assert not upload.done()
        assert upload.result()["file"]["name"] == lock_file.name
        failed = await session.watch.expect("tool_call_result")
        assert failed.data["tool_call_id"] == "blocked"
        assert not failed.data["tool_success"] and failed.data["tool_media"] == []
        assert "timed out after 2s" in failed.data["tool_result"]
        assert list(store.iterdir()) == [obj] and obj.read_bytes() == raw
        await ws.send(reply(await receive_call(ws), result="fresh", media=[image(raw)]))
        retry = await session.watch.expect("tool_call_result")
        assert retry.data["tool_success"] and retry.data["tool_call_id"] == "retry"
        assert [ref["id"] for ref in retry.data["tool_media"]] == [obj.name]
        await session.watch.expect("turn_result")
        first_tool, second_tool = [
            m for m in session.history.messages() if m["role"] == "tool"
        ]
        assert not first_tool.get("media") and second_tool["media"][0]["id"] == obj.name
