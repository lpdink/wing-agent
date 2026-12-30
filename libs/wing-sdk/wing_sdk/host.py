"""ToolHost — 远程工具宿主。

装饰器注册 + WS 连接 + HTTP 注册 + 调用服务循环。
"""

from __future__ import annotations

import asyncio
import inspect
import json
import logging
import re
from typing import Any, Callable
from urllib.parse import quote

import httpx
import websockets

from wing_sdk.schema import RemoteToolSpec, ToolOutput, ToolParam


class ConnectionClosed(Exception):
    """WS 连接关闭。"""


class ToolHostSuperseded(ConnectionClosed):
    """同名宿主已由更新的连接接替，应停止当前实例的注册重试。"""


# Remote RPC frames are unchunked in both directions.
WS_MAX_SIZE = 16 * 1024 * 1024
_MAX_IMAGES = 8
_MAX_MEDIA_MIB = 8
_LOG = logging.getLogger(__name__)


class ToolHost:
    """远程工具宿主——注册工具并服务调用。

    Usage:
        host = ToolHost(client_id="my-host", gateway_url="http://127.0.0.1:32523")

        @host.tool(name="Bash")
        async def bash(command: str, timeout: int = 30) -> str:
            '''Execute a shell command.

            Args:
                command: The command to execute.
                timeout: Maximum wait time in seconds.
            '''
            ...

        await host.run()
    """

    def __init__(
        self,
        client_id: str,
        gateway_url: str = "http://127.0.0.1:32523",
        api_key: str | None = None,
        *,
        host_id: str | None = None,
    ) -> None:
        self.client_id = client_id
        self.host_id = host_id
        self.gateway_url = gateway_url.rstrip("/")
        self.api_key = api_key
        self._tools: dict[str, _ToolEntry] = {}
        self.ready = asyncio.Event()
        """当前连接注册完成后置位，服务循环退出时清除。"""

    def tool(
        self,
        name: str | None = None,
        description: str | None = None,
        params: list[ToolParam] | None = None,
        llm_name: str | None = None,
        input_schema: dict[str, Any] | None = None,
    ) -> Callable:
        """装饰器——将 async 函数注册为远程工具。

        从函数签名推断参数（名称、类型、默认值），从 docstring 的
        Google-style Args section 提取参数描述。显式传入的参数覆盖推断。
        """

        def decorator(fn: Callable) -> Callable:
            tool_name = name or getattr(fn, "__name__", "")
            tool_desc = description or _extract_description(fn)
            if input_schema is not None:
                if params:
                    raise ValueError("provide either params or input_schema")
                tool_params: list[ToolParam] = []
            else:
                tool_params = params or _infer_params(fn)

            spec = RemoteToolSpec(
                name=tool_name,
                description=tool_desc,
                llm_name=llm_name,
                params=tool_params,
                input_schema=input_schema,
            )
            self._tools[tool_name] = _ToolEntry(spec=spec, handler=fn)
            return fn

        return decorator

    def register_spec(self, spec: RemoteToolSpec, handler: Callable) -> None:
        """直接注册一个已构造好的工具规格（非装饰器方式）。"""
        self._tools[spec.name] = _ToolEntry(spec=spec, handler=handler)

    @property
    def specs(self) -> list[RemoteToolSpec]:
        return [entry.spec for entry in self._tools.values()]

    async def run(self) -> None:
        """连接 Gateway、注册工具、进入调用服务循环。

        WS 断连时抛出 ConnectionClosed。注册时已被新连接接替则抛出 ToolHostSuperseded。
        """
        ws_url = self.gateway_url.replace("http://", "ws://").replace(
            "https://", "wss://"
        )
        # client_id 来自调用方，须百分号编码——裸 & = # 空格等会破坏 URI
        ws_uri = f"{ws_url}/ws?client_id={quote(self.client_id, safe='')}"

        headers: dict[str, str] = {}
        if self.api_key:
            headers["Authorization"] = f"Bearer {self.api_key}"

        async with websockets.connect(
            ws_uri, additional_headers=headers, max_size=WS_MAX_SIZE
        ) as ws:
            # 1. 读 ConnectResponse
            first = await ws.recv()
            msg = json.loads(first)
            if msg.get("type") != "connected":
                raise ConnectionClosed(f"unexpected first frame: {first}")

            # 2. HTTP 注册工具
            await self._register_tools_http()
            self.ready.set()

            try:
                await self._serve(ws)
            finally:
                self.ready.clear()

    async def _register_tools_http(self) -> None:
        headers: dict[str, str] = {"X-Client-Id": self.client_id}
        if self.api_key:
            headers["Authorization"] = f"Bearer {self.api_key}"

        body: dict[str, Any] = {"tools": [spec.to_dict() for spec in self.specs]}
        if self.host_id is not None:
            body["host_id"] = self.host_id
        async with httpx.AsyncClient() as client:
            resp = await client.post(
                f"{self.gateway_url}/api/tools/register",
                json=body,
                headers=headers,
            )
            if resp.status_code == 200:
                return
            message = f"tool registration failed ({resp.status_code}): {resp.text}"
            if resp.status_code == 409:
                try:
                    error = resp.json()
                except ValueError:
                    error = None
                if (
                    isinstance(error, dict)
                    and error.get("error") == "tool_host_superseded"
                ):
                    raise ToolHostSuperseded(message)
            raise ConnectionClosed(message)

    async def _serve(self, ws: Any) -> None:
        """读循环：收 tool_call_request / tool_call_cancel 并回 tool_call_result。"""
        tasks: dict[str, asyncio.Task[None]] = {}
        try:
            async for raw in ws:
                try:
                    payload = json.loads(raw)
                except json.JSONDecodeError:
                    continue

                if not isinstance(payload, dict):
                    continue

                if payload.get("type") == "error":
                    message = payload.get("message")
                    _LOG.warning(
                        "Tool host received gateway error: %r",
                        message if isinstance(message, str) else None,
                    )
                    continue
                if payload.get("type") == "tool_call_cancel":
                    call_id = payload.get("call_id")
                    if isinstance(call_id, str):
                        task = tasks.get(call_id)
                        if task is not None:
                            task.cancel()
                    continue
                if payload.get("type") != "tool_call_request":
                    continue

                call_id = payload.get("call_id", "")
                tool_name = payload.get("name", "")
                arguments = payload.get("arguments", {})
                if (
                    not isinstance(call_id, str)
                    or not isinstance(tool_name, str)
                    or call_id in tasks
                ):
                    continue

                task = asyncio.create_task(
                    self._dispatch(ws, call_id, tool_name, arguments)
                )
                tasks[call_id] = task

                def discard(done: asyncio.Task[None], key: str = call_id) -> None:
                    if tasks.get(key) is done:
                        tasks.pop(key, None)

                task.add_done_callback(discard)
        except websockets.exceptions.ConnectionClosed as e:
            raise ConnectionClosed(f"WebSocket closed: {e}") from e
        finally:
            if tasks:
                done, pending = await asyncio.wait(tasks.values(), timeout=0.05)
                for task in pending:
                    task.cancel()
                await asyncio.gather(*done, *pending, return_exceptions=True)

        # async for 正常结束 = 对端关闭（ConnectionClosedOK 不抛异常）
        raise ConnectionClosed("WebSocket connection closed by gateway")

    async def _dispatch(
        self, ws: Any, call_id: str, tool_name: str, arguments: Any
    ) -> None:
        entry = self._tools.get(tool_name)
        if entry is None:
            output = ToolOutput(f"unknown tool: {tool_name}", is_error=True)
        elif not isinstance(arguments, dict):
            output = ToolOutput("tool arguments must be a JSON object", is_error=True)
        else:
            try:
                result = await entry.handler(**arguments)
                output = (
                    result
                    if isinstance(result, ToolOutput)
                    else ToolOutput(str(result))
                )
            except asyncio.CancelledError:
                raise
            except Exception as e:
                output = ToolOutput(str(e), is_error=True)
        await ws.send(_result_text(call_id, output))


def _result_text(call_id: str, output: ToolOutput) -> str:
    frame: dict[str, Any] = {
        "type": "tool_call_result",
        "call_id": call_id,
        "result": output.result,
        "is_error": output.is_error,
    }
    try:
        if not isinstance(output.result, str) or not isinstance(output.is_error, bool):
            raise TypeError("invalid tool result")
        if output.media:
            if (
                len(output.media) > _MAX_IMAGES
                or sum(len(image.data) for image in output.media)
                > _MAX_MEDIA_MIB * 1024 * 1024
            ):
                raise ValueError("media limit exceeded")
            frame["media"] = [image.to_dict() for image in output.media]
        text = json.dumps(frame, ensure_ascii=False, separators=(",", ":"))
        if len(text.encode("utf-8")) <= WS_MAX_SIZE:
            return text
        reason = f"remote tool result exceeds the {WS_MAX_SIZE} byte WebSocket limit"
    except (AttributeError, TypeError, ValueError):
        reason = (
            f"invalid remote tool output (expected text and up to {_MAX_IMAGES} images, "
            f"{_MAX_MEDIA_MIB} MiB total)"
        )
    _LOG.warning("%s", reason)
    return json.dumps(
        {
            "type": "tool_call_result",
            "call_id": call_id,
            "result": reason,
            "is_error": True,
        }
    )


# ── 内部 ──────────────────────────────────────────────────────


class _ToolEntry:
    __slots__ = ("spec", "handler")

    def __init__(self, spec: RemoteToolSpec, handler: Callable) -> None:
        self.spec = spec
        self.handler = handler


_TYPE_MAP: dict[type, str] = {
    str: "string",
    int: "integer",
    float: "number",
    bool: "boolean",
    list: "array",
    dict: "object",
}


def _hint_to_type(hint: object) -> tuple[str, str | None]:
    """将 type hint 转为 (param_type, items)。处理泛型和 Optional。"""
    import typing
    from types import UnionType

    if hint is None or hint is inspect.Parameter.empty:
        return ("string", None)

    # 直接基本类型
    if isinstance(hint, type) and hint in _TYPE_MAP:
        return (_TYPE_MAP[hint], None)

    origin = typing.get_origin(hint)

    # list[str] / list[int]
    if origin is list:
        args = typing.get_args(hint)
        items = _TYPE_MAP.get(args[0], "string") if args else "string"
        return ("array", items)

    # dict[str, Any] 等映射类型 → object
    if origin is dict:
        return ("object", None)

    # Optional[X] / X | None — unwrap to inner type
    if origin is typing.Union or isinstance(hint, UnionType):
        args = [a for a in typing.get_args(hint) if a is not type(None)]
        if args:
            return _hint_to_type(args[0])
        return ("string", None)

    return ("string", None)


def _extract_description(fn: Callable) -> str:
    """从 docstring 提取首段作为工具描述。"""
    doc = inspect.getdoc(fn) or ""
    # 首段 = 到第一个空行或 Args: 之前
    lines: list[str] = []
    for line in doc.split("\n"):
        stripped = line.strip()
        if stripped.lower().startswith("args:") or stripped == "" and lines:
            break
        if stripped:
            lines.append(stripped)
    return " ".join(lines)


def _infer_params(fn: Callable) -> list[ToolParam]:
    """从函数签名 + docstring Args section 推断参数列表。"""
    import typing

    sig = inspect.signature(fn)
    try:
        hints = typing.get_type_hints(fn)
    except Exception:
        hints = {}
    arg_docs = _parse_args_section(inspect.getdoc(fn) or "")

    params: list[ToolParam] = []
    for param_name, param in sig.parameters.items():
        if param_name in ("self", "cls"):
            continue

        hint = hints.get(param_name)
        param_type, items = _hint_to_type(hint)

        default = None
        if param.default is not inspect.Parameter.empty:
            default = param.default

        params.append(
            ToolParam(
                name=param_name,
                type=param_type,
                description=arg_docs.get(param_name, ""),
                default=default,
                items=items,
            )
        )
    return params


def _parse_args_section(doc: str) -> dict[str, str]:
    """解析 Google-style docstring 的 Args section。

    格式：
        Args:
            name: description
            other: description
                continuation line
    """
    result: dict[str, str] = {}
    in_args = False
    current_name: str | None = None

    for line in doc.split("\n"):
        stripped = line.strip()

        if stripped.lower().startswith("args:"):
            in_args = True
            continue

        if in_args:
            # 新 section 开始（Returns:, Raises:, 等）
            if stripped and stripped.endswith(":") and not stripped.startswith(" "):
                if re.match(r"^[A-Z]\w*:", stripped):
                    break

            # 参数行：name: description
            match = re.match(r"^(\w+)\s*(?:\([^)]*\))?\s*:\s*(.*)", stripped)
            if match:
                current_name = match.group(1)
                result[current_name] = match.group(2).strip()
            elif current_name and stripped:
                # 续行
                result[current_name] += " " + stripped

    return result
