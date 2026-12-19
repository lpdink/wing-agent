"""会话句柄的公开入口场景。"""

from __future__ import annotations

import asyncio
from pathlib import Path

import pytest

from _probe_media_images import png
from wing_probe import DriverHttpError, Probe, Session, Turn

MODEL = "probe/session-handle"
MODEL_SPEC = {
    "name": MODEL,
    "display_name": "Session Handle",
    "description": "canonical session handle scenarios",
}


def _case_insensitive(root: Path) -> bool:
    probe = root / "case-probe"
    probe.mkdir(parents=True, exist_ok=True)
    try:
        return (root / "CASE-PROBE").is_dir()
    finally:
        probe.rmdir()


async def _seed(probe: Probe) -> Session:
    probe.register(MODEL, Turn.of(text="seeded"), Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    await session.chat("seed the session")
    return session


@pytest.mark.probe_env(models=[MODEL_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_alias_subscription_delivers_one_live_event(probe: Probe) -> None:
    """别名订阅命中时，实时事件只走 canonical 路由一次。"""
    session = await _seed(probe)
    sid = session.session_id
    alias = sid.swapcase()
    assert alias != sid, sid
    http = probe.driver_required.http
    client_id = probe.driver_required.client_id
    await http.unsubscribe(sid, client_id)

    if _case_insensitive(probe.env.sessions_path):
        await http.subscribe(alias, client_id)
    else:
        await http.subscribe(sid, client_id)
    before = len(session.timeline)
    await session.chat("live event through alias")
    assert len(session.timeline.events("turn_result", since=before)) == 1
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[MODEL_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_upload_and_archive_leave_one_session_directory(probe: Probe) -> None:
    """文件上传与归档交错时，最终只保留 live 或 archive 一个目录。"""
    session = await _seed(probe)
    sid = session.session_id
    http = probe.driver_required.http
    await http.unsubscribe(sid, probe.driver_required.client_id)

    upload = asyncio.create_task(
        http.request(
            "POST",
            "/api/session/media",
            params={"session_id": sid, "name": "race.png"},
            content=png(tint=0x62),
        )
    )
    archive = asyncio.create_task(
        http.request(
            "POST",
            "/api/session/archive",
            body={"session_id": sid, "archived": True},
        )
    )
    results = await asyncio.gather(upload, archive, return_exceptions=True)

    live = probe.env.sessions_path / sid
    archived = probe.env.sessions_path / ".archive" / sid
    assert live.is_dir() ^ archived.is_dir(), results
    upload_result, archive_result = results
    if isinstance(upload_result, dict):
        assert upload_result["ok"] is True
    else:
        assert isinstance(upload_result, DriverHttpError)
        assert upload_result.status in {404, 409}, upload_result
    if isinstance(archive_result, dict):
        assert archive_result["changed"] is True
        assert archive_result["archived"] is True
    else:
        assert isinstance(archive_result, DriverHttpError)
        assert archive_result.status in {404, 409}, archive_result
    if archived.is_dir():
        assert not live.exists()
