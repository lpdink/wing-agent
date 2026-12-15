"""会话删除（``POST /api/session/delete``）probe 场景：一条**出口**。

被守的语义（store + session.manager + gateway 路由，走公开 HTTP）：

- **真的删掉**：``create → send → delete`` 之后 ``/api/session/get`` 404、
  ``/api/session/list`` 不含它、``/api/session/archive``（归档列表）不含它、
  目录不在磁盘上；回执里的 ``freed_bytes`` 是这次掉下来的字节数；
- **钉住条件与归档同一套**：订阅中的会话 409（先退订，网关才走「逐出封写 →
  动磁盘」那条路）；
- **先逐出封写、再动磁盘**：删完再往同一个 id 发消息不会把目录复活成半截鬼魂
  （手工 ``rm -rf`` 会：下一轮 append 把目录建回来，只有 history 没有 metadata）；
- **未知 id → 404**（与 archive / resume 同口径，不是 2xx 幂等）：再删一次是 404；
- **memory 后端删得掉**：钉住判据**不含「非持久后端」**那一条 →
  200 / ``deleted=true`` / ``freed_bytes=0`` / ``detail="nothing on disk"``。

``wing.db`` 的审计与目录行不删（删后 ``wing usage`` 仍归属到该 id）由单测
``libs/core/tests/test_session_delete.py`` 钉住——那是记账面，不是这条 HTTP 面。
"""

from __future__ import annotations

import asyncio
import json
import time
from pathlib import Path

import pytest

from wing_probe import Probe, Turn
from wing_probe.driver import DriverHttpError
from wing_probe.driver.session import Driver

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
DELETE_MODEL = "probe/session-delete"
MEMORY_MODEL = "probe/session-delete-memory"
DISK_MODEL = "probe/session-delete-disk"

#: 关掉自动归档 sweep：本组断言的是"显式删除"的确定性，不该有时钟参与。
NO_SWEEP: dict = {"archive": {"idle_days": 0}}

#: "删完再发消息"要等服务端处理那次 404（404 = 根本没有会话可投递）。
POLL_DEADLINE = 15.0
POLL_INTERVAL = 0.2


def _driver(probe: Probe) -> Driver:
    return probe.driver_required


async def _delete(probe: Probe, session_id: str) -> dict:
    """``POST /api/session/delete``（非 2xx 由 DriverHttpError 带出）。"""
    return await _driver(probe).http.request(
        "POST", "/api/session/delete", body={"session_id": session_id}
    )


async def _live_ids(probe: Probe) -> set[str]:
    payload = await _driver(probe).http.request("GET", "/api/session/list")
    return {entry["id"] for entry in payload.get("sessions", [])}


async def _archived_ids(probe: Probe) -> set[str]:
    payload = await _driver(probe).http.request("GET", "/api/session/archive")
    return {entry["id"] for entry in payload.get("sessions", [])}


def _seed_session_dir(probe: Probe, session_id: str) -> Path:
    """直接落盘一个会话（不经网关）——删的是纯磁盘会话，没有内存态要逐出。"""
    session_dir = probe.env.session_dir(session_id)
    session_dir.mkdir(parents=True, exist_ok=True)
    (session_dir / "metadata.json").write_text(
        json.dumps({"session_name": f"seed-{session_id}"}), encoding="utf-8"
    )
    (session_dir / "history.jsonl").write_text(
        json.dumps({"role": "user", "content": "old", "uuid": f"u-{session_id}"})
        + "\n",
        encoding="utf-8",
    )
    return session_dir


@pytest.mark.probe_env(models=[DELETE_MODEL], sessions=NO_SWEEP)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_delete_removes_the_session_for_good(probe: Probe) -> None:
    """create → send → delete → get 404 → 列表与归档列表都不含 → 再删 404。"""
    probe.register(DELETE_MODEL, Turn.of(text="reply one"))
    session = await probe.session(model=DELETE_MODEL)
    await session.chat("hello")
    session_id = session.session_id
    session_dir = probe.env.session_dir(session_id)
    assert (session_dir / "history.jsonl").is_file()

    # 订阅中的会话被钉住（与归档同一套判据）：409 + 原因，且什么都没删。
    with pytest.raises(DriverHttpError) as excinfo:
        await _delete(probe, session_id)
    assert excinfo.value.status == 409
    assert "subscribed" in excinfo.value.call.response.get("detail", "")
    assert session_dir.is_dir()

    await _driver(probe).http.unsubscribe(session_id, _driver(probe).client_id)

    receipt = await _delete(probe, session_id)
    assert receipt["ok"] is True
    assert receipt["session_id"] == session_id
    assert receipt["deleted"] is True
    assert receipt["detail"] == "deleted"
    assert receipt["freed_bytes"] > 0, "收益要当场看得见"

    # 磁盘上没有了；查询面（get）与两个列表都不再列它。
    assert not session_dir.exists()
    with pytest.raises(DriverHttpError) as excinfo:
        await _driver(probe).http.request(
            "GET", "/api/session/get", params={"session_id": session_id}
        )
    assert excinfo.value.status == 404
    assert excinfo.value.call.response.get("error") == "not_found"
    assert session_id not in await _live_ids(probe)
    assert session_id not in await _archived_ids(probe)

    # 再删一次是 404（不是 2xx 幂等：删一个不存在的东西不该报成功）。
    with pytest.raises(DriverHttpError) as excinfo:
        await _delete(probe, session_id)
    assert excinfo.value.status == 404
    assert excinfo.value.call.response.get("error") == "not_found"

    # 迟到的写不复活鬼魂：往这个 id 再发消息是 404，且目录仍不存在。
    with pytest.raises(DriverHttpError) as excinfo:
        await _driver(probe).http.request(
            "POST",
            "/api/session/send",
            body={"session_id": session_id, "content": "late write"},
        )
    assert excinfo.value.status == 404
    deadline = time.monotonic() + POLL_DEADLINE
    while session_dir.exists() and time.monotonic() < deadline:
        await asyncio.sleep(POLL_INTERVAL)
    assert not session_dir.exists(), "删掉的会话目录被迟到的写复活了"


@pytest.mark.probe_env(models=[DISK_MODEL], sessions=NO_SWEEP)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_delete_of_a_disk_only_session_reports_the_exact_bytes(
    probe: Probe,
) -> None:
    """纯磁盘会话（不在内存里）：``freed_bytes`` == 目录里文件的字节合计。"""
    session_id = "20200101-000000-delete01"
    session_dir = _seed_session_dir(probe, session_id)
    expected = sum(f.stat().st_size for f in session_dir.rglob("*") if f.is_file())
    assert expected > 0
    assert session_id in await _live_ids(probe)

    receipt = await _delete(probe, session_id)

    assert receipt["freed_bytes"] == expected
    assert receipt["detail"] == "deleted"
    assert not session_dir.exists()
    assert session_id not in await _live_ids(probe)


@pytest.mark.probe_env(models=[MEMORY_MODEL], sessions=NO_SWEEP)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_memory_backend_session_is_deletable_at_zero_bytes(probe: Probe) -> None:
    """非持久后端删得掉：200 / freed 0 / nothing on disk（钉住判据不含那一支）。"""
    probe.register(MEMORY_MODEL, Turn.of(text="reply"))
    payload = await _driver(probe).http.request(
        "POST",
        "/api/session/create",
        body={"backend": "memory", "agent": {"model_id": MEMORY_MODEL}},
    )
    session_id = payload["session_id"]

    receipt = await _delete(probe, session_id)

    assert receipt["deleted"] is True
    assert receipt["freed_bytes"] == 0
    assert receipt["detail"] == "nothing on disk"
    with pytest.raises(DriverHttpError) as excinfo:
        await _delete(probe, session_id)
    assert excinfo.value.status == 404
