"""验证空会话创建即持久及首条消息的历史写入边界。"""

from __future__ import annotations

import json
from contextlib import closing

import pytest

from wing_probe import DriverHttpError, Probe, Turn, Usage, read_only_connect

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
MODEL = "probe/immediate-create"

#: ``history.jsonl`` 的落盘名（与 ``FileMessageLog`` 一致）。
_HISTORY = "history.jsonl"
_METADATA = "metadata.json"


def _catalog_rows(probe: Probe) -> list[dict]:
    """只读对账 ``session_catalog``（端点之外的第二视角；库还没建 = 没有行）。"""
    path = probe.env.wing_home / "core" / "wing.db"
    with closing(read_only_connect(path)) as conn:
        return [
            dict(row)
            for row in conn.execute("SELECT * FROM session_catalog ORDER BY rowid")
        ]


@pytest.mark.probe_env(models=[MODEL], hooks=["hooks/*.py"])
@pytest.mark.asyncio
@pytest.mark.parametrize("explicit_id", [None, "explicit-empty"])
async def test_empty_session_persists_creation_and_hook_across_restart(
    probe: Probe, explicit_id: str | None
) -> None:
    root = probe.env.root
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
    driver = probe.driver_required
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
    assert metadata["append_system_prompt"] == "From override.\nFrom creation hook."
    assert metadata["append_system_prompt"] in info["system_prompt"]
    assert "session_name" not in metadata and "last_interaction" not in metadata
    session_dir = probe.env.session_dir(sid)
    assert not (session_dir / _HISTORY).exists()
    assert (await driver.http.list_sessions())["sessions"] == []
    hook_log = root / "create-hook"
    assert hook_log.read_text(encoding="utf-8").splitlines() == [sid]
    (catalog,) = _catalog_rows(probe)
    assert catalog["session_id"] == sid
    assert catalog["created_source"] == "create"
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
    assert hook_log.read_text(encoding="utf-8").splitlines() == [sid]
    assert _catalog_rows(probe) == [catalog]
    assert probe.requests.count(MODEL) == 0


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
