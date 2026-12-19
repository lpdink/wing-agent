"""Independent tests of tool attribution, persistence and visible results."""

from __future__ import annotations

import asyncio
from pathlib import Path
from typing import overload

import pytest

from wing.agent.tool_context import tool_execution_origin
from wing.hooks import hooks
from wing.memory.service import MemoryService
from wing.memory.types import Document, Hit, Lookup, MemoryUnavailable, Search
from wing.provider.openai.provider import OpenAICompatProvider
from wing.schema import (
    LLMResponse,
    LLMUsage,
    Message,
    TextBlock,
    ToolCall,
    ToolUseBlock,
)
from wing.session import AgentOverride, SessionManager
from wing.store import FileSessionStore
from wing.tool_registry import tool_registry

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")


class _Kernel:
    def __init__(self) -> None:
        self.documents: dict[str, Document] = {}
        self.error: Exception | None = None

    async def save(self, document: Document) -> None:
        if self.error is not None:
            raise self.error
        self.documents[document.id] = document

    @overload
    async def query(self, request: Search) -> list[Hit]: ...

    @overload
    async def query(self, request: Lookup) -> Document | None: ...

    async def query(self, request: Search | Lookup) -> list[Hit] | Document | None:
        if self.error is not None:
            raise self.error
        if isinstance(request, Lookup):
            item = self.documents.get(request.id)
            return item if item is not None and item.source in request.sources else None
        return [
            Hit(**item.receipt().model_dump(), summary=item.summary or "trace excerpt")
            for item in self.documents.values()
            if item.source in request.sources
            and request.text in (item.content + (item.summary or ""))
        ][: request.limit]


def test_memory_tool_schema() -> None:
    save = tool_registry.require("MemorySave").to_openai()["function"]["parameters"]
    assert save["required"] == ["summary", "content"]
    assert set(save["properties"]) == {"summary", "content"}
    query = tool_registry.require("MemoryQuery").to_openai()["function"]["parameters"]
    assert query["required"] == []
    assert {name: prop["default"] for name, prop in query["properties"].items()} == {
        "text": "",
        "id": "",
        "limit": 5,
    }


@pytest.mark.asyncio
async def test_parallel_tool_origin_and_file_history(
    tmp_path, monkeypatch, _isolate_config
):
    workspace = tmp_path / "original 工作目录"
    current = tmp_path / "updated 工作目录"
    workspace.mkdir()
    current.mkdir()
    for name in ("WING_SESSION_ID", "WING_MODEL_NAME", "WING_WORKSPACE"):
        monkeypatch.setenv(name, "stale")

    _isolate_config.agents[0].tools = ["Bash", "MemorySave"]
    store = FileSessionStore(tmp_path / "sessions")
    kernel = _Kernel()
    memory = MemoryService(kernel, index_history=True)
    manager = SessionManager({"file": store}, memory=memory)
    writer = manager.create_session(
        workspace=str(workspace), agent_override=AgentOverride(yolo=True)
    )
    reader = manager.create_session(
        agent_override=AgentOverride(tools=["MemoryQuery", "Bash"], yolo=True)
    )
    agent = writer.agent
    provider = agent.model_provider
    assert isinstance(provider, OpenAICompatProvider)
    assert {tool.name for tool in agent.tools} == {"MemorySave", "Bash"}
    assert {tool.name for tool in reader.agent.tools} == {"MemoryQuery", "Bash"}

    body = "Steps\n    keep this indentation\n"
    shell = 'printf \'%s\\n\' "$WING_SESSION_ID" "$WING_MODEL_NAME" "$WING_WORKSPACE" > batch.env'
    requests = []

    async def generate(*, model, messages, tools, stream, **kwargs):
        requests.append(provider._build_body(messages, model, tools, stream))
        if len(requests) == 1:
            yield LLMResponse(
                content_blocks=[
                    ToolUseBlock(
                        id="a",
                        name="MemorySave",
                        input={"summary": "Archive rule", "content": body},
                    ),
                    ToolUseBlock(id="b", name="Bash", input={"command": shell}),
                ]
            )
        else:
            yield LLMResponse(
                content_blocks=[TextBlock(text="done")],
                usage=LLMUsage(prompt_tokens=4, model=model),
            )

    original_model = agent.model
    monkeypatch.setattr(provider, "generate", generate)
    both_started = asyncio.Event()
    started = set()

    async def switch_while_tools_wait(tc):
        started.add(tc.id)
        if started == {"a", "b"}:
            agent.model = "next-model"
            writer.set_workspace(str(current))
            both_started.set()
        await asyncio.wait_for(both_started.wait(), timeout=2)

    hooks.on("before_tool_call")(switch_while_tools_wait)
    try:
        await writer.post("Remember the archive rule")
        await asyncio.wait_for(agent._loop.run_turn(), timeout=5)
    finally:
        hooks.off("before_tool_call", switch_while_tools_wait)
        await agent.shutdown()

    (saved,) = kernel.documents.values()
    assert saved.session_id == writer.session_id
    assert saved.model_name == original_model
    assert saved.workspace == str(workspace)
    assert saved.content == body
    assert (current / "batch.env").read_text().splitlines() == [
        writer.session_id,
        original_model,
        str(workspace),
    ]
    assert tool_execution_origin() is None

    records = [
        row
        for row in store.open_log(writer.session_id).iter_all()
        if row["role"] != "event"
    ]
    user, calling, saved_row, bash_row, final = records
    assert user["role"] == "user" and user["workspace"] == str(workspace)
    assert "model_name" not in user
    assert calling["role"] == "assistant" and calling["model_name"] == original_model
    assert calling["workspace"] == str(workspace) and "usage" not in calling
    assert saved_row["content"].startswith(f"Saved {saved.id} · explicit")
    assert all(
        row["tool_success"] and "workspace" not in row and "model_name" not in row
        for row in (saved_row, bash_row)
    )
    assert final["usage"]["model"] == "next-model" and "model_name" not in final
    assert final["workspace"] == str(current)
    assert [request["model"] for request in requests] == [original_model, "next-model"]
    assert all(
        "workspace" not in row and "model_name" not in row
        for row in requests[1]["messages"]
    )
    assert all(
        "workspace" not in row and "model_name" not in row
        for row in writer.serialize_messages()
    )
    assert Message.model_validate(calling).dump_for_history() == calling

    calls = [
        ToolCall(id="search", name="MemoryQuery", arguments={"text": "indentation"}),
        ToolCall(id="open", name="MemoryQuery", arguments={"id": saved.id, "limit": 2}),
        ToolCall(
            id="env",
            name="Bash",
            arguments={
                "command": "printf '%s' \"$WING_SESSION_ID:$WING_MODEL_NAME:${WING_WORKSPACE-unset}\""
            },
        ),
    ]
    try:
        search, detail, env = await reader.agent._executor.execute(
            calls, reader.agent.model
        )
    finally:
        await reader.agent.shutdown()
    assert search.tool_success and detail.tool_success and env.tool_success
    assert (
        env.content is not None
        and f"{reader.session_id}:{reader.agent.model}:unset" in env.content
    )
    assert search.content is not None and detail.content is not None
    assert search.content.startswith("Warning · 轨迹索引尚未追平\n1 result")
    assert f'MemoryQuery(id="{saved.id}")' in search.content
    assert writer.session_id in search.content and "Archive rule" in search.content
    assert body not in search.content
    assert detail.content.endswith(body)
    for output in (search.content, detail.content):
        assert original_model not in output and str(workspace) not in output


@pytest.mark.asyncio
async def test_memory_tool_errors_are_visible_and_do_not_retry(tmp_path: Path):
    kernel = _Kernel()
    store = FileSessionStore(tmp_path / "sessions")
    manager = SessionManager({"file": store}, memory=MemoryService(kernel))
    tools = AgentOverride(tools=["MemoryQuery", "MemorySave"])
    agent = manager.create_session(agent_override=tools).agent

    async def run(name, **arguments) -> Message:
        (result,) = await agent._executor.execute(
            [ToolCall(id="test", name=name, arguments=arguments)], agent.model
        )
        return result

    try:
        empty = await run("MemoryQuery", text="nothing here")
        assert empty.tool_success and "No results" in (empty.content or "")
        for arguments, expected in [
            ({}, "Supply either text or id"),
            ({"text": "what", "id": "m_example"}, "Supply either text or id"),
            ({"text": " "}, "nonblank UTF-8"),
            ({"text": "what", "id": None}, "Use a string"),
            ({"text": "what", "limit": True}, "integer from 1 to 10"),
            ({"id": "m_missing"}, "Memory not found"),
        ]:
            result = await run("MemoryQuery", **arguments)
            assert result.tool_success is False and expected in (result.content or "")
        result = await run("MemorySave", summary="x" * 241, content="body")
        assert result.tool_success is False and "240 characters" in (
            result.content or ""
        )
        assert not kernel.documents
        kernel.error = MemoryUnavailable("internal detail")
        result = await run("MemoryQuery", text="archive")
        assert (
            result.tool_success is False
            and result.content == "Memory storage is unavailable."
        )
        kernel.error = TimeoutError("internal detail")
        result = await run("MemoryQuery", text="archive")
        assert (
            result.tool_success is False and result.content == "Memory query timed out."
        )
        result = await run("MemorySave", summary="summary", content="body")
        assert result.tool_success is False and "before retrying" in (
            result.content or ""
        )
    finally:
        await agent.shutdown()

    unavailable = (
        SessionManager({"file": store}).create_session(agent_override=tools).agent
    )
    try:
        (result,) = await unavailable._executor.execute(
            [ToolCall(id="none", name="MemoryQuery", arguments={"text": "archive"})],
            unavailable.model,
        )
        assert (
            result.tool_success is False
            and result.content == "Memory storage is unavailable."
        )
    finally:
        await unavailable.shutdown()


@pytest.mark.asyncio
async def test_interrupted_generation_keeps_its_original_attribution(
    tmp_path, monkeypatch
):
    store = FileSessionStore(tmp_path / "sessions")
    session = SessionManager({"file": store}).create_session(workspace=str(tmp_path))
    agent = session.agent
    original_model = agent.model
    provider = agent.model_provider
    started = asyncio.Event()
    blocked = asyncio.Event()

    async def generate(**kwargs):
        yield LLMResponse(content="partial")
        started.set()
        await blocked.wait()

    monkeypatch.setattr(provider, "generate", generate)
    monkeypatch.setattr(
        provider,
        "snapshot_blocks",
        lambda _: [TextBlock(text="partial"), ToolUseBlock(id="unused", name="Bash")],
    )
    await session.post("Start work")
    turn = asyncio.create_task(agent._loop.run_turn())
    try:
        await asyncio.wait_for(started.wait(), timeout=2)
        agent.model = "next-model"
        agent.set_cwd(None)
    finally:
        turn.cancel()
        await asyncio.gather(turn, return_exceptions=True)
        await agent.shutdown()

    records = [
        row
        for row in store.open_log(session.session_id).iter_all()
        if row["role"] != "event"
    ]
    _, assistant, result = records
    assert assistant["stop_reason"] == "interrupted"
    assert assistant["model_name"] == original_model
    assert assistant["workspace"] == str(tmp_path)
    assert result["tool_call_id"] == "unused" and result["tool_success"] is False
    assert "model_name" not in result and "workspace" not in result
