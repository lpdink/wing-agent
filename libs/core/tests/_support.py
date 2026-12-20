"""测试共享的普通 helper（非 fixture）。

跨多个测试文件重复出现的构造与假对象放这里；按 pytest fixture 生命周期需要
setup/teardown 的东西放 `conftest.py`。本模块只被测试 import，不被收集。

仓库级门禁（读 checkout、跑 `make -n`、扫 `crates/**` 源码）与 runtime 单测同目录，
是本目录既有约定（`test_layering.py` 起就是这样）：它们要在 `make test-python` 下跑，
也要 `from _support import ...`，拆子包只会多一层 conftest。分界靠命名与归位：本文件里
:data:`REPO_ROOT` / :func:`git_ls_files` / :data:`ABSENT_TREE_ROOTS` 是给仓库级门禁的
checkout 工具，其余是 runtime 假对象与构造——新增符号时按这两类放。
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import struct
import subprocess
import time
from collections.abc import AsyncIterator, Callable, Generator, Sequence
from datetime import date, datetime, time as day_time
from pathlib import Path
from typing import Any
from unittest.mock import MagicMock, patch

from wing.audit.recorder import AuditRecorder
from wing.chain import TrackedList
from wing.config import ApiKeyEntry, AuthConfig, ProviderConfig
from wing.context import Compactor, ContextManager
from wing.event import (
    LLMCallMetricsEvent,
    ToolCallResultEvent,
    UserMessageAcceptedEvent,
)
from wing.event_bus import event_bus
from wing.provider.anthropic import AnthropicProvider
from wing.provider.openai import OpenAICompatProvider
from wing.runtime import WingRuntime
from wing.schema import (
    ChainNode,
    LLMResponse,
    LLMUsage,
    MediaRef,
    Message,
    TextBlock,
    Tool,
    ToolCall,
    ToolParam,
)
from wing.spill import spill_dir
from wing.store.file import FileMessageLog

REPO_ROOT = Path(__file__).resolve().parents[3]
"""仓库根：`libs/core/tests/<this>.py` 上溯三级。仓库级门禁（文档 / 脚本 / Makefile）用它定位。"""

#: 可能整体不在的文档树根（文档被移走时）：markdown 链接门禁拿它判落点，代码路径指针门禁
#: 拿它约束判据。改这一份等于同时改两处判据。
ABSENT_TREE_ROOTS = frozenset({"docs", ".agents"})


def git_ls_files(*patterns: str, root: Path = REPO_ROOT) -> list[str] | None:
    """`git ls-files` 的仓库相对名；不是 git checkout（没有 git / 不是仓库）时返回 None。"""
    try:
        result = subprocess.run(
            ["git", "ls-files", "-z", *patterns],
            cwd=root,
            capture_output=True,
            check=False,
        )
    except OSError:  # 没有 git 可执行文件
        return None
    if result.returncode != 0:
        return None
    return result.stdout.decode(errors="surrogateescape").split("\0")


def reset_event_bus() -> None:
    """清空总线及会话管理器的订阅，仅用于不跨重置复用管理器的测试。"""
    event_bus._subscribers.clear()
    for client_id in event_bus.routing_table:
        event_bus.route_detach_client(client_id)


# ── 会话 / 上下文 ─────────────────────────────────────────────


def seed_messages(session: Any, *contents: str) -> None:
    """向会话上下文写入若干消息（不经 LLM）：偶数下标 = user，奇数 = assistant。"""
    for i, content in enumerate(contents):
        if i % 2 == 0:
            session.context_manager.add_message(Message(role="user", content=content))
        else:
            session.context_manager.add_message(
                Message(role="assistant", content_blocks=[TextBlock(text=content)])
            )


def default_compactor() -> Compactor:
    """测试默认压缩器（窗口 100k / 保留 20k）。"""
    return Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)


def make_cm(
    tmp_dir: Path,
    *,
    session_id: str = "test-session",
    compactor: Any,
    system_prompt: str = "You are a helpful assistant.",
) -> ContextManager:
    """在 `tmp_dir` 下落一个 FileMessageLog，装配一个测试用 ContextManager。

    `compactor` 原样透传（含 `None` = 不要 compactor）——各测试对「缺省」的定义不同，
    默认值留在各自的 `_make_cm` 里。
    """
    messages: TrackedList[ChainNode] = TrackedList(FileMessageLog(tmp_dir / session_id))
    return ContextManager(
        session_id=session_id,
        messages=messages,
        system_prompt=system_prompt,
        compactor=compactor,
    )


def make_tool(
    name: str,
    fn: Callable[..., Any],
    *,
    description: str | None = None,
    params: Sequence[ToolParam] | None = None,
    namespace: str = "default",
    output_schema: dict[str, Any] | None = None,
) -> Tool:
    """最小化 Tool；`params` 缺省 = 一个名为 `input` 的字符串参数。"""
    return Tool(
        name=name,
        namespace=namespace,
        description=description or f"Test tool: {name}",
        params=(
            list(params)
            if params is not None
            else [ToolParam(name="input", type="string", description="input")]
        ),
        function=fn,
        output_schema=output_schema,
    )


# ── provider / SSE ────────────────────────────────────────────


def openai_sse(chunks: list[dict[str, Any]], *, done: bool = True) -> list[str]:
    """OpenAI 风格 SSE 行；`done=True` 结尾补 `data: [DONE]`（终态帧）。"""
    lines: list[str] = []
    for chunk in chunks:
        lines.append(f"data: {json.dumps(chunk)}")
        lines.append("")
    if done:
        lines.append("data: [DONE]")
        lines.append("")
    return lines


def anthropic_sse(events: list[dict[str, Any]]) -> list[str]:
    """Anthropic 风格 SSE 行（`event:` + `data:`）。"""
    lines: list[str] = []
    for event in events:
        lines.append(f"event: {event.get('type', 'unknown')}")
        lines.append(f"data: {json.dumps(event)}")
        lines.append("")
    return lines


def openai_provider(
    name: str, *, base_url: str = "https://api.example.com", **config_kwargs: object
) -> OpenAICompatProvider:
    """指向假 base_url 的 OpenAI 兼容 provider（不发真请求）。"""
    return OpenAICompatProvider(
        ProviderConfig(
            name=name,
            protocol="openai",
            base_url=base_url,
            api_key="sk-test",
            **config_kwargs,  # ty: ignore[invalid-argument-type]
        )
    )


def anthropic_provider(
    name: str, *, base_url: str = "https://api.anthropic.com", **config_kwargs: object
) -> AnthropicProvider:
    """指向假 base_url 的 Anthropic provider（不发真请求）。"""
    return AnthropicProvider(
        ProviderConfig(
            name=name,
            protocol="anthropic",
            base_url=base_url,
            api_key="sk-test",
            **config_kwargs,  # ty: ignore[invalid-argument-type]
        )
    )


async def mock_generate(*args: Any, **kwargs: Any) -> AsyncIterator[LLMResponse]:
    """Mock LLM generate：一条纯文本响应（无 tool calls），结束 turn。

    最终 chunk 必须携带权威 `content_blocks`——无效轮次会触发重试。
    """
    yield LLMResponse(
        content="ok",
        content_blocks=[TextBlock(text="ok")],
        usage=LLMUsage(prompt_tokens=10, completion_tokens=5),
    )


# ── 轮询 ──────────────────────────────────────────────────────


async def wait_until_async(
    pred: Callable[[], bool], timeout: float = 5.0, *, msg: str | None = None
) -> None:
    """轮询等待 `pred()` 为真（超时抛 `TimeoutError`；`msg` 进异常文案）。

    上限是**秒级**：慢机器只是等得久，不会因为"没睡够"而失败。
    """

    async def _inner() -> None:
        while not pred():
            await asyncio.sleep(0.005)

    try:
        await asyncio.wait_for(_inner(), timeout)
    except TimeoutError as exc:
        raise TimeoutError(msg or f"condition not met within {timeout}s") from exc


def wait_until_sync(pred: Callable[[], bool], timeout: float = 3.0) -> bool:
    """轮询等待 `pred()` 为真；超时返回最后一次求值结果。"""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if pred():
            return True
        time.sleep(0.01)
    return pred()


# ── 事件 sink 替身 ────────────────────────────────────────────


class RecordingSink:
    """最小 AgentEventSink 替身：只记工具起止，供执行器单测注入。"""

    def __init__(self) -> None:
        self.finished: list[dict[str, Any]] = []

    def tool_started(self, tc: ToolCall) -> None:
        pass

    def tool_finished(
        self,
        tc: ToolCall,
        result: str,
        *,
        success: bool,
        model: str,
        media: list[MediaRef] | None = None,
        structured_content: dict | None = None,
        duration_ms: int | None = None,
        interrupted: bool = False,
    ) -> None:
        self.finished.append(
            {
                "id": tc.id,
                "name": tc.name,
                "result": result,
                "success": success,
                "media": media,
                "structured_content": structured_content,
            }
        )


# ── 媒体 ──────────────────────────────────────────────────────


def png_bytes(width: int = 4, height: int = 4, payload: bytes = b"") -> bytes:
    """最小 PNG 前缀 + 可选载荷：只求字节事实（magic / 头部尺寸 / sha256），不真解码。"""
    return (
        b"\x89PNG\r\n\x1a\n"
        + struct.pack(">I", 13)
        + b"IHDR"
        + struct.pack(">II", width, height)
        + b"\x08\x06\x00\x00\x00"
        + payload
    )


#: 最小 PNG 头（sig + IHDR 长度/类型/宽高/位深色型压缩滤波隔行）的字节数。
PNG_HEADER_LEN = len(png_bytes())


# ── gateway ───────────────────────────────────────────────────


def gateway_auth_config(
    auth_enabled: bool = False, keys: list[ApiKeyEntry] | None = None
) -> MagicMock:
    """只填 `gateway.auth` 的 mock Config（`GatewayServer.auth_config` 读它）。"""
    config = MagicMock()
    config.gateway.auth = AuthConfig(enabled=auth_enabled, keys=keys or [])
    return config


@contextlib.contextmanager
def gateway_server(tmp_path: Path, monkeypatch: Any) -> Generator[Any, None, None]:
    """独立 sessions 根 + 真实 `WingRuntime` 的 `GatewayServer`（`load_config` 打替身）。

    鉴权关闭；其余配置字段保持 `MagicMock` 的宽容行为。不起 uvicorn——调用方自己套
    `TestClient`，并按需包装 ASGI app。**sessions 根 = `tmp_path / "sessions"`**（本函数
    设置 `WING_SESSIONS_PATH`）；调用方要断言落点请用 `sessions_root()`，不要自己拼。
    """
    from wing.gateway.server import GatewayServer

    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    with patch("wing.gateway.server.load_config") as mock_load_config:
        mock_load_config.return_value = gateway_auth_config()
        server = GatewayServer()
    server.runtime = WingRuntime()
    yield server


def sessions_root() -> Path:
    """当前测试的 sessions 根（与 runtime 构造时同一个配置解析口）。"""
    from wing.config import get_config

    return get_config().sessions.resolved_path()


class BodyWatcher:
    """ASGI 包装：记录下游从 `receive` 拉走的每一条消息（「先校验、后收包」的观测面）。"""

    def __init__(self, app: Any) -> None:
        self.app = app
        self.messages: list[dict[str, Any]] = []

    async def __call__(self, scope: Any, receive: Any, send: Any) -> None:
        async def counting_receive() -> Any:
            message = await receive()
            self.messages.append(message)
            return message

        await self.app(scope, counting_receive, send)

    def request_bodies(self) -> list[bytes]:
        return [
            m.get("body", b"") for m in self.messages if m["type"] == "http.request"
        ]


def spill_file(
    wing_home: Path, name: str, *, age_days: float = 0.0, size: int = 10
) -> Path:
    """在 ``wing_home`` 的溢写目录里造一个溢写文件，mtime 拨到 ``age_days`` 天前。

    ``wing_home`` 是 ``get_wing_home()`` 的返回值；文件落在 ``wing.spill.spill_dir``。
    """
    tmp_dir = spill_dir(wing_home)
    tmp_dir.mkdir(parents=True, exist_ok=True)
    path = tmp_dir / name
    path.write_bytes(b"x" * size)
    stamp = time.time() - age_days * 86400.0
    os.utime(path, (stamp, stamp))
    return path


def media_dir(session_id: str) -> Path:
    """会话的媒体对象目录（`<sessions-root>/<sid>/media`）。"""
    return sessions_root() / session_id / "media"


# ── 审计播种（用量统计类测试共用）────────────────────────────
#
# 一律走生产写入路径 `AuditRecorder`：测的是「事件 → 行 → 聚合」这条链，不是 SQLite。


def local_time(day: date, hour: int = 12) -> datetime:
    """某天某点的**本地 naive** 时刻（审计事件的 `created_at`，即事实发生时刻）。"""
    return datetime.combine(day, day_time(hour, 0))


def seed_llm_call(
    session_id: str | None,
    at: datetime,
    *,
    model: str = "gpt-4",
    provider: str = "default",
    prompt: int = 100,
    completion: int = 10,
    cached: int = 40,
    duration_ms: int = 500,
) -> None:
    """写一行 `audit_llm_call`（带使用量的一帧）；`session_id=None` = 无会话的调用行。"""
    AuditRecorder().on_event(
        LLMCallMetricsEvent(
            session_id=session_id,
            request_id="req",
            model=model,
            provider=provider,
            prompt_tokens=prompt,
            completion_tokens=completion,
            cached_tokens=cached,
            first_chunk_rt_ms=12.0,
            tokens_per_sec=30.0,
            duration_ms=duration_ms,
            created_at=at,
        )
    )


def seed_tool_call(
    session_id: str,
    at: datetime,
    *,
    tool_name: str = "Bash",
    success: bool = True,
    duration_ms: int = 30,
) -> None:
    """写一行 `audit_tool_call`（一次真实执行）。"""
    AuditRecorder().on_event(
        ToolCallResultEvent(
            session_id=session_id,
            request_id="req",
            tool_name=tool_name,
            tool_args={},
            tool_call_id="tc",
            tool_result="ok",
            tool_success=success,
            tool_media=[],
            duration_ms=duration_ms,
            created_at=at,
        )
    )


def seed_user_message(session_id: str, at: datetime) -> None:
    """写一行 `audit_user_message`（一次被接受的用户输入）。"""
    AuditRecorder().on_event(
        UserMessageAcceptedEvent(session_id=session_id, content="hi", created_at=at)
    )


#: 并行度旋钮：宿主机上 export 过的取值不该渗进「按核数算并行度」的断言。
#: 新增旋钮时加到这里（环境变量赢过 Makefile 的 `?=`，漏一个就是假红）。
PARALLELISM_KNOBS = (
    "WING_TEST_SERIAL",
    "WING_TEST_BUDGET_PYTEST",
    "WING_TEST_BUDGET_RUST",
    "PYTEST_WORKERS",
    "PROBE_WORKERS",
)


def fake_getconf_env(tmp_path: Path, cores: int, **extra: str) -> dict[str, str]:
    """PATH 前置一个假 ``getconf``（只回答核数），用于测「按核数算并行度」的脚本与公式。

    返回可直接传给 ``subprocess.run(env=...)`` 的环境：:data:`PARALLELISM_KNOBS` 先清掉，
    再按 ``extra`` 覆盖。
    """
    shim = tmp_path / "fake-bin"
    shim.mkdir(exist_ok=True)
    getconf = shim / "getconf"
    getconf.write_text(f"#!/bin/sh\necho {cores}\n", encoding="utf-8")
    getconf.chmod(0o755)
    env = dict(os.environ)
    env["PATH"] = f"{shim}{os.pathsep}{env.get('PATH', '')}"
    for name in PARALLELISM_KNOBS:
        env.pop(name, None)
    env.update(extra)
    return env
