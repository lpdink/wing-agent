"""A legal basename can leave no room for the gateway's collision suffix."""

import pytest

from wing_probe import DriverHttpError, Probe


@pytest.mark.asyncio
async def test_suffix_overflow_preserves_the_original_across_sessions(
    probe: Probe,
) -> None:
    first = await probe.session()
    other = await probe.session()
    stem = "图" * 40 + "ab'c"
    name = f"{stem}.txt"
    assert len(name.encode()) == 128
    http = probe.driver_required.http

    async def upload(sid: str, data: bytes) -> dict:
        return await http.request(
            "POST",
            "/api/session/files",
            params={"session_id": sid, "name": name},
            content=data,
        )

    original = await upload(first.session_id, b"first")
    with pytest.raises(DriverHttpError) as collision:
        await upload(first.session_id, b"second")
    assert collision.value.status == 400
    detail = collision.value.call.response["detail"]
    assert repr(name) in detail and repr(f"{stem}-2.txt") in detail and "128" in detail
    assert (
        probe.env.session_dir(first.session_id) / "files" / name
    ).read_bytes() == b"first"
    assert await upload(first.session_id, b"first") == original
    separate = await upload(other.session_id, b"second")
    assert separate["file"]["name"] == original["file"]["name"] == name
    assert separate["file"]["path"] != original["file"]["path"]
    for session, expected in ((first, b"first"), (other, b"second")):
        directory = probe.env.session_dir(session.session_id) / "files"
        assert list(directory.iterdir()) == [directory / name]
        assert (directory / name).read_bytes() == expected
