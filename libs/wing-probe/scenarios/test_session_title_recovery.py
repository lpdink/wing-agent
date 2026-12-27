"""标题写入失败后，后续打标不能把失败的标题带到磁盘。"""

import pytest
from _session_helpers import evict

from wing_probe import DriverHttp, DriverHttpError, Probe

MODEL = "probe/session-title-recovery"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_failed_rename_preserves_title_across_tag_and_resume(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    session = await probe.session(model=MODEL)
    sid = session.session_id
    await http.update_session(sid, title="original")

    # 让原子替换撞上目录。单独连接承接 500，避免复用已被网关关闭的连接。
    metadata = session.session_dir / "metadata.json"
    saved = metadata.rename(metadata.with_suffix(".saved"))
    metadata.mkdir()
    try:
        async with DriverHttp(probe.env.gateway_url) as writer:
            with pytest.raises(DriverHttpError) as error:
                await writer.update_session(sid, title="new")
        assert error.value.status == 500, error.value
    finally:
        metadata.rmdir()
        saved.rename(metadata)

    live = (await session.get())["name"]
    result = await http.request(
        "POST", "/api/session/tag", body={"session_id": sid, "add": ["kept"]}
    )
    assert result["added"] == ["kept"]
    disk = session.history.metadata()
    assert disk is not None and disk["tags"] == ["kept"]
    assert (live, disk["session_name"]) == ("original", "original")

    await evict(probe, sid)
    await http.resume_session(sid)
    assert (await http.get_session(sid))["name"] == "original"
    await http.update_session(sid, title="new")
    assert (await http.get_session(sid))["name"] == "new"
    retried = session.history.metadata()
    assert retried is not None and retried["session_name"] == "new"
    assert retried["tags"] == ["kept"]
