"""轻量状态端点（``GET /api/session/status``）：4 个字段 + 与 info 同口径的错误面。

``wing wait`` 的 1 Hz 安全网只读一个 ``status`` 字符串（p-16 之后还有最近收口轮次的
两个字段），却为此让网关每次重建 45 字段的完整快照（``/api/session/info``：8 KB 量级，
含 ``system_prompt`` / ``skills_info`` / ``context_stats``）。本场景钉住那条便宜出口的
公开语义：

- **恰好 4 个字段**（键集门禁：谁把快照字段加回来，就等于把成本加回来）；
- ``status`` 只有 ``idle`` / ``working`` / ``waiting`` 三值（``agent.status`` 的三值；
  本端点走 ``require_session``，不在内存的会话是 404，不会出现列表投影的 ``inactive``）；
- ``last_turn_end`` / ``last_turn_subtype`` 与 ``/api/session/info`` 同源同口径：
  没开过回合是 ``null``，收口之后是本地 naive ISO + 那一次的 subtype；
- **错误面与 ``/api/session/info`` 逐字一致**：未知会话 404 ``not_found``、归档会话
  404 + ``session_archived``（可行动提示，与"真不存在"区分）。

「轮询真的只打轻量端点」那条断言不在这里：probe 只 spawn ``wing-gateway``，跑不了
Rust CLI —— 它落在 ``crates/wing/tests/wait_fail_fast_e2e.rs`` 的假网关计数器上。
"""

from __future__ import annotations

from datetime import datetime

import pytest

from wing_probe import Probe, Turn
from wing_probe.driver import DriverHttpError

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
STATUS_MODEL = "probe/session-status"

#: 关掉自动 sweep：本场景要的是"显式归档"的确定性归属。
NO_SWEEP: dict = {"archive": {"idle_days": 0}}

#: 轻量端的全部公开字段（键集断言：多一个就是把快照字段加回来了）。
STATUS_KEYS = {"session_id", "status", "last_turn_end", "last_turn_subtype"}

#: ``agent.status`` 的三值（列表投影里的 ``inactive`` 不会出现在这里）。
STATUS_DOMAIN = {"idle", "working", "waiting"}


async def _status(probe: Probe, session_id: str) -> dict:
    """``GET /api/session/status``（非 2xx 由 DriverHttpError 带出）。"""
    return await probe.driver_required.http.request(
        "GET", "/api/session/status", params={"session_id": session_id}
    )


async def _info(probe: Probe, session_id: str) -> dict:
    """``GET /api/session/info``（对照面：错误体要逐字相同）。"""
    return await probe.driver_required.http.request(
        "GET", "/api/session/info", params={"session_id": session_id}
    )


@pytest.mark.probe_env(models=[STATUS_MODEL], sessions=NO_SWEEP)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_session_status_is_the_light_probe_with_the_info_error_surface(
    probe: Probe,
) -> None:
    """轻量端点的三面：字段值（收口前 / 后）、值域、与 info 逐字一致的错误面。

    WHEN 新建会话（还没开过回合）→ 收口一轮 → 再查未知会话与已归档会话
    THEN 两次都是恰好 4 个键；``last_turn_*`` 从 ``null`` 变成与 ``/api/session/info``
    逐字相同的值；未知会话 404 ``not_found``；归档会话 404 + ``session_archived``，
    且与 ``/api/session/info`` 的响应体完全一致。
    """
    probe.register(STATUS_MODEL, Turn.of(text="done"))
    session = await probe.session(model=STATUS_MODEL, yolo=True)
    sid = session.session_id

    # 起手（还没开过回合）：4 个字段齐全，last_turn_* 是 null。
    fresh = await _status(probe, sid)
    assert set(fresh) == STATUS_KEYS, sorted(fresh)
    assert fresh["session_id"] == sid
    assert fresh["status"] in STATUS_DOMAIN, fresh
    assert fresh["status"] == "idle", fresh
    assert fresh["last_turn_end"] is None, fresh
    assert fresh["last_turn_subtype"] is None, fresh

    # 收口一轮之后：三个运行字段与 /api/session/info 的同名字段逐字一致。
    result = await session.chat("hi")
    assert result.data["subtype"] == "success", result.data
    settled = await _status(probe, sid)
    assert set(settled) == STATUS_KEYS, sorted(settled)
    assert settled["status"] in STATUS_DOMAIN, settled
    assert settled["last_turn_subtype"] == "success", settled
    assert settled["last_turn_end"] is not None, settled
    parsed = datetime.fromisoformat(settled["last_turn_end"])
    assert parsed.tzinfo is None, (
        f"last_turn_end 是本地 naive ISO（与 info 同口径），got {settled['last_turn_end']!r}"
    )
    info = await session.info()
    assert settled["status"] == info["status"], (settled, info)
    assert settled["last_turn_end"] == info["last_turn_end"], (settled, info)
    assert settled["last_turn_subtype"] == info["last_turn_subtype"], (settled, info)

    # 未知会话：404 + not_found，与 info 同一个 require_session 分支。
    ghost = "20250101-000000-deadbeef"
    with pytest.raises(DriverHttpError) as missing:
        await _status(probe, ghost)
    assert missing.value.status == 404, missing.value.call.render()
    assert missing.value.call.response.get("error") == "not_found"
    with pytest.raises(DriverHttpError) as info_missing:
        await _info(probe, ghost)
    assert info_missing.value.status == missing.value.status
    assert info_missing.value.call.response == missing.value.call.response

    # 归档会话：404 + session_archived（可行动提示），响应体与 info 完全一致。
    driver = probe.driver_required
    await driver.http.unsubscribe(sid, driver.client_id)  # 订阅中的会话被钉住（409）
    archived = await driver.http.request(
        "POST", "/api/session/archive", body={"session_id": sid, "archived": True}
    )
    assert archived["changed"] is True, archived
    with pytest.raises(DriverHttpError) as frozen:
        await _status(probe, sid)
    assert frozen.value.status == 404, frozen.value.call.render()
    assert frozen.value.call.response.get("error") == "session_archived"
    assert "restore" in frozen.value.call.response.get("detail", "")
    with pytest.raises(DriverHttpError) as info_frozen:
        await _info(probe, sid)
    assert info_frozen.value.status == frozen.value.status
    assert info_frozen.value.call.response == frozen.value.call.response

    # 复原（归档是纯移动，往返字节一致）：留下一个干净的 live 会话给 teardown。
    restored = await driver.http.request(
        "POST", "/api/session/archive", body={"session_id": sid, "archived": False}
    )
    assert restored["changed"] is True, restored
