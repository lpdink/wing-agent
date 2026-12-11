"""会话列表 ``created_at`` 的 wire 形态：非 null、本地 naive ISO（无时区偏移）。

#343（draft-first）起列表行开始携带 ``created_at``。Python 侧 ``datetime.now()``
（naive 本地）经 pydantic 序列化为**无时区偏移**的 ISO 串——这是仓库既定的时间口径
（与 ``last_interaction`` / ``TagMeta.added_at`` 一致）。Rust 客户端按不透明可选字符串
解码它（``SessionInfo.created_at: Option<String>``），不做时间解析。

本场景把该形态钉在公开 HTTP/WS 协议上，使两类漂移都能被抓住：

- **值分布回归**：``created_at`` 退回恒 null（#343 之前的形态）——断言非 null 失败；
- **口径漂移**：偷偷改成 aware（带 ``Z`` / ``+00:00``）——断言 ``tzinfo is None`` 失败。

覆盖三处下行：``GET /api/session/list``、watch ``subscribe`` 快照、
``session_list_changed`` 的 upsert 行。三处的 ``created_at`` 还必须逐字一致
（创建时刻是会话的固定事实，不随投影通道变化）。
"""

from __future__ import annotations

import asyncio
import json
from datetime import datetime

import pytest
from websockets.asyncio.client import connect

from wing_probe import Probe, Turn, ws_url

MODEL = "probe/session-list-created-at"
BASE = "/api/session/list"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


def _assert_naive_local_iso(value: object) -> str:
    """created_at 必须是非 null 的本地 naive ISO 串（可解析、无时区偏移）。"""
    assert isinstance(value, str), f"created_at 应为非 null 字符串，实际 {value!r}"
    parsed = datetime.fromisoformat(value)
    assert parsed.tzinfo is None, f"created_at 应为 naive（无偏移），实际 {value!r}"
    return value


def _row(rows: list[dict], session_id: str) -> dict:
    for row in rows:
        if row.get("id") == session_id:
            return row
    raise AssertionError(f"session {session_id} not in rows: {rows}")


@pytest.mark.timeout(120)
async def test_list_created_at_is_non_null_naive_local_iso(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="reply one"), Turn.of(text="reply two"))
    session = await probe.session(model=MODEL)
    await session.chat("first message")  # 命名 + 创建记录，使会话进列表
    sid = session.session_id
    http = session.driver.http

    # ① GET /api/session/list：非 null、naive 本地 ISO。
    listing = await http.request("GET", BASE)
    created_at = _assert_naive_local_iso(_row(listing["sessions"], sid)["created_at"])

    # ② watch subscribe 快照 + ③ session_list_changed upsert：同一形态、同一取值。
    async with connect(ws_url(probe.env.gateway_url), proxy=None) as ws:
        hello = json.loads(await ws.recv())
        assert hello["session_list_watch"] == 1
        headers = {"X-Client-Id": hello["client_id"]}
        snapshot = await http.request(
            "POST",
            f"{BASE}/subscribe",
            headers=headers,
            body={"generation": 1, "token": hello["session_list_token"]},
        )
        assert snapshot["generation"] == 1 and snapshot["seq"] == 0
        snap_row = _row(snapshot["sessions"], sid)
        assert _assert_naive_local_iso(snap_row["created_at"]) == created_at

        # 再跑一轮触发状态变化（working → idle），抓本会话的 upsert 行。
        await session.chat("second message")
        async with asyncio.timeout(10):
            while True:
                frame = json.loads(await asyncio.wait_for(ws.recv(), timeout=8))
                if frame["type"] != "session_list_changed" or frame["generation"] != 1:
                    continue
                for upsert in frame.get("upsert", []):
                    if upsert["id"] == sid:
                        assert (
                            _assert_naive_local_iso(upsert["created_at"]) == created_at
                        )
                        return
