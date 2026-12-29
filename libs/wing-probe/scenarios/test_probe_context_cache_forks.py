"""缓存账本的**归因分支**：分叉的 kind / label / blame / avoidable 各走一次。

`test_cache_ledger.py` 钉住的是口径（理论命中率、块粒度容差、provider 欠兑现、
隔离与重启）；本文件钉的是**归因表剩下的格子**——每一种"前缀怎么碎的"都必须
被点名到可行动的那一类，否则账本只会出现一堆「prefix_broken」：

| 场景 | 分叉事实 |
|---|---|
| `test_added_and_removed_skill_forks_are_external` | 新增 SKILL.md → `kind="insert"`；删掉它 → `kind="remove"` 且 label 是被删的那个段；两者 `blame="external"` + `avoidable=true`，`detail.path` 指回 skill 目录 |
| `test_rewind_after_compaction_blames_the_compaction` | 测试会话逐出并恢复压缩前快照后，在窗口内 rewind：历史段重新成为前缀 → 分叉落在 `history:` 段上，`blame="compact"`（不是笼统的 composition），`avoidable=false` |
| `test_template_switch_forks_the_system_composition` | 切模板（system prompt 变、消息历史不变）→ 分叉落在 `system:` 段上，`blame="composition"`、`avoidable=false` |
| `test_forks_and_calls_are_capped_by_the_limit_but_summary_is_whole` | `limit` 只截 `forks` / `calls` 两个列表；`summary` 永远覆盖整本账本 |
| `test_unavailable_ledger_database_degrades_without_breaking_turns` | `wing.db` 打不开：记账返回 None（不发明归因）、端点回 200 空账本、轮次照常收尾 |

数值纪律与既有场景一致：usage 由剧本给定，断言只写相对关系与**归因字段**，
不硬编码 token 数。
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest
from _session_helpers import evict

from wing_probe import COMPACT_PREFIX, DriverHttpError, Probe, Turn, Usage

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
SKILL_MODEL = "probe/cache-forks-skill"
REWIND_MODEL = "probe/cache-forks-rewind"
TEMPLATE_MODEL = "probe/cache-forks-template"
DEGRADED_MODEL = "probe/cache-forks-degraded"

#: 端点 limit 上界（与 `CacheLedger.report` 的 `MAX_CALLS` 同量级）。
FULL_LIMIT = 200

SKILLS_PATTERN = "skills/**/SKILL.md"

#: 第二个 agent 模板（切模板场景）：system prompt 与默认模板明显不同。
ALT_AGENT = "alt"

SKILL_BODY = "---\nname: {name}\ndescription: {description}\n---\n# {name}\n"


def _usage(prompt: int, cached: int = 0) -> Usage:
    """一轮的服务端口径（`cached` 是 provider 报的实际命中）。"""
    return Usage(prompt_tokens=prompt, completion_tokens=5, cached_tokens=cached)


async def _cache(probe: Probe, session_id: str, *, limit: int = FULL_LIMIT) -> dict:
    """`GET /api/session/cache`（账本唯一读口）。"""
    payload = await probe.driver_required.http.request(
        "GET", "/api/session/cache", params={"session_id": session_id, "limit": limit}
    )
    assert isinstance(payload, dict), payload
    return payload


async def _reload(http: Any) -> dict:
    """`POST /api/system/reload`：skills & rules 热重载（文件变化才生效）。"""
    receipt = await http.reload()
    item = {entry["name"]: entry for entry in receipt["results"]}["skills & rules"]
    assert item["ok"] is True, receipt
    return receipt


async def _set_agent_lists(http: Any, *, skills: list[str]) -> dict:
    """经 Setting API 设默认模板的 skills pattern（NEXT_SESSION 域）。"""
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    agent = [entry for entry in document["agents"] if entry.get("name") == "default"]
    assert len(agent) == 1, document["agents"]
    agent[0]["skills"] = list(skills)
    receipt = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert receipt["ok"] is True, receipt
    return receipt


def _write_skill(
    workspace: Path, directory: str, *, name: str, description: str
) -> str:
    """写一份 SKILL.md，返回 skill 目录（账本 `src.path` 的口径）。"""
    target = workspace / "skills" / directory
    target.mkdir(parents=True, exist_ok=True)
    (target / "SKILL.md").write_text(
        SKILL_BODY.format(name=name, description=description), encoding="utf-8"
    )
    return str(target)


def _fork_of(report: dict, *, label_prefix: str) -> dict[str, Any]:
    """在 `report["forks"]` 里挑第一条 label 命中前缀的分叉（找不到时带现场）。"""
    for fork in report["forks"]:
        if str(fork.get("label", "")).startswith(label_prefix):
            return fork
    pytest.fail(f"no fork with label prefix {label_prefix!r}: {report['forks']}")


@pytest.mark.probe_env(models=[SKILL_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_added_and_removed_skill_forks_are_external(probe: Probe) -> None:
    """skills 段的增 / 删各产生一条 `external` 分叉，并指回被改的那份文件。

    WHEN 会话按 `skills/**/SKILL.md` 加载到 `alpha`，跑两轮（第二轮命中整段前缀）；
    随后①新增 `beta/SKILL.md` + reload → 下一轮；②删掉 `beta/SKILL.md` + reload →
    再下一轮
    THEN ① 的分叉 `kind="insert"`、label 是 `skills:beta`、`detail.path` 是 beta
    的目录；② 的分叉 `kind="remove"`、label 仍是 `skills:beta`（被删的那个段），
    `detail` 取自上一份快照（`mtime` / `size` 非空）。两条都是
    `blame="external"` + `avoidable=true`——这是"我能避免"的那一格。
    """
    probe.register(
        SKILL_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
        Turn.of(text="reply two", usage=_usage(1200, cached=1000)),
        Turn.of(text="reply three", usage=_usage(1400)),
        Turn.of(text="reply four", usage=_usage(1600)),
    )
    http = probe.driver_required.http
    alpha_dir = _write_skill(
        probe.workspace, "alpha", name="alpha", description="first"
    )
    assert alpha_dir.endswith("/skills/alpha"), alpha_dir
    # pattern 是 NEXT_SESSION 域：会话必须在保存之后才建，否则拿不到它。
    await _set_agent_lists(http, skills=[SKILLS_PATTERN])
    session = await probe.session(model=SKILL_MODEL)

    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data
    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data
    baseline = await _cache(probe, session.session_id)
    assert baseline["forks"] == [], baseline["forks"]
    assert baseline["calls"][0]["verdict"] == "hit", baseline["calls"][0]

    # ① 新增一个 skill：skills 段多了一条 → insert。
    beta_dir = _write_skill(probe.workspace, "beta", name="beta", description="second")
    await _reload(http)
    third = await session.chat("gamma")
    assert third.data["subtype"] == "success", third.data

    report = await _cache(probe, session.session_id)
    inserted = _fork_of(report, label_prefix="skills:beta")
    assert inserted["kind"] == "insert", inserted
    assert inserted["blame"] == "external", inserted
    assert inserted["avoidable"] is True, inserted
    assert inserted["detail"]["path"] == beta_dir, inserted
    assert inserted["verdict"] == "prefix_broken", inserted
    assert inserted["tokens_lost"] is None, (
        f"新段插入时没有可用的参照前缀（ref 为空）→ tokens_lost 必须是 null: {inserted}"
    )
    assert inserted["segments_affected"] >= 1, inserted

    # ② 删掉它：该段消失 → remove，label 仍点名被删的那个段。
    (probe.workspace / "skills" / "beta" / "SKILL.md").unlink()
    await _reload(http)
    fourth = await session.chat("delta")
    assert fourth.data["subtype"] == "success", fourth.data

    report = await _cache(probe, session.session_id)
    removed = _fork_of(report, label_prefix="skills:beta")
    assert removed["kind"] == "remove", removed
    assert removed["blame"] == "external", removed
    assert removed["avoidable"] is True, removed
    # detail 来自上一份分段快照（被删的段自己不再有 src 可说）。
    assert removed["detail"]["path"] == beta_dir, removed
    assert removed["detail"]["size"] is not None, removed
    assert removed["detail"]["mtime"] is not None, removed
    assert removed["detail"]["sha_before"] is not None, removed
    assert removed["detail"]["sha_after"] not in (
        None,
        removed["detail"]["sha_before"],
    ), (
        f"同一下标上换了段：sha_after 是顶替它的那一段（不是 null，也不等于旧 sha）: {removed}"
    )

    # 账本自洽：每条分叉都是某条调用的事实（verdict 与 calls 同源）。
    by_ts = {call["ts"]: call for call in report["calls"]}
    for fork in report["forks"]:
        assert by_ts[fork["ts"]]["verdict"] == fork["verdict"], fork
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[REWIND_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_rewind_after_compaction_blames_the_compaction(probe: Probe) -> None:
    """在恢复的窗口内重用第一轮前缀，账本仍能识别中间的压缩调用。"""
    probe.register(
        REWIND_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
        Turn.of(text="reply two", usage=_usage(1200)),
        Turn.of(text="reply three", usage=_usage(1400)),
        # 手动压缩（非流式）。
        Turn.of(text="<summary>three turns folded</summary>", usage=_usage(1500)),
        Turn.of(text="reply four", usage=_usage(1600)),
        Turn.of(text="reply five", usage=_usage(1800)),
    )
    session = await probe.session(model=REWIND_MODEL)

    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data
    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data
    third = await session.chat("gamma")
    assert third.data["subtype"] == "success", third.data

    history = session.session_dir / "history.jsonl"
    prefix = history.read_bytes()
    beta_uuid = probe.history(session).messages()[2]["uuid"]
    receipt = await session.compact()
    assert receipt["ok"] is True, receipt

    fourth = await session.chat("delta")
    assert fourth.data["subtype"] == "success", fourth.data

    with pytest.raises(DriverHttpError) as expired:
        await session.rewind(beta_uuid)
    assert expired.value.status == 400
    assert probe.history(session).messages()[0]["content"].startswith(COMPACT_PREFIX)

    # 只恢复已逐出的合成会话日志，保留真实调用账本。旧前缀须重新成为活动窗口才能回退。
    await evict(probe, session.session_id)
    history.write_bytes(prefix)
    session = await probe.resume(session.session_id)
    await session.driver.http.subscribe(session.session_id, session.driver.client_id)
    assert beta_uuid in [row["uuid"] for row in (await session.branches())["targets"]]
    rewind = await session.rewind(beta_uuid)
    assert rewind["ok"] is True, rewind
    after_rewind = probe.history(session)
    after_rewind.assert_chain_invariants()
    assert all(
        not (record.get("content") or "").startswith(COMPACT_PREFIX)
        for record in after_rewind.active_chain()
    ), after_rewind.describe()

    fifth = await session.chat("epsilon")
    assert fifth.data["subtype"] == "success", fifth.data

    report = await _cache(probe, session.session_id)
    fork = _fork_of(report, label_prefix="history:")
    assert fork["blame"] == "compact", (
        f"压缩之后重放旧前缀：账本必须点名那次压缩: {json.dumps(report, ensure_ascii=False)}"
    )
    assert fork["avoidable"] is False, fork
    assert fork["verdict"] == "prefix_broken", fork
    assert isinstance(fork["tokens_lost"], int), (
        f"有参照前缀（第一轮）时 tokens_lost 必须是整数估算: {fork}"
    )
    assert fork["tokens_lost"] >= 0, fork
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[TEMPLATE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_template_switch_forks_the_system_composition(probe: Probe) -> None:
    """切模板（system prompt 变、消息历史不动）→ 分叉落在 `system:` 段上。

    WHEN 会话跑一轮后 `POST /api/session/update` 把 agent 切到第二个模板
    THEN 下一轮请求的 system 段变了、消息前缀没变 → 分叉 label 以 `system:` 开头，
    `blame="composition"`、`avoidable=false`（组合变化不是"我改了文件"，也不是
    provider 欠账）；链上的历史一条不少（切模板保留消息）。
    """
    probe.register(
        TEMPLATE_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
        Turn.of(text="reply two", usage=_usage(1200)),
    )
    session = await probe.session(model=TEMPLATE_MODEL)
    http = probe.driver_required.http

    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    document["agents"].append(
        {
            "name": ALT_AGENT,
            "model": TEMPLATE_MODEL,
            "system_prompt": "You are the alternate template.",
            "tools": ["Bash"],
        }
    )
    saved = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert saved["ok"] is True, saved

    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data
    before_messages = [message["uuid"] for message in probe.history(session).messages()]
    await _set_template(http, session.session_id, ALT_AGENT)

    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data
    after = probe.history(session)
    assert [message["uuid"] for message in after.messages()][
        : len(before_messages)
    ] == (before_messages), after.describe()

    report = await _cache(probe, session.session_id)
    fork = _fork_of(report, label_prefix="system:")
    assert fork["blame"] == "composition", fork
    assert fork["avoidable"] is False, fork
    assert fork["verdict"] == "prefix_broken", fork
    session.watch.assert_never("error")


async def _set_template(http: Any, session_id: str, agent: str) -> dict:
    """`POST /api/session/update` 的 `agent` 字段（模板切换的唯一入口）。"""
    payload = await http.update_session(session_id, agent=agent)
    assert payload == {"ok": True}, payload
    return payload


@pytest.mark.probe_env(models=[SKILL_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_forks_and_calls_are_capped_by_the_limit_but_summary_is_whole(
    probe: Probe,
) -> None:
    """`limit` 只截 `forks` / `calls` 两个列表；`summary` 覆盖整本账本。

    WHEN 账本里已有两次分叉（加 skill / 删 skill）与四条调用
    THEN `limit=1` 时两个列表各只有一条（新→旧的第一条），而 `summary.calls == 4`
    且三个 rate 按**全量**算；`limit=200` 时列表恢复全量。
    """
    probe.register(
        SKILL_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
        Turn.of(text="reply two", usage=_usage(1200)),
        Turn.of(text="reply three", usage=_usage(1400)),
        Turn.of(text="reply four", usage=_usage(1600)),
    )
    http = probe.driver_required.http
    _write_skill(probe.workspace, "alpha", name="alpha", description="first")
    await _set_agent_lists(http, skills=[SKILLS_PATTERN])
    session = await probe.session(model=SKILL_MODEL)
    for text in ("alpha", "beta"):
        result = await session.chat(text)
        assert result.data["subtype"] == "success", result.data

    _write_skill(probe.workspace, "beta", name="beta", description="second")
    await _reload(http)
    result = await session.chat("gamma")
    assert result.data["subtype"] == "success", result.data
    (probe.workspace / "skills" / "beta" / "SKILL.md").unlink()
    await _reload(http)
    result = await session.chat("delta")
    assert result.data["subtype"] == "success", result.data

    full = await _cache(probe, session.session_id)
    assert len(full["forks"]) == 2, full["forks"]
    assert len(full["calls"]) == 4, full["calls"]

    capped = await _cache(probe, session.session_id, limit=1)
    assert len(capped["forks"]) == 1, capped["forks"]
    assert len(capped["calls"]) == 1, capped["calls"]
    assert capped["forks"][0] == full["forks"][0], (capped["forks"], full["forks"])
    assert capped["calls"][0] == full["calls"][0], (capped["calls"], full["calls"])
    assert capped["summary"] == full["summary"], (
        f"summary 永远覆盖整本账本（limit 只截列表）: {capped['summary']} vs {full['summary']}"
    )
    assert capped["summary"]["calls"] == 4, capped["summary"]

    # 不存在的会话：200 + 空账本（不 404），summary 全 0。
    ghost = await _cache(probe, "00000000-0000-4000-8000-000000000000")
    assert ghost["forks"] == [], ghost
    assert ghost["calls"] == [], ghost
    assert ghost["summary"]["calls"] == 0, ghost["summary"]
    assert ghost["summary"]["theory_rate"] is None, ghost["summary"]
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[DEGRADED_MODEL], pre_start_dirs=["core/wing.db"])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_unavailable_ledger_database_degrades_without_breaking_turns(
    probe: Probe,
) -> None:
    """`wing.db` 打不开时账本整体降级：轮次照常、直播字段不发明归因、端点回空账本。

    WHEN `$WING_HOME/core/wing.db` 是一个目录（sqlite 打不开，进程降级启动）
    THEN ① 两轮对话都成功收尾；② `llm_call_metrics` 的缓存直播字段是"没有归因"
    （`cache_verdict` 空 / `cache_expected_tokens` 为 null），不是编造的值；
    ③ `GET /api/session/cache` 回 200 + 空账本。
    """
    probe.register(
        DEGRADED_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
        Turn.of(text="reply two", usage=_usage(1200, cached=1000)),
    )
    session = await probe.session(model=DEGRADED_MODEL)

    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data
    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data

    metrics = session.watch.events(type="llm_call_metrics")
    assert len(metrics) == 2, [event.raw for event in metrics]
    for event in metrics:
        assert event.data.get("cache_verdict") in (None, ""), event.raw
        assert event.data.get("cache_expected_tokens") is None, event.raw
        assert event.data.get("cache_diverged") in (None, ""), event.raw

    report = await _cache(probe, session.session_id)
    assert report["forks"] == [], report
    assert report["calls"] == [], report
    assert report["summary"]["calls"] == 0, report["summary"]
    session.watch.assert_never("error")
