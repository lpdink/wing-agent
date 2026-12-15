"""内容检索（`GET /api/session/find`）：真网关 + 假 Provider，只走公开 HTTP。

被守的语义：

- **按内容找回会话**：一个词 → 命中的会话一行（id / 名字 / 状态 / 最新命中记录的
  时间与角色 / 命中条数 / 片段），id 直接可喂给 `wing tail` / `wing resume`；
- **同名不混**：两个会话的第一句话一字不差（会话名就是它——44% 的会话彼此同名），
  但内容不同：搜只属于其中一个的词只出那一行，搜共有的名字出两行、两行 id 不同；
- **两种截断分得开**：`limit` 只截返回行（`scanned.matched_sessions > len(hits)`），
  `truncated` 说的是扫描被命中上限中止；
- **已逐出的会话照样搜得到**（判据是**盘上的历史**，不是内存），`status` 如实说
  `inactive`，而且扫一遍**不会把会话水合回来**（列表里它仍是 `inactive`）；
- 错误口径：空 `q` / 词法非法的 `session` 400，未知 `session`（格式合法但盘上没有
  这份历史）404，`limit` 越界 422。
"""

from __future__ import annotations

import pytest
from _session_helpers import evict_and_wait_inactive

from wing_probe import DriverHttpError, Probe, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
MODEL = "probe/find-content"

#: 两个会话共有的第一句话——**会话名就是它**（名字撞车正是本功能要解决的事）。
SHARED_FIRST = "same first prompt so the session names collide"

#: 只出现在 alpha 里的稀有词。
NEEDLE = "zq-rare-needle-7c41"

#: 只出现在 beta 里的词。
BETA_MARK = "beta-own-topic-93ad"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_find_returns_sessions_by_content(probe: Probe) -> None:
    probe.register(MODEL, *[Turn.of(text=f"ack {index}") for index in range(8)])
    http = probe.driver_required.http

    # 两个同名会话（第一条 user 文本一字不差）。
    alpha = await probe.session(model=MODEL)
    beta = await probe.session(model=MODEL)
    await alpha.chat(SHARED_FIRST)
    await beta.chat(SHARED_FIRST)
    await alpha.chat(f"alpha carried the {NEEDLE} marker")
    await beta.chat(f"beta talks about {BETA_MARK} instead")
    # alpha 再提一次：count 数全部命中，不只数最新那一条。
    await alpha.chat(f"second {NEEDLE} mention, still alpha")

    found = await http.request("GET", "/api/session/find", params={"q": NEEDLE})

    assert found["query"] == NEEDLE, "回显去空白后的检索词"
    assert found["truncated"] is False, "两个会话远没到命中上限"
    assert found["scanned"]["sessions"] == 2
    assert found["scanned"]["sessions_total"] == 2
    assert found["scanned"]["matches"] == 2
    assert found["scanned"]["matched_sessions"] == 1
    assert found["scanned"]["skipped_lines"] == 0
    assert found["scanned"]["bytes"] > 0
    (row,) = found["hits"]
    assert row["session_id"] == alpha.session_id
    assert row["name"] == SHARED_FIRST
    assert row["status"] == "idle", "会话在内存里（订阅着）→ 取 live 状态"
    assert row["role"] == "user"
    assert row["count"] == 2
    assert NEEDLE in row["snippet"], row["snippet"]

    # 只属于另一个会话的词只出那一行——同名不混。
    other = await http.request("GET", "/api/session/find", params={"q": BETA_MARK})
    assert [hit["session_id"] for hit in other["hits"]] == [beta.session_id]

    # 搜共有的名字：两行、同一个 name、不同的 id（id 才是能粘去 tail/resume 的键）。
    shared = await http.request("GET", "/api/session/find", params={"q": SHARED_FIRST})
    assert shared["scanned"]["matched_sessions"] == 2
    assert {hit["session_id"] for hit in shared["hits"]} == {
        alpha.session_id,
        beta.session_id,
    }
    assert {hit["name"] for hit in shared["hits"]} == {SHARED_FIRST}
    # 倒序：最新命中记录的时间降序（beta 的最后一句晚于 alpha 的第一句，
    # 但 alpha 还有更晚的命中——这里只断言排序本身）。
    stamps = [hit["ts"] for hit in shared["hits"]]
    assert stamps == sorted(stamps, reverse=True), stamps

    # `limit` 只截返回行，不改变扫描：被截了多少写在 matched_sessions 里。
    limited = await http.request(
        "GET", "/api/session/find", params={"q": SHARED_FIRST, "limit": 1}
    )
    assert len(limited["hits"]) == 1
    assert limited["scanned"]["matched_sessions"] == 2
    assert limited["truncated"] is False, "被 limit 截 ≠ 扫描被上限中止"

    # `session`：把范围收敛到一个会话（`sessions_total == 1`）。
    only_beta = await http.request(
        "GET",
        "/api/session/find",
        params={"q": SHARED_FIRST, "session": beta.session_id},
    )
    assert [hit["session_id"] for hit in only_beta["hits"]] == [beta.session_id]
    assert only_beta["scanned"]["sessions_total"] == 1

    # 逐出之后仍然搜得到：判据是**盘上的历史**，不是内存。
    await evict_and_wait_inactive(probe, alpha.session_id)
    after = await http.request("GET", "/api/session/find", params={"q": NEEDLE})
    (evicted,) = after["hits"]
    assert evicted["session_id"] == alpha.session_id
    assert evicted["status"] == "inactive", "不在内存 → inactive（零水合）"
    assert evicted["count"] == 2

    # 扫一遍不会把会话水合回来：列表里它仍然是 inactive。
    listing = await http.list_sessions()
    statuses = {entry["id"]: entry["status"] for entry in listing["sessions"]}
    assert statuses[alpha.session_id] == "inactive", statuses


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_find_error_semantics(probe: Probe) -> None:
    """错误口径：词法非法 400、盘上没有这份历史 404、limit 越界 422。"""
    probe.register(MODEL, Turn.of(text="ack"))
    http = probe.driver_required.http
    session = await probe.session(model=MODEL)
    await session.chat(f"a line with {NEEDLE} inside")

    # 空 / 全空白的检索词 → 400（不是"搜到了 0 条"）。
    for blank in ("", "   "):
        with pytest.raises(DriverHttpError) as caught:
            await http.request("GET", "/api/session/find", params={"q": blank})
        assert caught.value.status == 400, blank

    # 词法非法的 session → 400（与 `?parent=` 同一套 id 闸门）。
    with pytest.raises(DriverHttpError) as caught:
        await http.request(
            "GET", "/api/session/find", params={"q": NEEDLE, "session": "../escape"}
        )
    assert caught.value.status == 400

    # 格式合法但盘上没有这份历史 → 404（查询主体写错了必须响，不静默空结果）。
    with pytest.raises(DriverHttpError) as caught:
        await http.request(
            "GET",
            "/api/session/find",
            params={"q": NEEDLE, "session": "20200101-000000-deadbeef"},
        )
    assert caught.value.status == 404

    # limit 越界 → 422（Query(ge=1, le=50)）。
    for limit in (0, 51):
        with pytest.raises(DriverHttpError) as caught:
            await http.request(
                "GET", "/api/session/find", params={"q": NEEDLE, "limit": limit}
            )
        assert caught.value.status == 422, limit

    # 正常形态仍然成立（上面那些拒绝不是一个坏端点造成的）。
    found = await http.request("GET", "/api/session/find", params={"q": NEEDLE})
    assert [hit["session_id"] for hit in found["hits"]] == [session.session_id]


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_an_archived_session_is_the_actionable_404(probe: Probe) -> None:
    """归档的会话不在 live 区（不搜归档）——回的是 404 + `session_archived`。

    这条链只有真网关走得通：错误码是 app 级异常处理器产出、CLI 据它给恢复提示
    （`crates/wing/tests/find_e2e.rs` 钉 CLI 那一半）。干巴巴的 `not_found` 会把
    "它还在，只是被归档了"说成"不存在"。
    """
    probe.register(MODEL, Turn.of(text="ack"))
    http = probe.driver_required.http
    session = await probe.session(model=MODEL)
    await session.chat(f"a line with {NEEDLE} inside")

    # 归档前搜得到（200）。
    found = await http.request("GET", "/api/session/find", params={"q": NEEDLE})
    assert [hit["session_id"] for hit in found["hits"]] == [session.session_id]

    # 归档要求会话不在内存、也没被订阅：先逐出。
    await evict_and_wait_inactive(probe, session.session_id)
    archived = await http.request(
        "POST", "/api/session/archive", body={"session_id": session.session_id}
    )
    assert archived["archived"] is True and archived["changed"] is True, archived

    # 归档区不参与内容检索：带 `--session` 找它 → 结构化的 404（不是空结果）。
    with pytest.raises(DriverHttpError) as caught:
        await http.request(
            "GET",
            "/api/session/find",
            params={"q": NEEDLE, "session": session.session_id},
        )
    assert caught.value.status == 404
    assert caught.value.call.response["error"] == "session_archived", (
        caught.value.call.response
    )

    # 不指定 session 时它自然也不在结果里（只搜 live 区）。
    after = await http.request("GET", "/api/session/find", params={"q": NEEDLE})
    assert after["hits"] == []
