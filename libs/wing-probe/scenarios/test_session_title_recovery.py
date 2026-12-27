"""标题写入失败后，后续打标不能把失败的标题带到磁盘。"""

from contextlib import ExitStack
from pathlib import Path

import pytest
from _session_helpers import evict

from wing_probe import DriverHttpError, Probe

MODEL = "probe/session-title-recovery"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_failed_rename_preserves_title_across_tag_and_resume(
    probe: Probe,
    tmp_path: Path,
) -> None:
    http = probe.driver_required.http
    session = await probe.session(model=MODEL)
    sid = session.session_id
    await http.update_session(sid, title="original")

    metadata = session.session_dir / "metadata.json"
    obstacle = tmp_path / "obstacle"
    with ExitStack() as restore:
        # 让原子替换撞上目录。先登记恢复操作，退出时将障碍目录移交给 tmp_path 清理。
        saved = metadata.rename(tmp_path / "metadata.saved")
        restore.callback(saved.rename, metadata)
        metadata.mkdir()
        restore.callback(metadata.rename, obstacle)

        # Python 网关的未处理异常会在 500 响应后断开连接，禁止连接池复用这条连接。
        with pytest.raises(DriverHttpError) as error:
            await http.request(
                "POST",
                "/api/session/update",
                body={"session_id": sid, "title": "new"},
                headers={"Connection": "close"},
            )
        assert error.value.status == 500, error.value

    assert not list(obstacle.iterdir())
    live = (await session.get())["name"]
    result = await http.request(
        "POST", "/api/session/tag", body={"session_id": sid, "add": ["kept"]}
    )
    assert result["added"] == ["kept"]
    assert (await session.get())["name"] == "original"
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
