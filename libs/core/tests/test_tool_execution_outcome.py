"""工具结果的成功位（``Message.tool_success``）：写点、落盘对称、不进请求体。

成功位是**落盘的审计事实**（消费方要在水合 / 重启之后仍然知道"这次调用成功了
吗"）：三态 = ``True`` 成功 / ``False`` 失败或未执行 / ``None`` 未知（该键缺席
的旧记录）。

本文件钉四件事：
1. 三个终态由执行器写对（真 Read 成功、真 Read 失败、未知工具）；
2. 落盘 / 读回对称：``None`` 不写（旧记录自然读回 ``None``），``True`` /
   ``False`` 照写；
3. 该字段绝不进任何 LLM 请求体（user / assistant / tool 三类消息 × 两条协议）；
4. 中断合成结果算"未执行"→ ``False``。

"参数非法"与"执行外壳兜底"两个写点由既有用例断言（test_malformed_tool_args.py
与 test_tool_executor_edges.py 已在跑那两条分支）。
"""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
from typing import Any

import pytest

from _support import (
    RecordingSink,
    anthropic_provider,
    make_tool,
    openai_provider,
)
from wing.agent.tool_executor import (
    INTERRUPTED_RESULT,
    InterruptedToolResults,
    ToolExecutor,
)
from wing.chain import TrackedList
from wing.schema import Message, TextBlock, Tool, ToolCall, ToolUseBlock
from wing.store.memory import MemoryMessageLog
from wing.tools.builtin.read import read_file


def _read_tool() -> Tool:
    """真 Read 工具（ctx 缺省：相对路径按进程 cwd 解析，用例只用绝对路径）。"""

    async def read(path: str) -> str:
        return await read_file(path=path, ctx=None)

    return make_tool("Read", read)


# ── 三个终态（写点） ──────────────────────────────────────────


@pytest.mark.asyncio
async def test_tool_records_carry_the_success_bit(tmp_path: Path) -> None:
    """成功 Read / 失败 Read（不存在的路径）/ 未知工具 → True / False / False。"""
    present = tmp_path / "present.txt"
    present.write_text("hello\n", encoding="utf-8")
    missing = tmp_path / "missing.txt"

    sink = RecordingSink()
    executor = ToolExecutor(sink)  # ty: ignore[invalid-argument-type]
    executor.set_tools({"Read": _read_tool()})

    results = await executor.execute(
        [
            ToolCall(id="ok", name="Read", arguments={"path": str(present)}),
            ToolCall(id="missing", name="Read", arguments={"path": str(missing)}),
            ToolCall(id="unknown", name="Fly", arguments={}),
        ],
        "m",
    )

    assert [m.role for m in results] == ["tool", "tool", "tool"]
    assert [m.tool_success for m in results] == [True, False, False]
    # 落盘位与直播事件同源（这三个终态里由同一个值产出，不存在两套判定）。
    # 按调用 id 比、不按完成顺序：工具调用是并发跑的，Read 的扫描现在经
    # ``asyncio.to_thread``（提案 p-20），先发起的那次不再是先完成的那次。
    assert {event["id"]: event["success"] for event in sink.finished} == {
        "ok": True,
        "missing": False,
        "unknown": False,
    }
    # 失败确实是工具自己报的错，不是执行外壳兜底出来的
    missing_result = results[1].content or ""
    assert missing_result.startswith("read_file:"), missing_result
    assert str(missing) in missing_result, missing_result
    assert "unknown tool: Fly" in (results[2].content or ""), results[2].content


# ── 落盘 / 读回对称 ───────────────────────────────────────────


def test_record_without_the_key_reads_back_unknown() -> None:
    """老记录（无该键）读出 None，且不会凭空写回一个 null。"""
    legacy = {"role": "tool", "content": "ok", "tool_call_id": "c1", "uuid": "u1"}

    message = Message.model_validate(legacy)

    assert message.tool_success is None
    assert "tool_success" not in message.dump_for_history()


def test_success_bit_round_trips_through_the_log() -> None:
    """True / False 落盘、读回不变；None 落盘即缺席（null 不写）。"""
    log = MemoryMessageLog()
    chain: TrackedList[Any] = TrackedList(log)
    chain.append(
        Message(role="tool", content="ok", tool_call_id="c1", tool_success=True)
    )
    chain.append(
        Message(role="tool", content="boom", tool_call_id="c2", tool_success=False)
    )
    chain.append(Message(role="tool", content="legacy", tool_call_id="c3"))

    records = list(log.iter_all())
    assert [record.get("tool_success") for record in records] == [True, False, None]
    assert "tool_success" in records[1] and records[1]["tool_success"] is False

    reloaded = TrackedList.load(log, Message)
    assert [m.tool_success for m in reloaded] == [True, False, None]


# ── 绝不能进请求体 ────────────────────────────────────────────


def test_audit_bit_never_reaches_a_request_body(_isolate_config: Any) -> None:
    """三类消息即便携带该字段，两条协议的请求体里都看不到它。"""
    messages = [
        Message(role="user", content="hi", tool_success=False),
        Message(
            role="assistant",
            content_blocks=[
                TextBlock(text="reading"),
                ToolUseBlock(id="c1", name="Read", input={}),
            ],
            tool_success=False,
        ),
        Message(role="tool", content="result", tool_call_id="c1", tool_success=True),
    ]

    for message in messages:
        assert "tool_success" not in message.to_openai()

    openai_body = openai_provider("p")._serialize_messages(messages, "gpt-4")
    assert {m["role"] for m in openai_body} == {"user", "assistant", "tool"}
    assert "tool_success" not in json.dumps(openai_body, ensure_ascii=False)

    _system, anthropic_body = anthropic_provider("p")._serialize_messages(
        messages, "claude"
    )
    assert "tool_success" not in json.dumps(anthropic_body, ensure_ascii=False)


# ── 中断合成结果 ──────────────────────────────────────────────


@pytest.mark.asyncio
async def test_interrupt_synthesis_marks_the_call_failed() -> None:
    """被中断的调用合成 INTERRUPTED_RESULT 结果，成功位是 False（不是未知）。"""
    sink = RecordingSink()
    executor = ToolExecutor(sink)  # ty: ignore[invalid-argument-type]
    started = asyncio.Event()

    async def hanging() -> str:
        started.set()
        await asyncio.sleep(30)
        return "never"  # pragma: no cover - 收尸窗口内被取消

    executor.set_tools({"Slow": make_tool("Slow", hanging)})

    task = asyncio.create_task(
        executor.execute([ToolCall(id="c1", name="Slow", arguments={})], "m")
    )
    await started.wait()
    task.cancel()

    with pytest.raises(InterruptedToolResults) as excinfo:
        await task

    results = excinfo.value.results
    assert [m.content for m in results] == [INTERRUPTED_RESULT]
    assert [m.tool_success for m in results] == [False]
