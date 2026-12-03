"""工具结果面：未声明工具 / 工具内异常 / 结果截断（含落盘与落盘失败的降级）。

被守的语义（`agent/tool_executor.py` + `common/truncate.py`，全部由工具回执观测）：

- **未声明的工具**：模型调用不在本会话声明集里的工具 → 回执是
  ``Error: unknown tool: X, or you don't have permission to use it.``，工具**不执行**
  （零副作用）、轮次照常收尾；
- **工具内未预期异常**（模型传了错类型的参数）：``Error executing tool 'X': …``，
  一样是模型可见的失败回执，不炸整轮；
- **结果截断**（``tool_result_truncate``，HOT 域）：超过 ``max_length`` 的结果对**模型**
  变成 ``头 + [... [truncated, original length: N chars, <note>] + 尾``（头尾各
  ``keep_chars``），完整结果落到 ``$WING_HOME/core/tmp``；``max_length: null`` 关闭截断；
  落盘失败时标记里的提示降级为 ``full result could not be saved to disk.``，截断本身
  照旧（模型仍能拿到头尾）。**截断只作用模型侧**：WS 的 ``tool_call_result`` 事件
  仍带全文（前端要完整回执），所以这里断言的是落盘链 / 下一次请求里的 tool 消息。

断言面：事件时间线（工具回执）、workspace 文件（未执行）、``$WING_HOME/core/tmp`` 下的
完整结果文件、配置保存回执。
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
RESULT_MODEL = "probe/tools-result"

#: 大输出素材：单文件 40 行匹配，内容模式下全量结果 ≈ 1400 字符。
BIG_LINES = 40
BIG_LINE = "match-line-{index:02d}-abcdefghij"

TRUNCATION = {
    "tool_result_truncate": {"max_length": 200, "keep_chars": 40},
}
NO_TRUNCATION = {"tool_result_truncate": {"max_length": None}}


def _result(session: Session, call_id: str) -> Event:
    matches = [
        event
        for event in session.watch.events(type="tool_call_result")
        if event.data["tool_call_id"] == call_id
    ]
    assert len(matches) == 1, [event.data for event in matches]
    return matches[0]


async def _set_truncation(probe: Probe, patch: dict) -> None:
    """把 ``tool_result_truncate`` 写进配置（HOT：下一次工具回执就生效）。"""
    http: Any = probe.driver_required.http
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    document.update(patch)
    saved = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert saved["ok"] is True, saved


def _tool_message(probe: Probe, request_index: int) -> str:
    """第 ``request_index`` 次请求里那条 tool 消息的正文（模型实际看到的结果）。"""
    view = probe.context(RESULT_MODEL, index=request_index)
    tool_messages = [message for message in view.messages if message.role == "tool"]
    assert tool_messages, view.role_sequence()
    return tool_messages[-1].content


def _greppable(probe: Probe) -> str:
    """预置大输出文件，返回内容模式下 Grep 的**全量**结果（截断前的事实）。"""
    lines = [BIG_LINE.format(index=index) for index in range(BIG_LINES)]
    (probe.workspace / "big.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    return "\n".join(f"big.txt:{index + 1}:{line}" for index, line in enumerate(lines))


@pytest.mark.probe_env(models=[RESULT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_undeclared_tool_and_tool_exception_are_model_visible(
    probe: Probe,
) -> None:
    """未声明的工具不执行；工具内异常变成回执而不炸轮次。

    WHEN 会话只声明了 Read，剧本却调用 Write（未声明）与一个参数类型错掉的 Read
    THEN 前者得到 ``Error: unknown tool: Write, …``（文件确实没被创建），后者得到
    ``Error executing tool 'Read': …``；两条都是 `tool_success=false` 的回执，
    轮次照常收尾。
    """
    probe.register(
        RESULT_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Write",
                    {"path": "out.txt", "content": "should not exist"},
                    id="x_write",
                ),
                ToolCall("Read", {"path": "big.txt", "limit": "abc"}, id="x_bad_limit"),
            ]
        ),
        Turn.of(text="handled"),
    )
    session = await probe.session(model=RESULT_MODEL, tools=["Read"])

    await session.chat("call tools that cannot run")
    unknown = _result(session, "x_write")
    assert unknown.data["tool_success"] is False, unknown.data
    assert unknown.data["tool_result"] == (
        "Error: unknown tool: Write, or you don't have permission to use it."
    ), unknown.data
    probe.files.assert_missing("out.txt")

    broken = _result(session, "x_bad_limit")
    assert broken.data["tool_success"] is False, broken.data
    assert str(broken.data["tool_result"]).startswith(
        "Error executing tool 'Read': "
    ), broken.data
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[RESULT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_tool_result_truncation_keeps_head_tail_and_saves_full_text(
    probe: Probe,
) -> None:
    """截断：头尾各 keep_chars + 标记（含原长度与落盘路径），完整结果落进 $WING_HOME/core/tmp。

    WHEN ``tool_result_truncate.max_length`` 先设 null（关闭）再设 200（keep 40），
    两轮都用 content 模式 Grep 一个大文件
    THEN 关闭时回执是全量原文；开启后回执是 ``头(40) + 标记 + 尾(40)``，标记里带真实
    原长度与 ``full result saved to:`` 路径，且该文件逐字等于全量原文。
    """
    probe.register(
        RESULT_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Grep",
                    {
                        "pattern": "match-line",
                        "path": "big.txt",
                        "output_mode": "content",
                    },
                    id="g_full",
                )
            ]
        ),
        Turn.of(text="full"),
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Grep",
                    {
                        "pattern": "match-line",
                        "path": "big.txt",
                        "output_mode": "content",
                    },
                    id="g_cut",
                )
            ]
        ),
        Turn.of(text="cut"),
    )
    full_text = _greppable(probe)

    await _set_truncation(probe, NO_TRUNCATION)
    session = await probe.session(model=RESULT_MODEL, tools=["Grep"])
    await session.chat("search with truncation off")
    # 关闭截断：模型侧拿到的就是全文（下一次请求里的 tool 消息）。
    assert _tool_message(probe, 1) == full_text

    await _set_truncation(probe, TRUNCATION)
    await session.chat("search with truncation on")
    cut = _tool_message(probe, 3)
    head, tail = full_text[:40], full_text[-40:]
    assert cut.startswith(head), cut
    assert cut.endswith(tail), cut
    # 头尾之间只剩一行标记（头的 40 字符里含换行，不能按首个 \n 切）。
    marker = cut[len(head) + 1 : len(cut) - len(tail) - 1]
    assert marker.startswith(
        f"... [truncated, original length: {len(full_text)} chars, "
        "full result saved to: "
    ), marker
    assert marker.endswith(". Use Read tool to view it.]"), marker
    saved_path = Path(
        marker.split("full result saved to: ", 1)[1].rsplit(". Use Read", 1)[0]
    )
    assert saved_path.is_file(), saved_path
    assert saved_path.read_text(encoding="utf-8") == full_text
    assert saved_path.parent == probe.env.wing_home / "core" / "tmp", saved_path
    # 事件面不截断：前端拿到的是完整回执。
    assert _result(session, "g_cut").data["tool_result"] == full_text
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[RESULT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_truncation_degrades_when_the_temp_dir_is_unusable(probe: Probe) -> None:
    """``$WING_HOME/core/tmp`` 不可用（同名文件占位）：截断照做，落盘提示降级。

    WHEN ``tool_result_truncate`` 设成 200 / 40 且那个 tmp 目录被一个同名文件占住
    THEN 回执仍是头 + 标记 + 尾，标记里的提示是
    ``full result could not be saved to disk.``（模型知道完整结果不在盘上）。
    """
    probe.register(
        RESULT_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Grep",
                    {
                        "pattern": "match-line",
                        "path": "big.txt",
                        "output_mode": "content",
                    },
                    id="g_cut",
                )
            ]
        ),
        Turn.of(text="cut"),
    )
    full_text = _greppable(probe)
    await _set_truncation(probe, TRUNCATION)

    # 网关的 tmp 是 <WING_HOME>/core/tmp：同名文件让 mkdir 失败（真实降级形态）。
    (probe.env.wing_home / "core" / "tmp").write_text(
        "not a directory", encoding="utf-8"
    )

    session = await probe.session(model=RESULT_MODEL, tools=["Grep"])
    await session.chat("search without a usable temp dir")
    cut = _tool_message(probe, 1)
    assert cut.startswith(full_text[:40]), cut
    assert cut.endswith(full_text[-40:]), cut
    assert (
        f"... [truncated, original length: {len(full_text)} chars, "
        "full result could not be saved to disk.]"
    ) in cut, cut
    session.watch.assert_never("error")
