"""用量目录（``session_catalog``）的**启动回填**：派生投影如何补齐存量会话。

被守的语义（metrics/catalog.py + session/manager.py::backfill_session_catalog）：

- 回填是**差集**语义：磁盘上有、目录里没有的会话补进来；已在目录里的不改（幂等）；
- 创建时刻按可靠性三档标注 ``created_source``：``id``（id 时间前缀）→ ``log``
  （``history.jsonl`` 首条记录的时刻）→ ``meta``（``last_interaction`` 兜底）；
  三档都拿不到 → **跳过**（不发明时间）；
- 归档区的会话同样补（live=False：不回读日志，只用 metadata / 索引条目）；
- 归档条目缺 ``metadata.json`` 时用索引条目自身的快照（标题 / 模型 / 时间）。

断言面是 ``wing.db`` 的 ``session_catalog`` 表（派生投影的唯一落点），用只读连接直读
——不经产品读路径验证产品。
"""

from __future__ import annotations

import asyncio
import json
import sqlite3
import time
from pathlib import Path

import pytest

from wing_probe import Probe, Turn
from wing_probe.sqlite import read_only_connect

MODEL = "probe/catalog-backfill"
OLD_TIMESTAMP = "2020-03-04T05:06:07"

pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]

#: 候选 id 与它的时间来源（id 前缀可解析 → ``id`` 档）。
ID_SOURCE = "20200101-000000-aaaaaaa1"
#: 不可解析 id + 首条记录带 ts → ``log`` 档。
LOG_SOURCE = "seeded-log-source"
#: 不可解析 id + 首条记录 ts 不可解析 + metadata 时间 → ``meta`` 档。
META_SOURCE = "seeded-meta-source"
#: 三档都拿不到 → 跳过。
NO_TIME = "seeded-no-time-source"
#: 第二次重启前才落盘的候选（幂等断言的正信号）。
SECOND_ROUND = "seeded-second-round"
#: 归档区：不可解析 id（live=False 不回读日志）→ ``meta`` 档。
ARCHIVED_META = "seeded-archived-meta"
#: 归档区：没有 metadata.json → 用索引条目自身的快照。
ARCHIVED_ENTRY_ONLY = "seeded-archived-entry"


def _seed_live(
    probe: Probe,
    session_id: str,
    *,
    first_record: dict,
    last_interaction: str | None = None,
) -> None:
    directory = probe.env.session_dir(session_id)
    directory.mkdir(parents=True, exist_ok=True)
    metadata: dict = {"tags": ["seeded"]}
    if last_interaction is not None:
        metadata["last_interaction"] = last_interaction
    (directory / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
    (directory / "history.jsonl").write_text(
        json.dumps({"role": "user", "uuid": "u1", "content": "hi", **first_record})
        + "\n",
        encoding="utf-8",
    )


def _seed_archived(probe: Probe, session_id: str, *, with_metadata: bool) -> None:
    directory = probe.env.sessions_path / ".archive" / session_id
    directory.mkdir(parents=True, exist_ok=True)
    if with_metadata:
        (directory / "metadata.json").write_text(
            json.dumps({"tags": ["seeded"], "last_interaction": OLD_TIMESTAMP}),
            encoding="utf-8",
        )
    # 首条记录带一个**更晚**的 ts：归档候选（live=False）若回读日志，分档会变成 log。
    (directory / "history.jsonl").write_text(
        json.dumps(
            {
                "role": "user",
                "uuid": "u1",
                "content": "archived",
                "ts": "2022-12-31T23:59:58",
            }
        )
        + "\n",
        encoding="utf-8",
    )


def _catalog_rows(db_path: Path) -> dict[str, sqlite3.Row]:
    conn = read_only_connect(db_path)
    try:
        rows = conn.execute(
            "SELECT session_id, created_source, created_ts, parent_session_id, "
            "forked_from, workspace, template_name, model_id FROM session_catalog"
        ).fetchall()
    finally:
        conn.close()
    return {row["session_id"]: row for row in rows}


async def _wait_for_rows(
    db_path: Path, expected: set[str], *, deadline: float = 30.0
) -> dict:
    limit = time.monotonic() + deadline
    while True:
        rows = _catalog_rows(db_path)
        if expected <= set(rows):
            return rows
        assert time.monotonic() < limit, (
            f"catalog rows missing: {sorted(expected - set(rows))}"
        )
        await asyncio.sleep(0.2)


@pytest.mark.timeout(180)
async def test_startup_backfill_completes_the_session_catalog(probe: Probe) -> None:
    """重启后启动回填把存量会话补进目录，并按可靠性分档标注创建时刻来源。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    await session.chat("hello")
    created_id = session.session_id
    db_path = probe.env.wing_home / "core" / "wing.db"

    # 建会话时（物化）就已经登记过一行——创建路径与回填共用同一张表。
    assert created_id in _catalog_rows(db_path)

    # 每一档都同时带着"更低档位"的时间事实：优先级被调换时断言才会红。
    _seed_live(
        probe,
        ID_SOURCE,
        first_record={"ts": "2019-05-06T07:08:09"},
        last_interaction="2018-01-02T03:04:05",
    )
    _seed_live(
        probe,
        LOG_SOURCE,
        first_record={"ts": "2021-02-03T04:05:06"},
        last_interaction=OLD_TIMESTAMP,
    )
    _seed_live(
        probe,
        META_SOURCE,
        first_record={"ts": "not-a-timestamp"},
        last_interaction=OLD_TIMESTAMP,
    )
    _seed_live(probe, NO_TIME, first_record={})
    _seed_archived(probe, ARCHIVED_META, with_metadata=True)
    _seed_archived(probe, ARCHIVED_ENTRY_ONLY, with_metadata=False)
    index_path = probe.env.sessions_path / ".archive" / "index.json"
    index_path.write_text(
        json.dumps(
            {
                "sessions": [
                    {
                        "id": ARCHIVED_META,
                        "last_interaction": OLD_TIMESTAMP,
                        "archived_at": "2020-03-04T05:06:07",
                    },
                    {
                        "id": ARCHIVED_ENTRY_ONLY,
                        "name": "entry only",
                        "model_id": MODEL,
                        "last_interaction": OLD_TIMESTAMP,
                        "archived_at": "2020-03-04T05:06:07",
                    },
                ]
            }
        ),
        encoding="utf-8",
    )

    await probe.restart_gateway()
    expected = {ID_SOURCE, LOG_SOURCE, META_SOURCE, ARCHIVED_META, ARCHIVED_ENTRY_ONLY}
    rows = await _wait_for_rows(db_path, expected)

    # id 前缀优先于日志（两条时间事实都在，取更可靠的 id）。
    assert rows[ID_SOURCE]["created_source"] == "id", dict(rows[ID_SOURCE])
    assert rows[ID_SOURCE]["created_ts"].startswith("2020-01-01T00:00:00"), dict(
        rows[ID_SOURCE]
    )
    # id 不可解析 → 退回日志首条记录的时刻。
    assert rows[LOG_SOURCE]["created_source"] == "log", dict(rows[LOG_SOURCE])
    assert rows[LOG_SOURCE]["created_ts"] == "2021-02-03T04:05:06", dict(
        rows[LOG_SOURCE]
    )
    # 日志时刻不可解析 → 退回 metadata.last_interaction。
    assert rows[META_SOURCE]["created_source"] == "meta", dict(rows[META_SOURCE])
    assert rows[META_SOURCE]["created_ts"] == OLD_TIMESTAMP, dict(rows[META_SOURCE])
    # 三档都拿不到 → 不发明时间，这一行留给下一次回填。
    assert NO_TIME not in rows
    # 归档区同样补齐：live=False 不读日志，只用 metadata / 索引快照。
    assert rows[ARCHIVED_META]["created_source"] == "meta", dict(rows[ARCHIVED_META])
    assert rows[ARCHIVED_ENTRY_ONLY]["created_source"] == "meta", dict(
        rows[ARCHIVED_ENTRY_ONLY]
    )
    assert rows[ARCHIVED_ENTRY_ONLY]["model_id"] == MODEL, dict(
        rows[ARCHIVED_ENTRY_ONLY]
    )

    http = probe.driver_required.http
    archived = await http.request(
        "GET", "/api/usage", params={"group_by": "session", "session_id": ARCHIVED_META}
    )
    assert archived["totals"]["sessions"] == 0
    assert [row["key"] for row in archived["rows"]] == [ARCHIVED_META]

    _seed_live(probe, SECOND_ROUND, first_record={"ts": "2023-04-05T06:07:08"})
    await probe.restart_gateway()
    again = await _wait_for_rows(db_path, expected | {SECOND_ROUND})
    second = again.pop(SECOND_ROUND)
    assert second["created_source"] == "log", dict(second)
    assert {key: dict(row) for key, row in again.items()} == {
        key: dict(row) for key, row in rows.items()
    }
