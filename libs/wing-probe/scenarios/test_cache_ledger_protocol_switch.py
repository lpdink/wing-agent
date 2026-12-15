"""切协议（`/model` 换到另一协议的模型）后账本必须如实报前缀破碎。

缓存探针的 history 段记忆按 `(序列化协议, label)` 记（`schema.cache.SegmentMemo`）：
`history:<uuid>:<role>` 在 openai / anthropic 两个 serializer 里是**同一个 label**，
而 wire dict（`sha` / `chars`）逐条不同。所以「同一个会话换协议」这条路必须是
「全部重算 + 账本如实报 `prefix_broken`」，绝不能因为记忆层给出假的 `hit`。

本场景在真网关上走完整条链（gateway → agent → provider → 探针 → 账本）：

- 两轮 openai 协议模型：第 1 轮 `cold`，第 2 轮 `hit`（前缀延续）；
- `POST /api/session/update` 把会话切到 anthropic 协议的模型（`/model` 的同一条路：
  `Session.update_state` → `_apply_model` → `agent.set_model`，对协议没有限制）；
- 第 3 轮：账本必须报 `prefix_broken`（**不是** `hit`），分叉点落在协议序列化后第一个
  不同的段（`system:wire`），且这一轮打到的是另一条协议路径（`/v1/messages`）；
- 第 4 轮（仍在新协议上）：前缀重新延续 → `hit`（记忆层没有把新协议也钉死）。

唯一的数值来源是剧本给定的 usage；断言只写相对关系与 verdict 序列。
"""

from __future__ import annotations

from typing import Any

import pytest

from wing_probe import Probe, Turn, Usage

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
OPENAI_MODEL = "probe/switch-openai"
ANTHROPIC_MODEL = "probe/switch-anthropic"

#: 附加 provider 的名字（空协议 anthropic 的那一个）。
ALT_PROVIDER = "alt"

#: 每轮剧本给定的 usage（`prompt_tokens` 递增模拟真实对话的上下文增长）。
TURN_PROMPTS = (1000, 1200, 1400, 1600)

#: 端点 limit 取上界（`cache_ledger.MAX_CALLS` 同值）：四行全量进响应体。
FULL_LIMIT = 200


def _turn(text: str, prompt: int, *, cached: int = 0) -> Turn:
    """一轮剧本：正文 + 给定的 usage（`cached` 就是 provider 报的实际命中）。"""
    return Turn.of(
        text=text,
        usage=Usage(prompt_tokens=prompt, completion_tokens=5, cached_tokens=cached),
    )


async def _cache_report(probe: Probe, session_id: str) -> dict[str, Any]:
    payload = await probe.driver_required.http.request(
        "GET",
        "/api/session/cache",
        params={"session_id": session_id, "limit": FULL_LIMIT},
    )
    assert isinstance(payload, dict), payload
    assert payload.get("session_id") == session_id, payload
    return payload


async def _switch_model(probe: Probe, session_id: str, model_id: str) -> None:
    """`/model` 的服务端口径：`POST /api/session/update` 的 `model_id`。"""
    await probe.driver_required.http.request(
        "POST",
        "/api/session/update",
        body={"session_id": session_id, "model_id": model_id},
    )


@pytest.mark.probe_env(
    models=[OPENAI_MODEL],
    extra_providers=[
        {
            "name": ALT_PROVIDER,
            "protocol": "anthropic",
            "models": [{"name": ANTHROPIC_MODEL}],
        }
    ],
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_switching_protocol_mid_session_reports_a_broken_prefix(
    probe: Probe,
) -> None:
    """协议换了一半 → 前缀必然破碎；账本必须点名它，而不是报 `hit`。"""
    probe.register(
        OPENAI_MODEL,
        _turn("reply one", TURN_PROMPTS[0]),
        _turn("reply two", TURN_PROMPTS[1], cached=TURN_PROMPTS[0]),
    )
    probe.register(
        ANTHROPIC_MODEL,
        # 第 3 轮（切协议后的第一轮）：provider 报「上一轮的 prompt 全命中」也没用
        # ——判据是段摘要，协议一换，每一段的 sha 都变了。
        _turn("reply three", TURN_PROMPTS[2], cached=TURN_PROMPTS[1]),
        _turn("reply four", TURN_PROMPTS[3], cached=TURN_PROMPTS[2]),
    )
    session = await probe.session(model=OPENAI_MODEL)
    await session.chat("alpha")
    await session.chat("beta")

    await _switch_model(probe, session.session_id, ANTHROPIC_MODEL)
    await session.chat("gamma")
    await session.chat("delta")

    report = await _cache_report(probe, session.session_id)
    calls = report["calls"]  # 新→旧
    assert len(calls) == 4, f"四轮对话四次调用: {calls}"
    ordered = list(reversed(calls))  # 旧→新

    assert [call["model"] for call in ordered] == [
        OPENAI_MODEL,
        OPENAI_MODEL,
        ANTHROPIC_MODEL,
        ANTHROPIC_MODEL,
    ], ordered
    assert [call["verdict"] for call in ordered] == [
        "cold",
        "hit",
        "prefix_broken",
        "hit",
    ], (
        "切协议后的第一轮必须报 prefix_broken（不是假 hit）；"
        f"新协议上继续跑一轮又该回到 hit: {ordered}"
    )
    assert ordered[2]["expected"] is None, (
        f"前缀破碎就没有理论水位（expected 必须 null）: {ordered[2]}"
    )

    forks = report["forks"]
    assert len(forks) == 1, f"四轮里只有切协议那一轮该有分叉行: {forks}"
    fork = forks[0]
    assert fork["kind"] == "modify", fork
    assert fork["label"] == "system:wire", (
        "分叉点必须在协议序列化的第一个不同段（system 载荷）——"
        f"它排在所有 history 段之前: {fork}"
    )
    assert fork["index"] == 1, "system:base 之后紧接着就是 system:wire（第 2 段）"
    # 分叉点之后的**每一段**都算受影响：system:wire 自己 + 全部 tools 段 + 参照调用
    # 的 3 条 history 段（alpha / reply one / beta）——协议换了，没有一段能沿用。
    assert fork["segments_affected"] == len(probe.env.tools) + 1 + 3, fork
    assert fork["blame"] == "composition" and fork["avoidable"] is False, (
        f"分叉点落在 system:wire（组合面），不归到外部文件: {fork}"
    )

    # 协议真的换了：第 3/4 轮打到 anthropic 的 `/v1/messages`，前两轮是 chat/completions。
    for index in range(2):
        assert probe.request(ANTHROPIC_MODEL, index).path.endswith("/v1/messages"), (
            "切协议后的调用必须走 anthropic 的 /v1/messages",
            probe.request(ANTHROPIC_MODEL, index).path,
        )
    assert probe.request(OPENAI_MODEL, 0).path.endswith("/v1/chat/completions")
