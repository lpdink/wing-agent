"""Only a validated frame header may produce a stored image or a model attachment."""

from __future__ import annotations

import base64
import shlex

import pytest
from _probe_media_images import (
    cgbi_png,
    jpeg,
    object_names,
    sha256,
    webp_vp8l,
    write_workspace_file,
)

from wing_probe import DriverHttpError, Probe, ToolCall, Turn

MODEL = "probe/media-header-recovery"


@pytest.mark.probe_env(models=[{"name": MODEL, "capabilities": {"vision": True}}])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_invalid_headers_do_not_leak_refs_before_a_corrected_read(
    probe: Probe,
) -> None:
    session = await probe.session(model=MODEL, tools=["ReadImage"])
    http = probe.driver_required.http
    # The SOF following SOS belongs to scan data. The short SOF must not borrow bytes from the next segment.
    bad_scan = jpeg(extras=b"\xff\xda\x00\x02")
    for data, reason in [
        (bad_scan, "cannot read jpeg image dimensions"),
        (
            jpeg(extras=b"\xff\xc0\x00\x06\x08\x00\x01\x00"),
            "cannot read jpeg image dimensions",
        ),
        (webp_vp8l()[:12], "cannot read webp image dimensions"),
        (cgbi_png(), "Apple CgBI PNG variant"),
    ]:
        with pytest.raises(DriverHttpError) as exc:
            await http.upload_media(session.session_id, data)
        call = exc.value.call
        assert call.status == 400 and (call.response or {})["detail"].startswith(
            reason
        ), call.render()
    assert object_names(probe, session.session_id) == []
    path = write_workspace_file(probe, "camera's shot.png", cgbi_png())
    read = ToolCall("ReadImage", {"path": path.name}, id="bad")
    probe.register(
        MODEL,
        Turn.of(tool_calls=[read]),
        Turn.of(text="convert it"),
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": path.name}, id="fixed")]),
        Turn.of(text="seen"),
    )
    assert (await session.chat("view the shot")).data["subtype"] == "success"
    (failure,) = session.watch.events("tool_call_result")
    assert failure.data["tool_success"] is False and not failure.data.get("tool_media")
    assert (
        f"sips -s format png {shlex.quote(str(path))} --out {shlex.quote(str(path) + '.png')}"
        in failure.data["tool_result"]
    )
    assert object_names(probe, session.session_id) == []
    corrected = jpeg(71, 43, extras=b"\xff\xff\x01")
    path.write_bytes(corrected)
    assert (await session.chat("try the converted shot")).data["subtype"] == "success"
    (_, success) = session.watch.events("tool_call_result")
    assert success.data["tool_success"] is True
    (ref,) = success.data["tool_media"]
    assert (ref["id"], ref["mime"], ref["width"], ref["height"]) == (
        sha256(corrected),
        "image/jpeg",
        71,
        43,
    )
    assert object_names(probe, session.session_id) == [ref["id"]]
    parts = [
        part
        for msg in probe.request(MODEL, 3).body["messages"]
        if isinstance(msg.get("content"), list)
        for part in msg["content"]
        if part["type"] == "image_url"
    ]
    (part,) = parts
    assert (
        part["image_url"]["url"]
        == "data:image/jpeg;base64," + base64.b64encode(corrected).decode()
    )
    session.history.assert_tool_pairing()
    session.watch.assert_never("error")
