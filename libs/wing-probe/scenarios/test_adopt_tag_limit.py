"""收养时标签合并超限，拒绝请求必须保留既有配置。"""

import pytest

from wing_probe import Probe, Turn
from wing_probe.driver import DriverHttpError
from wing_probe.history import read_metadata

ORIGINAL = "probe/adopt-tag-original"
REPLACEMENT = "probe/adopt-tag-replacement"


@pytest.mark.probe_env(models=[ORIGINAL, REPLACEMENT])
@pytest.mark.parametrize("cold", [False, True], ids=["loaded", "cold"])
@pytest.mark.asyncio
async def test_adopt_tag_overflow_preserves_agent_until_valid_retry(
    probe: Probe, cold: bool
) -> None:
    probe.register(ORIGINAL, Turn.of(text="original"))
    probe.register(REPLACEMENT, Turn.of(text="replacement"))
    http = probe.driver_required.http
    sid = "adopt-tag-limit"
    # 两端上限都是 64。留一个空位，新增两个必须拒绝，去重后新增一个刚好满额。
    tags = [f"tag{i}" for i in range(63)]
    path = "/api/session/create"
    created = await http.request(
        "POST",
        path,
        body={
            "session_id": sid,
            "workspace": str(probe.workspace),
            "agent": {"model_id": ORIGINAL, "effort": "low"},
            "tags": tags,
        },
    )
    assert created["session_id"] == sid
    if cold:
        assert (await http.release_session(sid))["released"]
    directory = probe.env.session_dir(sid)
    before = read_metadata(directory)
    assert before is not None and before["tags"] == tags

    override = {"session_id": sid, "agent": {"model_id": REPLACEMENT, "effort": "high"}}
    with pytest.raises(DriverHttpError) as rejected:
        await http.request("POST", path, body={**override, "tags": ["last", "extra"]})
    assert rejected.value.status == 400, rejected.value.call.render()
    assert "too many tags" in str(rejected.value.call.response)
    assert read_metadata(directory) == before

    with pytest.raises(DriverHttpError) as invalid:
        await http.request(
            "POST",
            path,
            body={
                "session_id": sid,
                "agent": {"model_id": "unknown"},
                "tags": ["last"],
            },
        )
    assert invalid.value.status == 400, invalid.value.call.render()
    assert "unknown model id" in str(invalid.value.call.response)
    assert read_metadata(directory) == before

    session = await probe.resume(sid)
    assert (await session.info())["tags"] == tags
    assert (await session.chat("after rejection")).data["subtype"] == "success"
    assert probe.context(ORIGINAL, 0).body["reasoning_effort"] == "low"

    adopted = await http.request(
        "POST", path, body={**override, "tags": [tags[0], "last", "last"]}
    )
    assert adopted["session_id"] == sid
    assert (await session.info())["tags"] == [*tags, "last"]
    assert (await session.chat("after retry")).data["subtype"] == "success"
    assert probe.context(REPLACEMENT, 0).body["reasoning_effort"] == "high"
    after = read_metadata(directory)
    assert after is not None and after["tags"] == [*tags, "last"]
    assert after["model_id"] == REPLACEMENT
    assert after["reasoning_effort"] == "high"


@pytest.mark.probe_env(model=ORIGINAL, models=[ORIGINAL, REPLACEMENT])
@pytest.mark.asyncio
async def test_unreadable_metadata_rejects_adoption_override(probe: Probe) -> None:
    probe.register(ORIGINAL, Turn.of(text="original"))
    http = probe.driver_required.http
    sid = "adopt-unreadable"
    path = "/api/session/create"
    await http.request("POST", path, body={"session_id": sid})
    assert (await http.release_session(sid))["released"]
    metadata = probe.env.session_dir(sid) / "metadata.json"
    saved = metadata.rename(metadata.with_suffix(".saved"))
    metadata.mkdir()
    try:
        with pytest.raises(DriverHttpError) as invalid:
            await http.request(
                "POST", path, body={"session_id": sid, "tags": ["bad tag"]}
            )
        assert invalid.value.status == 400, invalid.value.call.render()
        assert "invalid tag" in str(invalid.value.call.response)

        with pytest.raises(DriverHttpError) as rejected:
            await http.request(
                "POST",
                path,
                headers={"Connection": "close"},
                body={
                    "session_id": sid,
                    "agent": {"model_id": REPLACEMENT},
                    "tags": ["new"],
                },
            )
        assert rejected.value.status == 500, rejected.value.call.render()
    finally:
        metadata.rmdir()
        saved.rename(metadata)

    session = await probe.resume(sid)
    info = await session.info()
    assert info["model_id"] == ORIGINAL
    assert info["tags"] == []
    assert (await session.chat("after read failure")).data["subtype"] == "success"
    assert probe.requests.count(ORIGINAL) == 1
    assert probe.requests.count(REPLACEMENT) == 0
