"""SDK ToolHost 的整机契约：装饰器推断 → 注册 → 调用往返 → 断连。

`wing_sdk.ToolHost` 是"外部宿主"的参考实现（probe 的 AST 门禁明确允许 import 它，
见 `wing_probe/guard.py`）。它之前只有 `libs/wing-sdk/tests/` 的 loopback 单测；
本文件把它接到**真网关**上，断言只落在四类外部证据上：LLM 请求体里的工具 schema
（模型真正看到的东西）、WS 事件时间线、`history.jsonl`、网关 HTTP 响应。

四个用例：

- ``test_decorator_schema_inference_reaches_the_model``：从函数签名 / docstring 推断出的
  参数（类型、默认值、描述、数组 items）与显式 `RemoteToolSpec` 逐字段出现在下一轮
  请求体的 `tools` 里；`host.ready` 在注册完成后置位。
- ``test_results_errors_and_concurrency_round_trip``：一轮内的三次并行调用各自回帧；
  返回非字符串按 `str()` 转换、handler 抛异常变成 `is_error` 结果（tool 消息进链、
  `tool_success=False`），下一轮请求体带上三条配对的 tool 消息。
- ``test_registration_rejections_surface_as_connection_closed``：注册被网关拒绝（参数
  类型不在核心 schema 的字面量集合里）时 `run()` 抛 ``ConnectionClosed`` 而不是静默
  继续；保留命名空间 ``default`` 在**握手阶段**就被拒绝。
- ``test_gateway_death_ends_the_host_loop_and_forces_reregistration``：网关进程死掉时
  `run()` 以 ``ConnectionClosed`` 收尾（SDK 不自动重连）；重启后的进程内注册表是空的，
  必须由新的宿主重新注册，重新注册后调用照常往返。
"""

from __future__ import annotations

import asyncio
import typing
from typing import TYPE_CHECKING

import pytest
import websockets
from wing_sdk import ToolHost
from wing_sdk.host import ConnectionClosed
from wing_sdk.schema import RemoteToolSpec, ToolParam

from wing_probe import Probe, ToolCall, Turn

SCHEMA_MODEL = "probe/sdk-schema"
ROUNDTRIP_MODEL = "probe/sdk-roundtrip"
RESTART_MODEL = "probe/sdk-restart"

#: 注册用的 client_id（= 工具命名空间；`default` 是保留字）。
CLIENT_ID = "sdkinfer"

#: 注册完成 / WS 收尾的预算（本地，实测亚秒级；放宽只为 CI 抖动）。
REGISTRATION_TIMEOUT = 30.0
TURN_WITHIN = 60.0


class _Opaque:
    """自定义类型：不在推断表的七种基本类型里（必须退化为 string 而不是崩）。"""


if TYPE_CHECKING:
    # 只对类型检查器可见的名字（`from __future__ import annotations` 下注解是字符串，
    # 运行期 `get_type_hints` 解析不到它而抛 NameError——宿主不该因此注册失败）。
    class _TypeOnlyHost: ...


async def _typed(
    text: str,
    count: int = 3,
    ratio: float = 0.5,
    flag: bool = False,
) -> str:
    """Annotate a text.

    The second paragraph is not part of the tool description.

    Args:
        text: the text to annotate
        count: how many
            times to repeat
        ratio: scaling factor
        flag: toggle

    Returns:
        the annotated text
    """
    return f"{text}:{count}:{ratio}:{flag}"


async def _collections(
    rows: list[str],
    blob: dict[str, int],
    loose: typing.List,  # type: ignore[type-arg]
) -> str:
    """Three container shapes.

    Args:
        rows: array of strings
        blob: string-keyed map
        loose: bare List (no element type)
    """
    return f"{len(rows)}:{len(blob)}:{len(loose)}"


async def _optional(
    pick: str | None = None,
    maybe: typing.Optional[bytes] = None,
) -> str:
    """Union shapes unwrap to their inner type."""

    return f"{pick}:{maybe}"


async def _custom(target: _Opaque) -> str:
    """An unknown annotation degrades to string."""

    return repr(target)


async def _unresolvable(x: _TypeOnlyHost) -> str:
    """An annotation that only the type checker can resolve keeps the tool usable."""

    return str(x)


async def _explicit(mode: str = "fast", modes: list[str] | None = None) -> str:
    """Handler of the explicitly constructed spec."""

    return f"{mode}:{modes}"


async def _bare() -> str:
    """A tool with neither description-derived params nor llm_name."""

    return "bare"


class _Greeter:
    """宿主也可以把一个方法当工具注册（`self` 不进参数表）。"""

    async def greet(self, name: str) -> str:
        """Greet someone.

        Args:
            name: who to greet
        """
        return f"hi {name}"


SCHEMA_TOOLS = (
    "greet",
    "typed",
    "collections",
    "optional",
    "custom",
    "unresolvable",
    "explicit",
    "bare",
)

#: 显式构造的规格（`register_spec` 路径；llm_name / items / default 都在这里声明）。
EXPLICIT_SPEC = RemoteToolSpec(
    name="explicit",
    description="Explicitly registered spec.",
    llm_name="ExplicitLlmName",
    params=[
        ToolParam(name="mode", type="string", description="mode", default="fast"),
        ToolParam(name="modes", type="array", description="modes", items="string"),
    ],
)


async def _start(host: ToolHost) -> asyncio.Task[None]:
    """把 `run()` 起成任务并等到注册完成（`ready` 是 SDK 自己的就绪信号）。"""
    task = asyncio.create_task(host.run())
    await asyncio.wait_for(host.ready.wait(), REGISTRATION_TIMEOUT)
    return task


async def _stop(task: asyncio.Task[None]) -> None:
    """取消服务循环（`run()` 从不正常返回）。"""
    task.cancel()
    await asyncio.gather(task, return_exceptions=True)


def _schema_by_name(probe: Probe, model: str, index: int = 0) -> dict[str, dict]:
    """请求体里的工具声明，按 LLM 可见名索引。"""
    tools = probe.request(model, index).body["tools"]
    return {tool["function"]["name"]: tool["function"] for tool in tools}


async def _remote_refs(probe: Probe, namespace: str) -> list[str]:
    """全局注册表里某个 namespace（= tool host 的 client_id）的工具引用。"""
    listed = await probe.driver_required.http.list_tools()
    return sorted(
        tool["ref"] for tool in listed["tools"] if tool["namespace"] == namespace
    )


@pytest.mark.probe_env(models=[SCHEMA_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_decorator_schema_inference_reaches_the_model(probe: Probe) -> None:
    """装饰器 / 签名 / docstring 推断出的 schema 逐字段进入 LLM 请求体。"""
    host = ToolHost(CLIENT_ID, probe.env.gateway_url)
    for name, fn in (
        ("typed", _typed),
        ("collections", _collections),
        ("optional", _optional),
        ("custom", _custom),
        ("unresolvable", _unresolvable),
    ):
        host.tool(name=name)(fn)
    # 方法也能当工具：签名里的 `self` 必须被推断跳过（只声明，不调用）。
    host.tool(name="greet")(_Greeter.greet)
    host.register_spec(EXPLICIT_SPEC, _explicit)
    # 最小规格：description / llm_name / params 全缺省（wire 上就只剩一个名字）。
    host.register_spec(RemoteToolSpec(name="bare"), _bare)

    task = await _start(host)
    try:
        assert host.ready.is_set()
        assert [(spec.name, spec.llm_name) for spec in host.specs] == [
            ("typed", None),
            ("collections", None),
            ("optional", None),
            ("custom", None),
            ("unresolvable", None),
            ("greet", None),
            ("explicit", "ExplicitLlmName"),
            ("bare", None),
        ], host.specs

        registered = await _remote_refs(probe, CLIENT_ID)
        assert registered == sorted(f"{CLIENT_ID}.{name}" for name in SCHEMA_TOOLS), (
            registered
        )

        probe.register(SCHEMA_MODEL, Turn.of(text="schema noted"))
        session = await probe.session(
            model=SCHEMA_MODEL,
            tools=[f"{CLIENT_ID}.{name}" for name in SCHEMA_TOOLS],
        )
        assert sorted((await session.info())["tools"]) == sorted(
            "ExplicitLlmName" if name == "explicit" else name for name in SCHEMA_TOOLS
        )
        await session.chat("hello", within=TURN_WITHIN)

        schemas = _schema_by_name(probe, SCHEMA_MODEL)
        assert schemas == {
            "greet": {
                "name": "greet",
                "description": "Greet someone.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "description": "who to greet"}
                    },
                    "required": ["name"],
                },
            },
            "typed": {
                "name": "typed",
                "description": "Annotate a text.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": {
                            "type": "string",
                            "description": "the text to annotate",
                        },
                        "count": {
                            "type": "integer",
                            "description": "how many times to repeat",
                            "default": 3,
                        },
                        "ratio": {
                            "type": "number",
                            "description": "scaling factor",
                            "default": 0.5,
                        },
                        "flag": {
                            "type": "boolean",
                            "description": "toggle",
                            "default": False,
                        },
                    },
                    "required": ["text"],
                },
            },
            "collections": {
                "name": "collections",
                "description": "Three container shapes.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "rows": {
                            "type": "array",
                            "description": "array of strings",
                            "items": {"type": "string"},
                        },
                        "blob": {"type": "object", "description": "string-keyed map"},
                        "loose": {
                            "type": "array",
                            "description": "bare List (no element type)",
                            "items": {"type": "string"},
                        },
                    },
                    "required": ["rows", "blob", "loose"],
                },
            },
            "optional": {
                "name": "optional",
                "description": "Union shapes unwrap to their inner type.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pick": {"type": "string"},
                        "maybe": {"type": "string"},
                    },
                    "required": ["pick", "maybe"],
                },
            },
            "custom": {
                "name": "custom",
                "description": "An unknown annotation degrades to string.",
                "parameters": {
                    "type": "object",
                    "properties": {"target": {"type": "string"}},
                    "required": ["target"],
                },
            },
            "unresolvable": {
                "name": "unresolvable",
                "description": "An annotation that only the type checker can resolve "
                "keeps the tool usable.",
                "parameters": {
                    "type": "object",
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"],
                },
            },
            "ExplicitLlmName": {
                "name": "ExplicitLlmName",
                "description": "Explicitly registered spec.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "mode": {
                            "type": "string",
                            "description": "mode",
                            "default": "fast",
                        },
                        "modes": {
                            "type": "array",
                            "description": "modes",
                            "items": {"type": "string"},
                        },
                    },
                    "required": ["modes"],
                },
            },
            "bare": {
                "name": "bare",
                "description": "",
                "parameters": {"type": "object", "properties": {}, "required": []},
            },
        }, sorted(schemas)
    finally:
        await _stop(task)


@pytest.mark.probe_env(models=[ROUNDTRIP_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_results_errors_and_concurrency_round_trip(probe: Probe) -> None:
    """并行调用各自的回帧语义：字符串化、异常即错误结果、结果一一配对。"""
    received: list[tuple[str, dict[str, object]]] = []
    gates = [asyncio.Event(), asyncio.Event()]

    async def _echo(text: str) -> str:
        received.append(("echo", {"text": text}))
        return f"echo:{text}"

    async def _boom(reason: str) -> str:
        received.append(("boom", {"reason": reason}))
        raise RuntimeError(f"boom: {reason}")

    async def _twice(n: int) -> int:
        received.append(("twice", {"n": n}))
        gates[n].set()
        # 两条调用必须同时在场：等对面的闸门也置位（串行执行时这条会超时→错误结果）。
        await asyncio.wait_for(gates[1 - n].wait(), TURN_WITHIN)
        return n * 2

    host = ToolHost(CLIENT_ID, probe.env.gateway_url)
    for name, fn in (("echo", _echo), ("boom", _boom), ("twice", _twice)):
        host.tool(name=name)(fn)

    task = await _start(host)
    try:
        probe.register(
            ROUNDTRIP_MODEL,
            Turn.of(
                tool_calls=[
                    ToolCall("echo", {"text": "hi"}),
                    ToolCall("boom", {"reason": "kaboom"}),
                    ToolCall("twice", {"n": 0}),
                    ToolCall("twice", {"n": 1}),
                ]
            ),
            Turn.of(text="all done"),
        )
        session = await probe.session(
            model=ROUNDTRIP_MODEL,
            tools=[f"{CLIENT_ID}.{name}" for name in ("echo", "boom", "twice")],
            yolo=True,
        )

        result = await session.chat("run all four", within=TURN_WITHIN)
        assert result.data["subtype"] == "success", result.data
        session.watch.assert_never("error")

        # 事件面：四次结果，成功/失败按 handler 语义分流（并行完成顺序不定）。
        session.watch.assert_ordered(
            ["tool_call", "tool_call_result", "turn_result"], since=0
        )
        results = session.watch.events(type="tool_call_result")
        by_name: dict[str, list[dict]] = {}
        for event in results:
            by_name.setdefault(event.data["tool_name"], []).append(event.data)
        assert sorted(by_name) == ["boom", "echo", "twice"], by_name
        assert len(by_name["twice"]) == 2, by_name["twice"]
        assert by_name["echo"][0]["tool_result"] == "echo:hi"
        assert by_name["echo"][0]["tool_success"] is True
        assert by_name["boom"][0]["tool_result"] == "boom: kaboom"
        assert by_name["boom"][0]["tool_success"] is False
        # 非字符串返回值按 str() 进入结果。
        assert sorted(item["tool_result"] for item in by_name["twice"]) == ["0", "2"]
        assert all(item["tool_success"] is True for item in by_name["twice"])

        # host 侧确实收到了四次调用（参数逐字透传）。
        assert sorted(
            received, key=lambda item: (item[0], sorted(item[1].items()))
        ) == [
            ("boom", {"reason": "kaboom"}),
            ("echo", {"text": "hi"}),
            ("twice", {"n": 0}),
            ("twice", {"n": 1}),
        ], received

        # 落盘：assistant + 四条 tool 消息成对，内容与事件一致。
        history = probe.history(session)
        assert [message["role"] for message in history.messages()] == [
            "user",
            "assistant",
            "tool",
            "tool",
            "tool",
            "tool",
            "assistant",
        ], history.messages()
        history.assert_tool_pairing()
        tool_contents = [
            message["content"]
            for message in history.messages()
            if message["role"] == "tool"
        ]
        assert sorted(tool_contents) == ["0", "2", "boom: kaboom", "echo:hi"], (
            tool_contents
        )

        # 下一轮请求体带齐四条配对的 tool 消息（失败结果也是 tool 消息，不是 user）。
        follow_up = probe.context(ROUNDTRIP_MODEL, index=1)
        assert [message.role for message in follow_up.messages[-4:]] == ["tool"] * 4
        follow_up.assert_tool_pairing()
    finally:
        await _stop(task)


@pytest.mark.probe_env(models=[SCHEMA_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_registration_rejections_surface_as_connection_closed(
    probe: Probe,
) -> None:
    """注册被拒 / 保留命名空间都不静默：`run()` 显式失败。"""

    async def _echo(text: str) -> str:
        return text

    rejected = ToolHost("sdkinvalid", probe.env.gateway_url)
    rejected.register_spec(
        RemoteToolSpec(
            name="bad",
            params=[ToolParam(name="x", type="weird")],  # 核心 schema 的字面量之外
        ),
        _echo,
    )
    with pytest.raises(ConnectionClosed) as failure:
        await rejected.run()
    assert "tool registration failed (422)" in str(failure.value), str(failure.value)

    # 保留命名空间：握手阶段即被拒（asyncio 客户端表现为 403 的升级拒绝）。
    reserved = ToolHost("default", probe.env.gateway_url)
    reserved.tool(name="Echo")(_echo)
    with pytest.raises(websockets.exceptions.InvalidStatus) as handshake:
        await reserved.run()
    assert handshake.value.response.status_code == 403, handshake.value.response

    # 注册表里没有半份残留（两次失败都没提交注册）。
    assert await _remote_refs(probe, "sdkinvalid") == []
    assert "default.Echo" not in await _remote_refs(probe, "default")


@pytest.mark.probe_env(models=[RESTART_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_gateway_death_ends_the_host_loop_and_forces_reregistration(
    probe: Probe,
) -> None:
    """网关死掉 ⇒ `run()` 以 ConnectionClosed 收尾；重启后必须重新注册。"""

    async def _echo(text: str) -> str:
        return f"echo:{text}"

    def make(name: str) -> ToolHost:
        host = ToolHost(name, probe.env.gateway_url)
        host.tool(name="Echo")(_echo)
        return host

    host = make("sdkrestart")
    task = await _start(host)
    try:
        probe.register(
            RESTART_MODEL,
            Turn.of(tool_calls=[ToolCall("Echo", {"text": "before"})]),
            Turn.of(text="ok before"),
            Turn.of(tool_calls=[ToolCall("Echo", {"text": "after the restart"})]),
            Turn.of(text="ok after"),
        )
        session = await probe.session(
            model=RESTART_MODEL, tools=["sdkrestart.Echo"], yolo=True
        )
        first = await session.chat("before the crash", within=TURN_WITHIN)
        assert first.data["subtype"] == "success", first.data
        session.watch.assert_ordered(["tool_call", "tool_call_result"], since=0)
        assert (
            session.watch.events(type="tool_call_result")[0].data["tool_result"]
            == "echo:before"
        )

        await probe.env.kill_gateway()
        with pytest.raises(ConnectionClosed) as failure:
            await asyncio.wait_for(task, REGISTRATION_TIMEOUT)
        assert "closed" in str(failure.value).lower(), str(failure.value)
    finally:
        await _stop(task)

    # 新进程：注册表是内存态，宿主工具必须重新注册（旧宿主不自动重连）。
    await probe.restart_gateway()
    assert await _remote_refs(probe, "sdkrestart") == []
    log_text = probe.env.log_path.read_text(encoding="utf-8", errors="replace")
    assert "attached tool host 'sdkrestart'" in log_text, log_text[-2000:]

    # 重新注册必须用**同一个 client_id**：会话绑定的是 `sdkrestart.Echo` 这个引用，
    # 换一个命名空间注册的宿主服务不了它。
    reborn = make("sdkrestart")
    reborn_task = await _start(reborn)
    try:
        assert await _remote_refs(probe, "sdkrestart") == ["sdkrestart.Echo"]

        resumed = await probe.resume(session.session_id)
        await resumed.chat("after the restart", within=TURN_WITHIN)
        resumed.watch.assert_ordered(["tool_call", "tool_call_result"], since=0)
        result_event = resumed.watch.events(type="tool_call_result")[0]
        assert result_event.data["tool_result"] == "echo:after the restart"
    finally:
        await _stop(reborn_task)
