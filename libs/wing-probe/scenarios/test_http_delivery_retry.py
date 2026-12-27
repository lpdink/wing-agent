"""Retry an interrupted read or rejected send through the public gateway."""

from urllib.parse import quote_plus

import pytest
from _probe_media_images import png

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/media-delivery-retry"
pytestmark = pytest.mark.asyncio


async def test_resume_download_discards_stale_ranges_after_file_change(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    path = probe.workspace / "75% ready 图.txt"
    path.write_bytes(b"0123456789")
    # A pasted URL may retain a literal percent beside encoded spaces and Unicode.
    url = "/api/workspace/read?path=" + quote_plus(str(path), safe="/%")
    first, prefix = await http.request_raw("GET", url, headers={"Range": "bytes=0-3"})
    assert first.status == 206 and prefix == b"0123"
    etag = first.response_headers["etag"]
    tail, suffix = await http.request_raw(
        "GET", url, headers={"If-Range": etag, "Range": "bytes=-4,4-6"}
    )
    assert (
        tail.status == 206 and tail.response_headers["content-range"] == "bytes 4-9/10"
    )
    assert prefix + suffix == path.read_bytes()

    path.write_bytes(b"new")
    with pytest.raises(DriverHttpError) as failure:
        await http.request_raw("GET", url, headers={"Range": "bytes=4-"})
    assert failure.value.status == 416
    assert failure.value.call.response_headers["content-range"] == "bytes */3"
    refreshed, data = await http.request_raw(
        "GET", url, headers={"If-Range": etag, "Range": "bytes=4-"}
    )
    assert refreshed.status == 200 and data == b"new"
    assert refreshed.response_headers["etag"] != etag
    assert "content-range" not in refreshed.response_headers


@pytest.mark.probe_env(models=[MODEL])
async def test_corrected_media_message_commits_only_once(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="received"))
    session = await probe.session(model=MODEL)
    http = session.driver.http
    sid = session.session_id
    ref = (await http.upload_media(sid, png(12, 8), name="scene.png"))["media"]
    message = {"session_id": sid, "request_id": "retry-media", "content": "describe"}
    with pytest.raises(DriverHttpError) as invalid:
        await http.request(
            "POST",
            "/api/session/send",
            body=message | {"media": [ref, ref | {"width": 12.5}]},
        )
    assert invalid.value.status == 422
    assert "fractional" in invalid.value.call.response["detail"]
    assert not probe.requests_for(MODEL)

    # Form fields and integral JSON floats must normalize before delivery.
    corrected = ref | {"width": "12", "height": 8.0, "bytes": str(ref["bytes"])}
    receipt = await http.request(
        "POST", "/api/session/send", body=message | {"media": [corrected]}
    )
    assert receipt == {"ok": True, "request_id": message["request_id"]}
    committed = await session.watch.expect("user_message_committed")
    assert committed.data["origin_request_ids"] == [message["request_id"]]
    assert committed.data["media"] == [ref]
    assert (await session.watch.expect("turn_result")).data["result"] == "received"
    assert len(probe.requests_for(MODEL)) == 1
    assert len(session.watch.events("user_message_committed")) == 1
