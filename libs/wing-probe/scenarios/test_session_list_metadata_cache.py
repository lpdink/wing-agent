"""会话列表的 metadata 解析缓存：**写后立刻读得到**（缓存不得让写读脱节）。

被守的契约（``store/file.py`` 的 ``_load_metadata_at`` 缓存 + ``GET /api/session/list``）：

- 列表路径按 ``(mtime_ns, size, ino)`` 复用 ``json.loads`` 的结果（键 = 会话目录），
  每次 ``model_validate`` 出新对象——这里不测时间（性能口径不进 CI 门禁），只测
  **用户能看见的那一面**：任何一次写之后的下一次列表都必须看到新值；
- 写路径（``/api/session/tag`` → ``save_metadata``）与跨进程的外部改写（探针直接
  改盘上 ``metadata.json``——网关是另一个进程）**都**要让缓存失效；
- 这些都是 ``/api/session/list`` 上的纯读路径变化，响应形状零变化。

会话刻意先逐出（inactive）：在内存的会话行取 live agent，逐出后盘上 metadata 才
是唯一事实来源——缓存就是在这条路径上工作的。
"""

from __future__ import annotations

import json
from datetime import datetime

import pytest
from _session_helpers import evict_and_wait_inactive

from wing_probe import Probe, Turn

CACHE_MODEL = "probe/list-meta-cache"

HELLO = "hello metadata cache"


async def _tag(probe: Probe, session_id: str, **ops: list[str]) -> None:
    await probe.driver_required.http.request(
        "POST", "/api/session/tag", body={"session_id": session_id, **ops}
    )


async def _entry(probe: Probe, session_id: str) -> dict:
    payload = await probe.driver_required.http.request("GET", "/api/session/list")
    entries = {e["id"]: e for e in payload.get("sessions", [])}
    assert session_id in entries, sorted(entries)
    return entries[session_id]


def _rewrite_metadata(probe: Probe, session_id: str, *tags: str) -> None:
    """探针**直接**改盘上的 metadata.json（跨进程写入：绕开 ``save_metadata``）。"""
    path = probe.env.session_dir(session_id) / "metadata.json"
    record = json.loads(path.read_text(encoding="utf-8"))
    record["tags"] = list(tags)
    path.write_text(json.dumps(record, ensure_ascii=False), encoding="utf-8")


@pytest.mark.probe_env(models=[CACHE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_list_reflects_metadata_writes_immediately(probe: Probe) -> None:
    """打标 / 撤标 / 跨进程改盘：下一次 ``/api/session/list`` 立刻看到新值。

    WHEN 逐出会话 → 连续两次列表（预热解析缓存）→ ``/api/session/tag`` 加标 →
    再列表 → 撤标 → 再列表 → 探针直接改盘上的 metadata.json → 再列表
    THEN 每一步之后的列表都与写入一致（含 ``tag_meta`` 的加入时间），标签移除
    后不再回来；跨进程改写（mtime / size / ino 变）同样被看见。
    """
    probe.register(CACHE_MODEL, Turn.of(text="ok"))
    session = await probe.session(model=CACHE_MODEL)
    sid = session.session_id
    await session.chat(HELLO)
    await evict_and_wait_inactive(probe, sid)

    # 预热：同一份 metadata 被列表读两次（第二次起走缓存）。
    assert (await _entry(probe, sid))["tags"] == []
    assert (await _entry(probe, sid))["tags"] == []

    # 写路径失效：打标 → 下一次列表立刻可见（且带加入时间）。
    await _tag(probe, sid, add=["cache-hit"])
    entry = await _entry(probe, sid)
    assert entry["tags"] == ["cache-hit"], entry
    added_at = (entry.get("tag_meta") or {}).get("cache-hit", {}).get("added_at")
    assert isinstance(added_at, str) and added_at
    datetime.fromisoformat(added_at)  # 可解析即契约

    # 再读一次（缓存命中路径）仍然是同一个事实。
    assert (await _entry(probe, sid))["tags"] == ["cache-hit"]

    # 移除标签 → 立刻消失（不会从缓存里"复活"）。
    await _tag(probe, sid, remove=["cache-hit"])
    entry = await _entry(probe, sid)
    assert entry["tags"] == [], entry
    assert entry.get("tag_meta") in (None, {})

    # 跨进程改写：探针直接写盘（绕开 save_metadata，靠 stat 三元组失效）。
    _rewrite_metadata(probe, sid, "external-write")
    entry = await _entry(probe, sid)
    assert entry["tags"] == ["external-write"], entry
