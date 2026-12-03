"""会话场景的公共 HTTP 准备与断言。"""

from __future__ import annotations

import asyncio
import time
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager
from typing import Any

from wing_probe import Driver, Probe


def require_session_row(listing: dict, session_id: str) -> dict:
    """在这一次列表响应中定位会话，缺行时保留原始响应。"""
    rows = listing.get("sessions")
    assert isinstance(rows, list), listing
    for row in rows:
        if row.get("id") == session_id:
            return row
    raise AssertionError(f"session {session_id} not in list: {listing}")


async def evict(probe: Probe, session_id: str) -> None:
    """退订当前 driver，再验证显式逐出的完整回执。"""
    driver = probe.driver_required
    await driver.http.unsubscribe(session_id, driver.client_id)
    payload = await driver.http.release_session(session_id)
    assert payload == {"ok": True, "released": True, "detail": "released"}, payload


async def evict_and_wait_inactive(probe: Probe, session_id: str) -> None:
    """退订 → release → 等 ``inactive``（磁盘成为唯一事实来源）。"""
    await evict(probe, session_id)
    http = probe.driver_required.http
    deadline = time.monotonic() + 20.0
    observed: str | None = None
    while time.monotonic() < deadline:
        listing = await http.list_sessions()
        for entry in listing.get("sessions", []):
            if entry.get("id") == session_id:
                observed = entry.get("status")
        if observed == "inactive":
            return
        await asyncio.sleep(0.2)
    raise AssertionError(f"session {session_id} stayed in status {observed!r}")


@asynccontextmanager
async def midjoin_snapshot(
    probe: Probe, session_id: str
) -> AsyncGenerator[dict[str, Any], None]:
    """第二个 client 中途订阅，产出它收到的 ``sync_session`` 快照（dict 形态）。

    独立于场景 driver 的新连接（新 ``client_id``）——这才是"中途加入"的形态：
    subscribe 把快照推给新 client，而它错过了此前的全部 live 事件。
    """
    other = await Driver.connect(probe.env)
    try:
        joined = await other.attach(session_id)
        sync = await joined.watch.expect("sync_session", within=5.0)
        yield dict(sync.data)
    finally:
        await other.close()
