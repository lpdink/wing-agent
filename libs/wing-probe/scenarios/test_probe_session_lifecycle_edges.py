"""会话生命周期的边角：血缘只写一次、终端按 metadata 找 workspace、
压缩在飞时不可逐出、唤醒登记会物化它的目标。

被守的语义（session/manager.py + gateway/terminal/routes.py + wake/service.py）：

- **create-or-adopt 收养内存里的草稿**时忽略 ``parent_session_id``（血缘写一次），
  回执里的血缘是**首次创建**的那个值；
- **终端**为未加载（被逐出 / 冷）会话解析 workspace 时只读 metadata，不水合；
- **手动压缩在飞**是会话级独占操作：逐出被拒（409，原因是 ``compacting``）；
- **唤醒触发器登记即持久性承诺**：给草稿登记会就地物化它（触发器跨重启，目标也必须跨重启）。
"""

from __future__ import annotations

import asyncio
import time
from collections.abc import Callable

import pytest

from _session_helpers import evict

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/lifecycle-edges"
COMPACT_MODEL = "probe/lifecycle-compact"

pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL, COMPACT_MODEL])]


async def _poll(
    predicate: Callable[[], bool], *, deadline: float = 20.0, interval: float = 0.1
) -> None:
    limit = time.monotonic() + deadline
    while not predicate():
        assert time.monotonic() < limit, "condition never became true"
        await asyncio.sleep(interval)


@pytest.mark.timeout(120)
async def test_adopting_a_draft_keeps_the_first_lineage(probe: Probe) -> None:
    """同一 id 二次 create（收养内存草稿）忽略新的 parent_session_id。"""
    http = probe.driver_required.http
    created = await http.request(
        "POST",
        "/api/session/create",
        body={"session_id": "draft-with-lineage", "parent_session_id": "creator-a"},
    )
    assert created["parent_session_id"] == "creator-a", created

    # 再次 create 会收养内存里的草稿，保留首次创建的血缘。
    adopted = await http.request(
        "POST",
        "/api/session/create",
        body={"session_id": "draft-with-lineage", "parent_session_id": "creator-b"},
    )
    assert adopted["session_id"] == "draft-with-lineage", adopted
    assert adopted["parent_session_id"] == "creator-a", adopted


@pytest.mark.timeout(120)
async def test_terminal_resolves_a_cold_session_workspace(probe: Probe) -> None:
    """终端为被逐出的会话解析 workspace 时只读 metadata（不水合会话）。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    await session.chat("hello")
    metadata = session.history.metadata()
    assert metadata is not None
    workspace = metadata["workspace"]
    http = probe.driver_required.http
    # 加载中的会话：workspace 取自 live 会话本身（不读盘）。
    live_terminal = await http.request(
        "POST",
        "/api/terminal/create",
        body={"session_id": session.session_id, "cols": 80, "rows": 24},
    )
    assert live_terminal["terminal"]["cwd"] == workspace, live_terminal
    await http.request(
        "POST", "/api/terminal/close", body={"id": live_terminal["terminal"]["id"]}
    )
    await evict(probe, session.session_id)

    created = await http.request(
        "POST",
        "/api/terminal/create",
        body={"session_id": session.session_id, "cols": 80, "rows": 24},
    )
    terminal = created["terminal"]
    try:
        assert terminal["cwd"] == workspace, terminal
        assert terminal["alive"] is True, terminal
        # 冷会话没有被"顺手水合"成活跃：列表里它仍是 inactive。
        listing = await http.list_sessions()
        row = next(
            entry for entry in listing["sessions"] if entry["id"] == session.session_id
        )
        assert row["status"] == "inactive", row
    finally:
        await http.request("POST", "/api/terminal/close", body={"id": terminal["id"]})

    # 幽灵会话的终端请求是 404（不建目录、不猜目录）。
    with pytest.raises(DriverHttpError) as excinfo:
        await http.request(
            "POST",
            "/api/terminal/create",
            body={"session_id": "ghost-terminal", "cols": 80, "rows": 24},
        )
    assert excinfo.value.status == 404, excinfo.value


@pytest.mark.timeout(120)
async def test_release_is_refused_while_a_manual_compact_is_in_flight(
    probe: Probe,
) -> None:
    """压缩在飞：逐出被拒（409 + 原因 compacting），压缩照常收口。"""
    probe.register(
        COMPACT_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text="<summary>digest</summary>", first_delay=1.5),
    )
    session = await probe.session(model=COMPACT_MODEL)
    await session.chat("alpha")

    compacting = asyncio.create_task(session.compact())
    await _poll(lambda: bool(probe.requests_for(COMPACT_MODEL)[1:]))

    with pytest.raises(DriverHttpError) as excinfo:
        await probe.driver_required.http.release_session(session.session_id)
    assert excinfo.value.status == 409, excinfo.value
    assert excinfo.value.call.response["detail"] == (
        "session cannot be released: compacting"
    ), excinfo.value.call.response

    await compacting
    await session.watch.expect("compact_done", within=20)
    # 压缩收口后逐出恢复正常（闸门只覆盖压缩在飞的那段时间）。
    await evict(probe, session.session_id)


@pytest.mark.timeout(120)
async def test_registering_a_wake_materializes_its_draft_target(probe: Probe) -> None:
    """触发器要跨重启 ⇒ 目标会话也必须跨重启：给草稿登记唤醒会就地物化它。"""
    http = probe.driver_required.http
    created = await http.request(
        "POST", "/api/session/create", body={"session_id": "draft-wake"}
    )
    assert created["session_id"] == "draft-wake"
    assert not (probe.env.session_dir("draft-wake") / "metadata.json").exists()

    wake = await http.create_wake(
        kind="timer",
        target_session_id="draft-wake",
        spec="in:1h",
        prompt="wake up please",
    )
    assert wake["wake"]["target_session_id"] == "draft-wake", wake
    assert (probe.env.session_dir("draft-wake") / "metadata.json").is_file()
