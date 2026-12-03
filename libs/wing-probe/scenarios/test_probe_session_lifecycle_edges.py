"""会话生命周期的边角：血缘只写一次、终端按 metadata 找 workspace、无名行不投影、
压缩在飞时不可逐出、唤醒登记要求会话存在、存储根消失后的降级。

被守的语义（session/manager.py + gateway/terminal/routes.py + wake/service.py）：

- **create-or-adopt 收养内存里的草稿**时忽略 ``parent_session_id``（血缘写一次），
  回执里的血缘是**首次创建**的那个值；
- **终端**为未加载（被逐出 / 冷）会话解析 workspace 时只读 metadata，不水合；
- **无名且无标**的会话不投影进列表（列表只做减法，不造行）；
- **手动压缩在飞**是会话级独占操作：逐出被拒（409，原因是 ``compacting``）；
- **唤醒触发器登记即持久性承诺**：目标会话不存在 → 404（不静默登记一个永不投递的触发器）；
- **存储根消失**（手工删除 / 挂载丢失）：列表退化为空，新建会话照常重建目录。
"""

from __future__ import annotations

import asyncio
import json
import shutil
import time
from collections.abc import Callable

import pytest

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/lifecycle-edges"
COMPACT_MODEL = "probe/lifecycle-compact"

pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL, COMPACT_MODEL])]

PNG_BYTES = bytes.fromhex(
    "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4"
    "89000000090a49444154789c6360000002000154a24f5f0000000049454e44ae"
    "426082"
)


def _seed(
    probe: Probe, session_id: str, *, metadata: dict, history_lines: list[str]
) -> None:
    directory = probe.env.session_dir(session_id)
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
    (directory / "history.jsonl").write_text("".join(history_lines), encoding="utf-8")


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

    # 草稿还没物化（目录存在但没有 metadata / history）——收养走"认领后内存键已存在"
    # 那条分支，血缘只写在首次创建时。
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
    workspace = session.history.metadata()["workspace"]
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
    await http.unsubscribe(session.session_id, probe.driver_required.client_id)
    assert (await http.release_session(session.session_id))["released"] is True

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
async def test_a_session_without_a_title_or_tags_is_not_projected(probe: Probe) -> None:
    """无名且无标的会话不进列表：投影返回空行（而不是"空名字的行"）。"""
    _seed(
        probe,
        "nameless-history",
        metadata={},
        history_lines=[
            json.dumps(
                {
                    "role": "assistant",
                    "content_blocks": [{"type": "text", "text": "spoke first"}],
                    "uuid": "a1",
                }
            )
            + "\n"
        ],
    )
    listing = await probe.driver_required.http.list_sessions()
    assert "nameless-history" not in {row["id"] for row in listing["sessions"]}, listing
    # 目录确实是"会话"（有 history），只是没有可投影的名字/标签。
    assert (probe.env.session_dir("nameless-history") / "history.jsonl").is_file()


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
    driver = probe.driver_required
    await driver.http.unsubscribe(session.session_id, driver.client_id)
    assert (await driver.http.release_session(session.session_id))["released"] is True


@pytest.mark.timeout(120)
async def test_registering_a_wake_requires_a_durable_target(probe: Probe) -> None:
    """唤醒触发器登记 = 持久性承诺：目标会话不存在 → 404，不留任何触发器。"""
    http = probe.driver_required.http
    with pytest.raises(DriverHttpError) as excinfo:
        await http.create_wake(kind="session", target_session_id="ghost-wake-target")
    assert excinfo.value.status == 404, excinfo.value
    assert (
        excinfo.value.call.response["detail"]
        == "target_session_id 'ghost-wake-target' not found"
    ), excinfo.value.call.response
    assert (await http.list_wakes(all=True))["wakes"] == []

    # 对照面：草稿（尚未物化）登记唤醒会就地物化——触发器跨重启，目标也必须跨重启。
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


@pytest.mark.probe_env(
    models=[MODEL],
    sessions={"eviction": {"enabled": False, "sweep_interval_seconds": 0.3}},
)
@pytest.mark.timeout(120)
async def test_eviction_disabled_leaves_sessions_loaded(probe: Probe) -> None:
    """``eviction.enabled=false``：扫描照跑但一个都不逐出（开关是总闸）。"""
    probe.register(MODEL, Turn.of(text="reply"), Turn.of(text="still here"))
    session = await probe.session(model=MODEL)
    await session.chat("hello")
    driver = probe.driver_required
    await driver.http.unsubscribe(session.session_id, driver.client_id)

    await asyncio.sleep(1.2)  # 数个扫描周期
    info = await driver.http.get_session_info(session.session_id)
    assert info["status"] == "idle", info  # 仍在内存（未被逐出成 inactive）
    # 重新订阅后照常工作（会话从未离开内存）。
    await driver.http.subscribe(session.session_id, driver.client_id)
    assert (await session.chat("still here")).data["result"] == "still here"


@pytest.mark.timeout(120)
async def test_a_missing_store_root_degrades_to_an_empty_list(probe: Probe) -> None:
    """存储根被整体删掉：列表退化为空（不 500），新建会话照常重建目录。"""
    http = probe.driver_required.http
    shutil.rmtree(probe.env.sessions_path)
    assert not probe.env.sessions_path.exists()

    assert (await http.list_sessions())["sessions"] == []
    assert (await http.request("GET", "/api/session/archive"))["sessions"] == []

    created = await http.request(
        "POST", "/api/session/create", body={"session_id": "after-root-loss"}
    )
    assert created["session_id"] == "after-root-loss", created
    # 显式 id 的创建路径要认领键（mkdir）：根目录随之重建。
    assert probe.env.session_dir("after-root-loss").is_dir()
    # 归档列表同样照常（没有归档区 → 空，且不创造索引文件）。
    assert (await http.request("GET", "/api/session/archive"))["sessions"] == []
    assert not (probe.env.sessions_path / ".archive").exists()
