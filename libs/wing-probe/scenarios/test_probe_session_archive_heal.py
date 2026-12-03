"""归档区索引的自我修复与冲突面：目录是事实源，索引只是加速。

被守的语义（store/file.py 的归档区 + session/manager.py 的归档入口）：

- **索引整份损坏 / 形状不对** → 按归档目录重建（``archived_at`` 留空，不发明时刻）；
- **单条损坏 / 脏 id / 目录已消失** → 逐条剔除并**改写索引**（不让坏条目永远留着）；
- **目录在、索引没登记**（手工拷入 / 写完目录就崩）→ 当场收编并登记；
- **索引整个缺失** → 列表现场重建；恢复（unarchive）不依赖索引存在；
- **双存在**（live 与归档区同名）两个方向都是 409，不猜谁对；
- **空动作**：从未发言、没标签的目录归档是 ``changed=false``（不是 500）；
- **移动失败**（归档区路径被文件占住）→ 409，live 区原样保留；
- 自动 sweep 撞上不可归档的候选 → 跳过本轮（不中断整批）。
"""

from __future__ import annotations

import asyncio
import json
import time
from pathlib import Path

import pytest

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/archive-heal"
STALE_MODEL = "probe/archive-heal-sweep"

#: 秒级扫描 + 分钟级阈值（阈值不能再小，否则刚建的会话也老化）。
SWEEP_CONFIG = {
    "archive": {
        "idle_days": 0.002,
        "sweep_interval_seconds": 0.5,
        "startup_delay_seconds": 0.5,
    }
}
OLD_TIMESTAMP = "2020-01-01T00:00:00"

pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


def _archive_root(probe: Probe) -> Path:
    return probe.env.sessions_path / ".archive"


def _index_path(probe: Probe) -> Path:
    return _archive_root(probe) / "index.json"


def _write_index(probe: Probe, entries: list[dict]) -> None:
    _archive_root(probe).mkdir(parents=True, exist_ok=True)
    _index_path(probe).write_text(json.dumps({"sessions": entries}), encoding="utf-8")


def _read_index(probe: Probe) -> list[dict]:
    return json.loads(_index_path(probe).read_text(encoding="utf-8"))["sessions"]


def _seed_archived_dir(
    probe: Probe,
    session_id: str,
    *,
    name: str | None = None,
    tags: list[str] | None = None,
) -> None:
    """在归档区落一个「会话目录」（文档化布局：metadata.json + history.jsonl）。"""
    directory = _archive_root(probe) / session_id
    directory.mkdir(parents=True, exist_ok=True)
    metadata: dict = {}
    if name is not None:
        metadata["session_name"] = name
    if tags:
        metadata["tags"] = tags
    (directory / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
    (directory / "history.jsonl").write_text(
        json.dumps({"role": "user", "content": f"hello {session_id}", "uuid": "u1"})
        + "\n",
        encoding="utf-8",
    )


def _seed_live_dir(
    probe: Probe, session_id: str, *, last_interaction: str | None = None
) -> None:
    directory = probe.env.session_dir(session_id)
    directory.mkdir(parents=True, exist_ok=True)
    metadata: dict = {"tags": ["seeded"]}
    if last_interaction is not None:
        metadata["last_interaction"] = last_interaction
    (directory / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
    (directory / "history.jsonl").write_text(
        json.dumps({"role": "user", "content": f"hello {session_id}", "uuid": "u1"})
        + "\n",
        encoding="utf-8",
    )


async def _archived_entries(probe: Probe) -> list[dict]:
    payload = await probe.driver_required.http.request("GET", "/api/session/archive")
    return payload["sessions"]


@pytest.mark.timeout(120)
async def test_archive_index_rebuilds_and_reconciles(probe: Probe) -> None:
    """索引损坏 / 形状不对 / 脏条目 / 未登记目录：读路径逐项对账并改写索引。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    await session.chat("archived hello")
    session_id = session.session_id
    driver = probe.driver_required
    await driver.http.unsubscribe(session_id, driver.client_id)
    archived = await driver.http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session_id, "archived": True},
    )
    assert archived["changed"] is True, archived

    # ① 索引整份损坏 → 按目录重建（归档时刻未知 → 不回填）。
    _index_path(probe).write_text("{ not json at all", encoding="utf-8")
    entries = await _archived_entries(probe)
    assert [entry["id"] for entry in entries] == [session_id], entries
    assert entries[0]["archived_at"] is None, entries
    assert entries[0]["name"] == "archived hello"
    persisted = _read_index(probe)
    assert [entry["id"] for entry in persisted] == [session_id]
    # 重建把索引写回盘上；归档时刻未知 → 字段缺席（不写 null）。
    assert "archived_at" not in persisted[0], persisted

    # ② 形状不对（sessions 不是数组）→ 同样重建。
    _write_index(probe, [])  # 先保证是合法文件形状
    _index_path(probe).write_text(json.dumps({"sessions": {"x": 1}}), encoding="utf-8")
    entries = await _archived_entries(probe)
    assert [entry["id"] for entry in entries] == [session_id], entries

    # ③ 混合坏条目：脏 id / schema 不符 / 目录已消失都被剔除，索引被改写。
    _write_index(
        probe,
        [
            {"id": "../escape"},
            {"id": 4321},
            {"id": "gone-session"},
            {"id": session_id, "archived_at": None, "name": "archived hello"},
        ],
    )
    entries = await _archived_entries(probe)
    assert [entry["id"] for entry in entries] == [session_id], entries
    assert [entry["id"] for entry in _read_index(probe)] == [session_id], (
        "stale entries must be pruned"
    )

    # ④ 目录在、索引没登记 → 当场收编（标题走首条消息回退）并登记进索引。
    _seed_archived_dir(probe, "adopted-session")
    entries = await _archived_entries(probe)
    assert {entry["id"] for entry in entries} == {session_id, "adopted-session"}, (
        entries
    )
    adopted = next(e for e in entries if e["id"] == "adopted-session")
    assert adopted["name"] == "hello adopted-session", adopted
    assert adopted["archived_at"] is None, adopted
    assert {entry["id"] for entry in _read_index(probe)} == {
        session_id,
        "adopted-session",
    }

    # ⑤ 索引文件整个消失 → 列表现场重建；恢复不依赖索引。
    index = _index_path(probe)
    index.unlink()
    entries = await _archived_entries(probe)
    assert {entry["id"] for entry in entries} == {session_id, "adopted-session"}, (
        entries
    )
    index.unlink()
    restored = await driver.http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session_id, "archived": False},
    )
    assert restored == {
        "ok": True,
        "session_id": session_id,
        "archived": False,
        "changed": True,
        "detail": "restored",
    }, restored
    assert probe.env.session_dir(session_id).is_dir()
    assert session_id in {
        entry["id"] for entry in (await driver.http.list_sessions())["sessions"]
    }


@pytest.mark.timeout(120)
async def test_archive_and_restore_are_conflicted_by_double_existence(
    probe: Probe,
) -> None:
    """live 与归档区同名：两个方向都 409（交由人裁决，不猜谁对）。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    await session.chat("hello")
    session_id = session.session_id
    driver = probe.driver_required
    await driver.http.unsubscribe(session_id, driver.client_id)

    # 手工造出「双存在」（拷贝 / 中断的 rename 都会留下这个形态）。
    _seed_archived_dir(probe, session_id, name="twin")
    _write_index(probe, [{"id": session_id, "archived_at": None}])

    for archived_flag in (True, False):
        with pytest.raises(DriverHttpError) as excinfo:
            await driver.http.request(
                "POST",
                "/api/session/archive",
                body={"session_id": session_id, "archived": archived_flag},
            )
        assert excinfo.value.status == 409, excinfo.value
        assert "exists in both" in excinfo.value.call.response["detail"]

    # 两个方向都没动任何字节：live 目录与归档目录都还在。
    assert probe.env.session_dir(session_id).is_dir()
    assert (_archive_root(probe) / session_id).is_dir()


@pytest.mark.timeout(120)
async def test_archive_of_a_non_listed_directory_is_a_no_op(probe: Probe) -> None:
    """从未发言、没标签的会话不在任何列表里 → 归档是空动作（200 + changed=false）。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    response = await probe.driver_required.http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session.session_id, "archived": True},
    )
    assert response == {
        "ok": True,
        "session_id": session.session_id,
        "archived": False,
        "changed": False,
        "detail": "nothing to archive",
    }, response
    # 空动作没有移动任何东西：目录仍在 live 区（草稿的目录由认领建出）。
    assert not (_archive_root(probe) / session.session_id).exists()


@pytest.mark.timeout(120)
async def test_archive_move_failure_is_reported_as_409(probe: Probe) -> None:
    """归档区路径被文件占住 → 移动失败回 409，live 区照旧（会话仍可水合）。"""
    _seed_live_dir(probe, "blocked-move")
    blocker = _archive_root(probe)
    blocker.parent.mkdir(parents=True, exist_ok=True)
    blocker.write_text("not a directory", encoding="utf-8")

    with pytest.raises(DriverHttpError) as excinfo:
        await probe.driver_required.http.request(
            "POST",
            "/api/session/archive",
            body={"session_id": "blocked-move", "archived": True},
        )
    assert excinfo.value.status == 409, excinfo.value
    detail = excinfo.value.call.response["detail"]
    assert detail.startswith(
        "session 'blocked-move' could not be moved to the archive"
    ), detail
    # 目录事实未被改动：live 区还在、还能被列表看见。
    assert probe.env.session_dir("blocked-move").is_dir()
    assert "blocked-move" in {
        row["id"]
        for row in (await probe.driver_required.http.list_sessions())["sessions"]
    }


@pytest.mark.probe_env(models=[STALE_MODEL], sessions=SWEEP_CONFIG)
@pytest.mark.timeout(180)
async def test_sweep_skips_a_candidate_it_cannot_archive(probe: Probe) -> None:
    """自动 sweep 的候选在终检/归档时不可归档 → 跳过本轮，整批不受影响。"""
    stale_twin = "20200101-000000-ccccccc1"
    stale_ok = "20200101-000000-ccccccc2"
    _seed_live_dir(probe, stale_twin, last_interaction=OLD_TIMESTAMP)
    _seed_archived_dir(probe, stale_twin, name="twin")
    _write_index(probe, [{"id": stale_twin, "archived_at": None}])
    _seed_live_dir(probe, stale_ok, last_interaction=OLD_TIMESTAMP)

    deadline = time.monotonic() + 30.0
    while True:
        ids = {
            row["id"]
            for row in (await probe.driver_required.http.list_sessions())["sessions"]
        }
        if stale_ok not in ids:
            break
        assert time.monotonic() < deadline, "healthy stale session was never archived"
        await asyncio.sleep(0.2)

    # 双存在的那条被跳过（live 目录还在），健康的候选照常收走。
    assert probe.env.session_dir(stale_twin).is_dir()
    assert not probe.env.session_dir(stale_ok).exists()
    archived_ids = {entry["id"] for entry in await _archived_entries(probe)}
    assert {stale_twin, stale_ok} <= archived_ids, archived_ids


@pytest.mark.timeout(120)
async def test_archive_index_write_failure_and_refresh_failure(probe: Probe) -> None:
    """索引写不进去不阻断归档（目录是事实源）；恢复时的年龄刷新失败也只 WARN。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    await session.chat("index write failure")
    driver = probe.driver_required
    await driver.http.unsubscribe(session.session_id, driver.client_id)

    # index.json 被目录占住 → 每次写索引都失败；归档仍然成功（纯 rename + WARN）。
    _archive_root(probe).mkdir(parents=True, exist_ok=True)
    _index_path(probe).mkdir()
    archived = await driver.http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session.session_id, "archived": True},
    )
    assert archived["changed"] is True, archived
    assert not probe.env.session_dir(session.session_id).exists()
    # 读取路径照常（索引读不出 → 按目录重建；重建的写同样失败 → 只是不落盘）。
    entries = await _archived_entries(probe)
    assert [entry["id"] for entry in entries] == [session.session_id], entries

    # 恢复：归档区的 metadata.json 换成目录 → last_interaction 刷新失败（只 WARN），
    # 移动本身已完成（回执仍是 restored）。
    archived_dir = _archive_root(probe) / session.session_id
    (archived_dir / "metadata.json").unlink()
    (archived_dir / "metadata.json").mkdir()
    restored = await driver.http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session.session_id, "archived": False},
    )
    assert restored["changed"] is True and restored["detail"] == "restored", restored
    assert probe.env.session_dir(session.session_id).is_dir()


@pytest.mark.timeout(120)
async def test_archived_entry_with_unreadable_history_is_still_listed(
    probe: Probe,
) -> None:
    """归档目录的 history 读不动时条目仍成立（标题降级为 null），不 500。"""
    _seed_archived_dir(probe, "archived-broken-history")
    broken = _archive_root(probe) / "archived-broken-history"
    (broken / "metadata.json").write_text("{}", encoding="utf-8")
    (broken / "history.jsonl").unlink()
    (broken / "history.jsonl").mkdir()

    entries = await _archived_entries(probe)
    entry = next(e for e in entries if e["id"] == "archived-broken-history")
    assert entry["name"] is None, entry
