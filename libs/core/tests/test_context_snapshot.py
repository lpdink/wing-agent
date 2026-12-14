"""请求前缀的唯一构造点：`RequestSnapshot` / `ContextManager.snapshot()`。

红线是 **I1（前缀保真）的代码结构面**：主调用（`get_messages_for_llm`）与旁路调用
（`wing.aside`）必须拿同一个前缀——不是"两边都记得拼一样"，而是"只有一个拼装处"。
这里逐项对账两条路径的 messages / tools / cache_parts，并钉住快照的只读性
（取快照不触发压缩、不应用 pending compact、不改链）。
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest

from wing.chain import TrackedList
from wing.context import Compactor, ContextManager
from wing.context.compaction import PendingCompact
from wing.context.snapshot import RequestSnapshot
from wing.provider.base import RequestOptions
from wing.schema import CacheProbe, ChainNode, Message, TextBlock, Tool, ToolParam
from wing.store.file import FileMessageLog

USER = Message(role="user", content="first ask", uuid="u1")
ASSISTANT = Message(
    role="assistant", content_blocks=[TextBlock(text="first answer")], uuid="a1"
)


def make_tool(name: str) -> Tool:
    return Tool(
        name=name,
        description=f"{name} tool",
        params=[ToolParam(name="q", type="string")],
        function=lambda: None,
    )


def make_cm(
    tmp_path: Path,
    *,
    session_id: str = "snapshot-cm",
    compactor: Any = None,
) -> ContextManager:
    messages: TrackedList[ChainNode] = TrackedList(
        FileMessageLog(tmp_path / session_id)
    )
    return ContextManager(
        session_id=session_id,
        messages=messages,
        system_prompt="SYS-PROMPT",
        compactor=compactor,
        workspace=str(tmp_path),
    )


async def main_path(cm: ContextManager, options: RequestOptions | None = None):
    return await cm.get_messages_for_llm(
        model="m",
        model_provider=None,  # ty: ignore[invalid-argument-type]
        current_tools=lambda: [],
        options=options,
    )


class TestSingleSnapshotConstructionPoint:
    @pytest.mark.asyncio
    async def test_matches_the_main_path_in_the_plain_state(self, tmp_path: Path):
        cm = make_cm(tmp_path)
        cm.add_messages([USER, ASSISTANT])

        snap = cm.snapshot()
        main = await main_path(cm)

        assert list(snap.messages) == main.messages
        assert list(snap.tools) == main.tools
        assert snap.messages[0].content == "SYS-PROMPT"
        assert [m.uuid for m in snap.messages[1:]] == ["u1", "a1"]

    @pytest.mark.asyncio
    async def test_matches_the_main_path_with_a_pending_compact(self, tmp_path: Path):
        """pending compact 态：快照永远看**已提交**的窗口（不应用未发生的未来）。"""
        cm = make_cm(
            tmp_path,
            compactor=Compactor(context_window_tokens=1000, keep_recent_tokens=100),
        )
        cm.add_messages([USER, ASSISTANT])
        cm._pending_compact_result = PendingCompact(  # noqa: SLF001
            compact_content="[Compact] squashed",
            start_uuid="u1",
            end_uuid="a1",
        )

        snap = cm.snapshot()
        main = await main_path(cm)

        # 主路径这一轮也不会换入（阈值未到）→ 两条路径看到同一个窗口。
        assert list(snap.messages) == main.messages
        assert [m.uuid for m in snap.messages[1:]] == ["u1", "a1"]
        assert cm._pending_compact_result is not None, (  # noqa: SLF001
            "取快照不得应用 / 丢弃 pending compact"
        )

    @pytest.mark.asyncio
    async def test_matches_the_main_path_after_a_hot_tool_switch(self, tmp_path: Path):
        cm = make_cm(tmp_path)
        cm.on_tools_changed([make_tool("Bash")])
        cm.add_messages([USER, ASSISTANT])
        cm.on_tools_changed([make_tool("Bash"), make_tool("Read")])

        snap = cm.snapshot()
        main = await main_path(cm)

        # 热切换冻结声明集：两条路径拿同一份（旁路不自带工具集）。
        assert [t.effective_llm_name for t in snap.tools] == ["Bash"]
        assert list(snap.tools) == main.tools
        assert list(snap.messages) == main.messages

    @pytest.mark.asyncio
    async def test_cache_parts_follow_the_probe_switch(self, tmp_path: Path):
        cm = make_cm(tmp_path)
        snap = cm.snapshot()
        probed = cm.snapshot(RequestOptions(cache_probe=CacheProbe()))

        assert snap.cache_parts == ()
        assert [part.label for part in probed.cache_parts] == ["system:base"]

        off = await main_path(cm)
        on = await main_path(cm, RequestOptions(cache_probe=CacheProbe()))
        assert off.cache_parts == snap.cache_parts
        assert on.cache_parts == probed.cache_parts

    @pytest.mark.asyncio
    async def test_snapshot_never_triggers_compaction(self, tmp_path: Path):
        """取快照**不**启动后台压缩——aside 永远看「已提交的窗口」。

        这是 `snapshot()` 与 `get_messages_for_llm()` 的关键差别：后者在超阈值时会起
        后台压缩任务（那会写链、会烧一次调用），旁路绝不能顺带触发它。把 `snapshot()`
        "去重"成 `get_messages_for_llm` 的浅包装是很容易发生的改动，这条用例挡住它。
        """
        cm = make_cm(
            tmp_path,
            compactor=Compactor(context_window_tokens=200, keep_recent_tokens=20),
        )
        cm.add_messages(
            [
                Message(role="user", content="x" * 400, uuid="u1"),
                Message(
                    role="assistant",
                    content_blocks=[TextBlock(text="y" * 400)],
                    uuid="a1",
                ),
                Message(role="user", content="z" * 400, uuid="u2"),
            ]
        )
        before = [m.uuid for m in cm.get_context_window()]

        snap = cm.snapshot()

        assert cm._pending_compact_task is None, (  # noqa: SLF001
            "取快照不得启动后台压缩"
        )
        assert cm._pending_compact_result is None  # noqa: SLF001
        assert [m.uuid for m in cm.get_context_window()] == before
        assert [m.uuid for m in snap.messages[1:]] == before

        # 对照组：主路径在同样的窗口上**会**启动后台压缩（证明上面的空转不是假绿）。
        main = await main_path(cm, RequestOptions(cache_probe=CacheProbe()))
        assert [m.uuid for m in main.messages[1:]] == before
        task = cm._pending_compact_task  # noqa: SLF001
        assert task is not None, "主路径必须触发后台压缩（阈值已到）"
        task.cancel()
        with pytest.raises(BaseException):
            await task

    def test_snapshot_is_frozen_and_never_writes_the_chain(self, tmp_path: Path):
        cm = make_cm(tmp_path)
        cm.add_messages([USER])
        before = [m.uuid for m in cm.get_context_window()]

        snap = cm.snapshot()
        extended = snap.extend(Message(role="user", content="tail"))

        assert isinstance(snap, RequestSnapshot)
        assert extended[:-1] == list(snap.messages)
        assert extended[-1].content == "tail"
        assert [m.uuid for m in cm.get_context_window()] == before, (
            "取快照 + 追加尾消息不得改动主链"
        )
        with pytest.raises(Exception):
            snap.messages = ()  # ty: ignore[invalid-assignment]
