"""非流式解析容错场景：上游漏 ``id`` 的 tool_call 不该压不动。

被守的语义（`provider/openai/provider.py::_generate_sync` +
`provider/anthropic/provider.py::_generate_sync`）:

- 压缩是**全仓唯一的非流式调用**（`compaction.py` 的 `stream=False`）——解析路径
  与主链路（流式）是两条代码。流式早就按"缺字段 = 空串"兜住（`tc.get("id")` +
  `PendingCall.id = ""`），非流式此前是**裸取** `tc["id"]` / `tc["function"]["name"]`
  → 上游回一个没有 `id` 的 tool_call 就是 `KeyError('id')`；
- `KeyError` 被 `with_retry(retry_on=None)` 当成抖动：2026-12-14 的日志里同一条
  解析错被重试 11 次、17 分钟、~470 万 prompt token，压缩一次都没做成，最后只留
  一行 `Background compact failed: 'id'`（见 `libs/core/wing/context/manager.py`
  在失败分支补上的异常类型 + traceback）。

确定性来源：`@pytest.mark.probe_env` 声明场景私有 model，剧本第三轮就是那次压缩
响应——同时带 ``<summary>``（压缩成功）与一个 `omit_id` 的 tool_call（漏字段形态）。

**反面**（修之前会怎样）：同一个剧本下压缩请求抛 `KeyError('id')`，`with_retry`
把剧本一路吃空（第 2 次起收到 5xx），压缩既不成功、请求数也不是 1。
"""

from __future__ import annotations

import pytest

from wing_probe import Probe, ToolCall, Turn, compact_node_text

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
MISSING_ID_MODEL = "probe/compact-tool-call-without-id"

#: 摘要产物（与 `scenarios/test_compact.py` 同锚点）。
SUMMARY_TEXT = "Task: answer the user. State: two turns done. Next: continue."
COMPACT_CONTENT = compact_node_text(SUMMARY_TEXT, last_user="beta")


@pytest.mark.probe_env(models=[MISSING_ID_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_compact_survives_a_tool_call_without_an_id(probe: Probe) -> None:
    """漏 `id` 的 tool_call 不打断压缩（一次调用、一次成功）。

    WHEN 压缩响应（非流式）同时带 ``<summary>`` 与一个 wire 上没有 ``id`` 的
    tool_call
    THEN 压缩照常成功（摘要节点入链）、**只有一个**非流式请求——既没有
    `KeyError` 崩，也没有把确定性解析错当抖动重投。
    """
    probe.register(
        MISSING_ID_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text="reply two"),
        Turn.of(
            text=f"<summary>{SUMMARY_TEXT}</summary>",
            tool_calls=[ToolCall("Bash", {"command": "ls"}, omit_id=True)],
        ),
    )
    session = await probe.session(model=MISSING_ID_MODEL)
    await session.chat("alpha")
    await session.chat("beta")

    response = await session.compact()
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

    compact_calls = [r for r in probe.requests_for(MISSING_ID_MODEL) if not r.stream]
    assert len(compact_calls) == 1, probe.requests.summary()
