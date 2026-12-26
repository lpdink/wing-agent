"""验证空会话创建即持久及首条消息的历史写入边界。"""

from __future__ import annotations

import asyncio
import json
import sqlite3
from contextlib import closing

import pytest

from wing_probe import DriverHttpError, Probe, Turn, Usage, read_only_connect

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
MODEL = "probe/immediate-create"

#: ``history.jsonl`` 的落盘名（与 ``FileMessageLog`` 一致）。
_HISTORY = "history.jsonl"
_METADATA = "metadata.json"


def _catalog_rows(probe: Probe) -> list[dict]:
    """用只读连接读取 ``session_catalog``。"""
    path = probe.env.wing_home / "core" / "wing.db"
    with closing(read_only_connect(path)) as conn:
        return [
            dict(row)
            for row in conn.execute("SELECT * FROM session_catalog ORDER BY rowid")
        ]


@pytest.mark.asyncio
@pytest.mark.parametrize("explicit_id", [None, "explicit-empty"])
@pytest.mark.parametrize(
    "inject_hook",
    [
        pytest.param(False, id="no-hook", marks=pytest.mark.probe_env(models=[MODEL])),
        pytest.param(
            True,
            id="with-hook",
            marks=pytest.mark.probe_env(models=[MODEL], hooks=["hooks/*.py"]),
        ),
    ],
)
async def test_empty_session_persists_creation_across_restart(
    probe: Probe, explicit_id: str | None, inject_hook: bool
) -> None:
    root = probe.env.root
    driver = probe.driver_required
    if inject_hook:
        (root / "hooks").mkdir()
        (root / "hooks" / "inject.py").write_text(
            "from pathlib import Path\n"
            "from wing.hooks import hooks\n"
            '@hooks.on("before_session_start")\n'
            "def inject(session, **context):\n"
            '    session.context_manager.append_to_system_prompt("From creation hook.")\n'
            '    with Path("create-hook").open("a", encoding="utf-8") as marker:\n'
            '        marker.write(f"{session.session_id}\\n")\n',
            encoding="utf-8",
        )
        assert (await driver.http.reload())["ok"] is True
    body = {
        "session_id": explicit_id,
        "workspace": str(probe.workspace),
        "agent": {"model_id": MODEL, "append_system_prompt": "From override."},
        "thinking": True,
    }
    created = await driver.http.request("POST", "/api/session/create", body=body)
    sid = created["session_id"]
    if explicit_id is not None:
        assert sid == explicit_id
    session = await driver.attach(sid)
    snapshot = await session.watch.expect("sync_session")
    assert snapshot.data["messages"] == []
    info = await session.info()
    metadata = probe.history(sid).metadata()
    assert metadata is not None
    assert metadata["workspace"] == str(probe.workspace)
    assert metadata["model_id"] == info["model_id"] == MODEL
    assert metadata["thinking"] is info["thinking"] is True
    expected_prompt = "From override."
    if inject_hook:
        expected_prompt += "\nFrom creation hook."
    assert metadata["append_system_prompt"] == expected_prompt
    assert metadata["append_system_prompt"] in info["system_prompt"]
    assert "session_name" not in metadata and "last_interaction" not in metadata
    session_dir = probe.env.session_dir(sid)
    assert not (session_dir / _HISTORY).exists()
    assert (await driver.http.list_sessions())["sessions"] == []
    hook_log = root / "create-hook"
    if inject_hook:
        assert hook_log.read_text(encoding="utf-8").splitlines() == [sid]
    else:
        assert not hook_log.exists()
    (catalog,) = _catalog_rows(probe)
    assert catalog["session_id"] == sid
    assert catalog["created_source"] == "create"
    assert catalog["created_ts"] == metadata["creation"]["created_at"]
    assert catalog["model_id"] == MODEL

    # 硬停隔离网关，排除退出时的 flush 对初始持久化的影响。
    await probe.env.kill_gateway()
    await probe.restart_gateway()
    with pytest.raises(DriverHttpError) as missing:
        await probe.driver_required.http.get_session_info(sid)
    assert missing.value.status == 404
    restored = await probe.resume(sid)
    assert (await restored.watch.expect("sync_session")).data["messages"] == []
    assert (await restored.info())["system_prompt"] == info["system_prompt"]
    assert (await restored.info())["thinking"] is True
    assert probe.history(sid).metadata() == metadata
    assert not (session_dir / _HISTORY).exists()
    assert (await probe.driver_required.http.list_sessions())["sessions"] == []
    if inject_hook:
        assert hook_log.read_text(encoding="utf-8").splitlines() == [sid]
    else:
        assert not hook_log.exists()
    assert _catalog_rows(probe) == [catalog]
    assert probe.requests.count() == 0


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_first_message_starts_history_and_updates_metadata(probe: Probe) -> None:
    """首条用户消息开始持久历史，并设置标题和最近互动时间。"""
    probe.register(
        MODEL,
        Turn.of(text="hello back", usage=Usage(prompt_tokens=20, completion_tokens=2)),
    )
    session = await probe.session(model=MODEL, yolo=True)
    session_dir = probe.env.session_dir(session.session_id)
    before = json.loads((session_dir / _METADATA).read_text(encoding="utf-8"))
    assert "session_name" not in before and "last_interaction" not in before
    assert not (session_dir / _HISTORY).exists()
    rows = _catalog_rows(probe)
    assert [row["session_id"] for row in rows] == [session.session_id]

    result = await session.chat("hello")
    assert result.data["subtype"] == "success", result.data

    assert _catalog_rows(probe) == rows
    metadata = json.loads((session_dir / _METADATA).read_text(encoding="utf-8"))
    assert metadata["session_name"] == "hello"
    assert metadata["last_interaction"]
    # 历史里有那条用户消息（首行可能是轮次事件）
    records = [
        json.loads(line)
        for line in (session_dir / _HISTORY).read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    user = [record for record in records if record.get("role") == "user"]
    assert user and user[0]["content"] == "hello"


@pytest.mark.probe_env(models=[MODEL], hooks=["hooks/*.py"])
@pytest.mark.asyncio
async def test_failed_hook_metadata_commit_does_not_leave_an_adoptable_session(
    probe: Probe,
) -> None:
    root = probe.env.root
    (root / "hooks").mkdir()
    (root / "hooks" / "set_title.py").write_text(
        "from pathlib import Path\n"
        "from wing.hooks import hooks\n"
        '@hooks.on("before_session_start")\n'
        "def inject(session, **context):\n"
        '    session.set_title("Hook title")\n'
        '    with Path("create-attempts").open("a", encoding="utf-8") as marker:\n'
        '        marker.write(f"{session.parent_session_id}\\n")\n'
        '    if session.parent_session_id == "failed-parent":\n'
        "        session.context_manager.append_to_system_prompt(chr(0xD800))\n"
        "    else:\n"
        '        session.context_manager.append_to_system_prompt("Retry hook")\n',
        encoding="utf-8",
    )
    http = probe.driver_required.http
    assert (await http.reload())["ok"] is True
    sid = "retry-after-hook"
    with pytest.raises(DriverHttpError) as failure:
        await http.request(
            "POST",
            "/api/session/create",
            body={"session_id": sid, "parent_session_id": "failed-parent"},
        )
    assert failure.value.status == 400
    assert "surrogates not allowed" in failure.value.call.response["detail"]
    assert probe.history(sid).metadata() is None
    assert _catalog_rows(probe) == []
    with pytest.raises(DriverHttpError) as missing:
        await probe.resume(sid)
    assert missing.value.status == 404

    created = await http.request(
        "POST",
        "/api/session/create",
        body={
            "session_id": sid,
            "parent_session_id": "retry-parent",
            "thinking": False,
            "agent": {"model_id": MODEL, "system_prompt": "Retry system prompt"},
        },
    )
    assert created["session_id"] == sid
    assert created["parent_session_id"] == "retry-parent"
    metadata = probe.history(sid).metadata()
    assert metadata is not None
    assert metadata["session_name"] == "Hook title"
    assert metadata["system_prompt"] == "Retry system prompt"
    assert metadata["append_system_prompt"] == "Retry hook"
    assert metadata["thinking"] is False
    assert (root / "create-attempts").read_text(encoding="utf-8").splitlines() == [
        "failed-parent",
        "retry-parent",
    ]
    (row,) = _catalog_rows(probe)
    assert row["session_id"] == sid and row["parent_session_id"] == "retry-parent"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_catalog_backfills_empty_sessions_after_database_contention(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    path = probe.env.wing_home / "core" / "wing.db"
    expected = {}
    with closing(sqlite3.connect(path, isolation_level=None)) as blocker:
        blocker.execute("BEGIN IMMEDIATE")
        for explicit_id, tags in ((None, []), ("external-empty", ["control"])):
            body = {
                "session_id": explicit_id,
                "tags": tags,
                "workspace": str(probe.workspace),
                "agent": {"model_id": MODEL},
            }
            created = await http.request("POST", "/api/session/create", body=body)
            sid = created["session_id"]
            metadata = probe.history(sid).metadata()
            assert metadata is not None
            assert not (probe.env.session_dir(sid) / _HISTORY).exists()
            expected[sid] = metadata["creation"]
        assert _catalog_rows(probe) == []
        blocker.execute("ROLLBACK")

    moved = probe.workspace / "moved"
    moved.mkdir()
    await http.request(
        "POST",
        "/api/session/update",
        body={"session_id": "external-empty", "workspace": str(moved)},
    )
    assert (await http.get_session_info("external-empty"))["workdir"] == str(moved)

    await probe.env.kill_gateway()
    await probe.restart_gateway()
    try:
        async with asyncio.timeout(15):
            while len(rows := _catalog_rows(probe)) < len(expected):
                await asyncio.sleep(0.05)
    except TimeoutError:
        pytest.fail(f"catalog backfill only restored {rows!r}")

    assert {row["session_id"] for row in rows} == set(expected)
    for row in rows:
        creation = expected[row["session_id"]]
        assert row["created_source"] == "create"
        assert row["created_ts"] == creation["created_at"]
        assert row["workspace"] == creation["workspace"] == str(probe.workspace)
        assert row["template_name"] == creation["template_name"]
        assert row["model_id"] == creation["model_id"] == MODEL


FORK_UPDATED_MODEL = "probe/updated-fork"


@pytest.mark.probe_env(models=[MODEL, FORK_UPDATED_MODEL])
@pytest.mark.asyncio
async def test_catalog_backfills_fork_with_its_initial_workspace_and_model(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="before fork"))
    source = await probe.session(model=MODEL)
    assert (await source.chat("fork anchor")).data["subtype"] == "success"
    anchor = (await source.get())["messages"][0]["uuid"]
    http = probe.driver_required.http
    database = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(database, isolation_level=None)) as blocker:
        blocker.execute("BEGIN IMMEDIATE")
        fork = await http.request(
            "POST",
            "/api/session/fork",
            body={"source_session_id": source.session_id, "target_uuid": anchor},
        )
        child_id = fork["session_id"]
        assert not blocker.execute(
            "SELECT 1 FROM session_catalog WHERE session_id = ?", (child_id,)
        ).fetchone()
        blocker.execute("ROLLBACK")

    fork_metadata = probe.history(child_id).metadata()
    assert fork_metadata is not None
    creation = fork_metadata["creation"]
    assert creation["workspace"] == str(probe.workspace)
    assert creation["model_id"] == MODEL
    assert creation["created_at"] == fork_metadata["last_interaction"]
    new_workspace = probe.workspace / "after-fork"
    new_workspace.mkdir()
    await http.request(
        "POST",
        "/api/session/update",
        body={
            "session_id": child_id,
            "workspace": str(new_workspace),
            "model_id": FORK_UPDATED_MODEL,
        },
    )

    await probe.env.kill_gateway()
    await probe.restart_gateway()
    async with asyncio.timeout(15):
        while not (
            rows := [
                row for row in _catalog_rows(probe) if row["session_id"] == child_id
            ]
        ):
            await asyncio.sleep(0.05)
    (row,) = rows
    assert row["forked_from"] == source.session_id
    assert row["created_source"] == "create"
    assert row["created_ts"] == creation["created_at"]
    assert row["workspace"] == creation["workspace"]
    assert row["template_name"] == creation["template_name"]
    assert row["model_id"] == creation["model_id"]
    info = await (await probe.resume(child_id)).info()
    assert info["workdir"] == str(new_workspace)
    assert info["model_id"] == FORK_UPDATED_MODEL
