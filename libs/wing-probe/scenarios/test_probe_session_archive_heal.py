"""归档面的冲突与空动作：双存在、移动失败、不可归档的会话。

被守的语义（SessionStore 归档入口 + manager 的归档编排）：

- **双存在**（live 与归档区同名）两个方向都是 409，不猜谁对，两侧都不动字节；
- **空动作**：无标题、历史和标签的会话保持隐藏 → 归档是 ``changed=false``；
- **移动失败**（归档区路径被文件占住）→ 409，live 区原样保留（会话仍可水合）。
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from _session_helpers import evict

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/archive-heal"

pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


def _archive_root(probe: Probe) -> Path:
    return probe.env.sessions_path / ".archive"


def _index_path(probe: Probe) -> Path:
    return _archive_root(probe) / "index.json"


def _write_index(probe: Probe, entries: list[dict]) -> None:
    _archive_root(probe).mkdir(parents=True, exist_ok=True)
    _index_path(probe).write_text(json.dumps({"sessions": entries}), encoding="utf-8")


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


def _seed_live_dir(probe: Probe, session_id: str) -> None:
    directory = probe.env.session_dir(session_id)
    directory.mkdir(parents=True, exist_ok=True)
    metadata: dict = {"tags": ["seeded"]}
    (directory / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
    (directory / "history.jsonl").write_text(
        json.dumps({"role": "user", "content": f"hello {session_id}", "uuid": "u1"})
        + "\n",
        encoding="utf-8",
    )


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
    await evict(probe, session_id)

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
    """无标题、历史和标签的会话保持隐藏 → 归档是空动作（200 + changed=false）。"""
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
    assert probe.env.session_dir(session.session_id).is_dir()
    assert not (_archive_root(probe) / session.session_id).exists()


@pytest.mark.timeout(120)
async def test_titled_empty_session_can_be_archived_and_reindexed(probe: Probe) -> None:
    http = probe.driver_required.http
    created = await http.request("POST", "/api/session/create", body={})
    sid = created["session_id"]
    assert (await http.list_sessions())["sessions"] == []
    title = "Named before any messages"
    await http.request(
        "POST", "/api/session/update", body={"session_id": sid, "title": title}
    )
    (row,) = (await http.list_sessions())["sessions"]
    assert row["id"] == sid and row["name"] == title and row["tags"] == []
    session_dir = probe.env.session_dir(sid)
    assert not (session_dir / "history.jsonl").exists()

    archived = await http.request(
        "POST", "/api/session/archive", body={"session_id": sid}
    )
    assert archived == {
        "ok": True,
        "session_id": sid,
        "archived": True,
        "changed": True,
        "detail": "archived",
    }
    assert (await http.list_sessions())["sessions"] == []
    assert not session_dir.exists()
    assert (_archive_root(probe) / sid / "metadata.json").is_file()
    assert not (_archive_root(probe) / sid / "history.jsonl").exists()

    _index_path(probe).unlink()
    (entry,) = (await http.request("GET", "/api/session/archive"))["sessions"]
    assert entry["id"] == sid and entry["name"] == title
    assert entry["tags"] == [] and entry["archived_at"] is None
    rebuilt = json.loads(_index_path(probe).read_text(encoding="utf-8"))
    assert [row["id"] for row in rebuilt["sessions"]] == [sid]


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
