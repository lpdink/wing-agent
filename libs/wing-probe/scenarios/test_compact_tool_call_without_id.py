"""非流式解析容错场景：上游漏 ``id`` 的 tool_call 不该压不动。

被守的语义（`provider/openai/provider.py::_generate_sync` +
`provider/anthropic/provider.py::_generate_sync`）：缺字段 / 显式 null 折成空串与
空对象，解析里不抛——压缩是全仓唯一的非流式调用（`compaction.py` 的 `stream=False`），
上游回一个没有 `id` 的 tool_call 不该让整次压缩作废。

两条协议各一个场景：`omit_id` 同时作用在 OpenAI 的 `message.tool_calls[]` 与
Anthropic 的 `tool_use` 块上。

确定性来源：`@pytest.mark.probe_env` 声明场景私有 model，剧本第三轮就是那次压缩
响应——同时带 ``<summary>``（压缩成功）与一个 `omit_id` 的 tool_call（漏字段形态）。

反面：解析一抛异常，`with_retry(retry_on=None)` 会把剧本吃空（第 2 次起收到 5xx），
压缩既不成功、请求数也不是 1。
"""

from __future__ import annotations

import pytest

from _compact_metrics import assert_compaction_delta, compaction_metrics

from wing_probe import Probe, Session, ToolCall, Turn, compact_node_text

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
MISSING_ID_MODEL = "probe/compact-tool-call-without-id"
ANTHROPIC_MODEL = "probe/compact-tool-call-without-id-anthropic"

#: Anthropic 协议（`provider_extra` 覆盖 provider 条目）。
ANTHROPIC = {"protocol": "anthropic"}

#: 摘要产物（与 `scenarios/test_compact.py` 同锚点）。
SUMMARY_TEXT = "Task: answer the user. State: two turns done. Next: continue."
COMPACT_CONTENT = compact_node_text(SUMMARY_TEXT, last_user="beta")


async def _assert_compacted_in_one_call(
    probe: Probe, model: str, session: Session
) -> None:
    """压缩成功（摘要节点入链）且**只有一个**非流式请求。"""
    before = await compaction_metrics(probe)
    response = await session.compact()
    assert_compaction_delta(
        before,
        await compaction_metrics(probe),
        mode="manual",
        started=1,
        generation="generated",
        output_format="tool_attempted",
        disposition="applied",
    )
    await session.watch.expect("compact_done", within=15)

    assert response == {"ok": True, "original_tokens": 0, "compressed_tokens": 0}, (
        response
    )
    after = probe.history(session)
    assert after.messages()[0]["content"] == COMPACT_CONTENT, after.describe()
    assert [event["type"] for event in after.events()] == ["compact_done"], (
        after.describe()
    )
    after.assert_chain_invariants()

    compact_calls = [r for r in probe.requests_for(model) if not r.stream]
    assert len(compact_calls) == 1, probe.requests.summary()


def _script() -> tuple[Turn, ...]:
    """两轮对话 + 那次压缩响应（摘要正文 + 漏 ``id`` 的 tool_call）。"""
    return (
        Turn.of(text="reply one"),
        Turn.of(text="reply two"),
        Turn.of(
            text=f"<summary>{SUMMARY_TEXT}</summary>",
            tool_calls=[ToolCall("Bash", {"command": "ls"}, omit_id=True)],
        ),
    )


@pytest.mark.probe_env(models=[MISSING_ID_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_compact_survives_a_tool_call_without_an_id(probe: Probe) -> None:
    """OpenAI 协议：漏 `id` 的 tool_call 不打断压缩（一次调用、一次成功）。

    WHEN 压缩响应（非流式）同时带 ``<summary>`` 与一个 wire 上没有 ``id`` 的
    tool_call
    THEN 压缩照常成功（摘要节点入链）、**只有一个**非流式请求——既没有
    `KeyError` 崩，也没有把确定性解析错当抖动重投。
    """
    probe.register(MISSING_ID_MODEL, *_script())
    session = await probe.session(model=MISSING_ID_MODEL)
    await session.chat("alpha")
    await session.chat("beta")

    await _assert_compacted_in_one_call(probe, MISSING_ID_MODEL, session)


@pytest.mark.probe_env(models=[ANTHROPIC_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_anthropic_compact_survives_a_tool_use_without_an_id(
    probe: Probe,
) -> None:
    """Anthropic 协议：同一条判据，`tool_use` 块漏 `id` 不打断压缩。"""
    probe.register(ANTHROPIC_MODEL, *_script())
    session = await probe.session(model=ANTHROPIC_MODEL)
    await session.chat("alpha")
    await session.chat("beta")

    await _assert_compacted_in_one_call(probe, ANTHROPIC_MODEL, session)
    assert [r.path for r in probe.requests_for(ANTHROPIC_MODEL)].count(
        "/v1/messages"
    ) == 3, probe.requests.summary()
