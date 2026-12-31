"""假 Provider —— 进程内 aiohttp 应用（设计与 io 都不依赖 wing）。

实现 OpenAI 兼容和 Anthropic 流式协议子集：

- ``POST /v1/chat/completions``：``stream=true`` 走 SSE（见 ``sse.py``），
  ``stream=false`` 返回完整 message JSON（**压缩调用走非流式**，必须支持）；
- ``POST /v1/messages``：Anthropic 流式文本与工具调用；``stream=false`` 返回
  Anthropic 非流式 ``message``（压缩调用在 Anthropic 协议下同样走非流式）。
- ``POST /<prefix>/v1/chat/completions``（``path_prefixes`` 给定的每个前缀）：
  同一条处理链的第二入口——**附加 provider**（跨 provider 场景）的 base_url 指
  到这里，「这次调用打到哪个 provider」由请求留档的 ``path`` 判定。

远端模型发现（``GET /v1/models``）已退役：网关的模型目录来自配置声明，假
Provider 不再需要应答模型列表。

剧本按 model 名路由（``ScriptRegistry``），每次入站请求消费一个 Turn；
未注册 / 剧本耗尽 → 5xx + 可读报告（含模型名与已消费/总 Turn 数）。
请求一律先留档（``RequestLog``）再路由——连"打错模型"的请求也留档。

刻意不用 uvicorn / FastAPI：假 Provider 是**同进程**对象
与测试进程共享事件循环，断言可以同步读它的状态。
"""

from __future__ import annotations

import asyncio
import socket
import time
from collections.abc import Awaitable, Callable, Generator, Sequence
from contextlib import contextmanager
from dataclasses import dataclass
from functools import partial
from typing import Any

from aiohttp import web

from wing_probe.provider.request_log import RequestLog
from wing_probe.provider.script import (
    Script,
    ScriptError,
    ScriptRegistry,
    ScriptedHTTPError,
    Turn,
)
from wing_probe.provider.sse import (
    SSE_CONTENT_TYPE,
    SSEFrame,
    anthropic_message_response,
    anthropic_stream_frames,
    completion_response,
    stream_frames,
)

CHAT_PATH = "/v1/chat/completions"
MESSAGES_PATH = "/v1/messages"
_FIRST_CONTENT_GATE_TIMEOUT = 30.0
_DISCONNECT_POLL = 0.05


@dataclass(frozen=True, slots=True)
class FrameEmit:
    """一帧被交给传输层之前的时刻（``FakeProvider.frame_emits`` 的条目）。

    ``request_index`` 是 ``RequestLog`` 留档的全局 ``index``（不是 ``model_index``）。
    ``frame_index`` 从 0 起、只数 ``data: {json}`` **对象载荷帧**（``[DONE]`` 与
    ``Turn.noise`` 的原样噪声帧都不计）。不带噪声的剧本里它等于客户端 SSE 解析器
    读到的第几个事件（0 是 role 空帧）；噪声块若自带 ``data:`` 行，客户端仍会产出
    事件而账本不记，逐位配对因此只在无噪声剧本上成立。``at`` 是该帧写之前的绝对
    ``time.monotonic()``（与 ``LoggedRequest.at`` 同原点；``watch`` 的 ``Event.at`` 则是
    相对 ``env.started_at`` 的）。

    ``kind`` 是这一帧的**通道标记**（与 :data:`wing_probe.provider.sse.FRAME_KINDS` 同一个
    词表，取值由 ``sse.stream_frames`` 组装该帧时确定）——按它筛出与客户端事件可配对的帧:

    - ``content``：``delta.content`` 增量 → 客户端 ``text`` 事件（每个内容帧一条）；
    - ``thinking``：``delta.reasoning_content`` 增量 → 客户端 ``reasoning`` 事件；
    - ``tool_call``：``delta.tool_calls[]`` 增量 → 客户端 ``tool_call_stream`` 事件；
    - ``meta``：role 空帧 / finish_reason 帧 / usage 帧——**不产生**任何客户端 delta 事件。
    """

    request_index: int
    frame_index: int
    at: float
    kind: str


def _error_response(status: int, message: str, *, code: str) -> web.Response:
    """OpenAI 形态的错误体（``error.message`` 是可读报告文本）。"""
    return web.json_response(
        {"error": {"message": message, "type": "probe_error", "code": code}},
        status=status,
    )


def _http_error_response(
    error: ScriptedHTTPError, headers: dict[str, str]
) -> web.Response:
    """剧本指定的上游错误：状态码与 body 原样回给客户端（不解析、不包装）。

    不声明 ``application/json``：body 是剧本给的原样文本，网关只读 ``resp.text``
    不解析它，替它声称一个媒体类型只会是假的。
    """
    return web.Response(status=error.status, text=error.body, headers=headers)


class FakeProvider:
    """按剧本吐确定分片的假 Provider（同进程 aiohttp）。"""

    def __init__(
        self,
        *,
        host: str = "127.0.0.1",
        port: int = 0,
        path_prefixes: Sequence[str] = (),
    ) -> None:
        self.host = host
        self.path_prefixes = tuple(entry.strip("/") for entry in path_prefixes)
        """附加 provider 的路径前缀（``<prefix>/v1/chat/completions`` 也指向本 app）。

        ``ProbeEnv`` 由 ``extra_providers`` 的 name 生成它们；每个前缀对应配置里
        一个附加 provider 的 base_url，请求留档的 ``path`` 因此能判定归属。
        """
        self.scripts = ScriptRegistry()
        """model → Script 路由表。"""
        self.requests = RequestLog()
        """入站请求留档。"""
        self._emits_by_request: dict[int, list[FrameEmit]] = {}
        """唯一的发射时刻账本：``request_index`` → 该请求按 ``frame_index`` 升序的记录。"""
        self._emits_generation: int | None = None
        """写下第一帧时 ``requests`` 的 generation（检测序号复用）。"""
        self._first_content_gates: dict[str, tuple[asyncio.Event, asyncio.Event]] = {}
        self._port = port
        self._runner: web.AppRunner | None = None
        self._site: web.SockSite | None = None
        self._socket: socket.socket | None = None

    # ── 生命周期 ────────────────────────────────────────────

    @property
    def started(self) -> bool:
        return self._runner is not None

    @property
    def port(self) -> int:
        """真实监听端口（``port=0`` 时由 OS 分配，start() 后读回）。"""
        return self._port

    @property
    def url(self) -> str:
        return f"http://{self.host}:{self._port}"

    @property
    def base_url(self) -> str:
        """OpenAI 兼容根（provider 配置里的 ``base_url``）。"""
        return f"{self.url}/v1"

    async def start(self) -> FakeProvider:
        """起服务（``port=0`` → OS 分配，读回真实端口）。"""
        if self._runner is not None:
            return self
        app = web.Application()
        app.router.add_post(CHAT_PATH, self._handle_completion)
        app.router.add_post(MESSAGES_PATH, self._handle_completion)
        for prefix in self.path_prefixes:
            app.router.add_post(f"/{prefix}{CHAT_PATH}", self._handle_completion)
        self._runner = web.AppRunner(app, access_log=None)
        await self._runner.setup()

        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind((self.host, self._port))
        sock.listen(128)
        sock.setblocking(False)
        self._socket = sock
        self._port = int(sock.getsockname()[1])
        self._site = web.SockSite(self._runner, sock)
        await self._site.start()
        return self

    async def stop(self) -> None:
        """停止服务（幂等；未启动时无害）。"""
        if self._site is not None:
            await self._site.stop()
            self._site = None
        if self._runner is not None:
            await self._runner.cleanup()
            self._runner = None
        if self._socket is not None:
            self._socket.close()
            self._socket = None

    async def __aenter__(self) -> FakeProvider:
        return await self.start()

    async def __aexit__(self, *_: Any) -> None:
        await self.stop()

    # ── 剧本注册 ────────────────────────────────────────────

    def register(self, model: str, script: Script) -> Script:
        """注册某 model 的剧本（重复注册抛 ``ValueError``）。"""
        return self.scripts.register(model, script)

    def models(self) -> list[str]:
        return self.scripts.models()

    @contextmanager
    def hold_first_content(self, model: str) -> Generator[asyncio.Event, None, None]:
        """暂停同模型下一条有正文的流式请求，yield 首个正文帧到达写入点的信号。

        同模型只接受一个待领取的闸门。响应头和正文前的帧照常发送。
        退出观察块时放行，观察的截止时间应早于服务端 30 秒兜底。
        """
        if model in self._first_content_gates:
            raise ValueError(f"first content already held for {model!r}")
        reached, release = asyncio.Event(), asyncio.Event()
        gate = (reached, release)
        self._first_content_gates[model] = gate
        try:
            yield reached
        finally:
            if self._first_content_gates.get(model) is gate:
                del self._first_content_gates[model]
            release.set()

    # ── 发射时刻账本 ────────────────────────────────────────

    @property
    def frame_emits(self) -> tuple[FrameEmit, ...]:
        """全部逐帧发射时刻的只读快照（按 ``request_index`` 再 ``frame_index`` 升序）。

        账本按请求组织，这个视图在**访问时**拍平——它服务于测试与交叉核对，每次访问
        O(总帧数)，不要放进帧循环。测量器件而非日志：只增不减、不落盘、无上界，规模由
        场景的「请求数 × 每轮帧数」决定（约百 B / 0.35µs 一条）；要一份干净账本就新建
        provider——账本与请求留档共享一个号空间，清掉留档就再也归不了因（见
        :meth:`emits_for`）。
        """
        self._require_unreused_indices()
        return tuple(
            emit
            for request_index in sorted(self._emits_by_request)
            for emit in self._emits_by_request[request_index]
        )

    def emits_for(self, request_index: int) -> list[float]:
        """某次请求的逐帧发射时刻（按 ``frame_index`` 升序，绝对 ``time.monotonic()``）。

        ``request_index`` 传 :class:`FrameEmit` 说的那个全局留档序号。没有帧的请求——
        非流式压缩调用，或在产出任何帧之前就失败（剧本耗尽 5xx）——返回空列表；从未
        留档的下标抛 ``IndexError``：打错下标会得到一张「好看的空表」，那比报错贵得多。
        直接读该请求的桶（不扫全表），返回副本。
        """
        self._require_unreused_indices()
        recorded = len(self.requests)
        if request_index < 0 or request_index >= recorded:
            raise IndexError(
                f"request #{request_index} out of range "
                f"({recorded} request(s) recorded)"
            )
        return [emit.at for emit in self._emits_by_request.get(request_index, ())]

    def _require_unreused_indices(self) -> None:
        """留档被清过就拒绝出账：``clear()`` 让序号从 0 重新发号，账本里的帧随之无法归因。"""
        if (
            self._emits_generation is not None
            and self.requests.generation != self._emits_generation
        ):
            raise RuntimeError(
                "the request log was cleared after frames were recorded: request "
                "indices are reissued from 0, so the ledger's emissions can no longer "
                "be attributed to a request (build a fresh provider instead)"
            )

    # ── HTTP ───────────────────────────────────────────────

    async def _handle_completion(self, request: web.Request) -> web.StreamResponse:
        try:
            body = await request.json()
        except (ValueError, UnicodeDecodeError) as exc:
            return _error_response(
                400, f"request body is not valid JSON: {exc}", code="invalid_json"
            )
        if not isinstance(body, dict):
            return _error_response(
                400, "request body must be a JSON object", code="invalid_json"
            )

        raw_model = body.get("model")
        model = raw_model if isinstance(raw_model, str) else ""
        logged = self.requests.record(
            body, model=model, path=request.path, headers=request.headers
        )
        if self._emits_generation is None:
            self._emits_generation = self.requests.generation
        headers = {"x-request-id": f"probe-{logged.index}"}

        try:
            turn, turn_index = self.scripts.consume(model)
        except ScriptError as exc:
            return _error_response(
                500, f"{exc}\n{self.scripts.describe()}", code=exc.code
            )

        if turn.http_error is not None:
            return _http_error_response(turn.http_error, headers)

        completion_id = f"chatcmpl-probe-{logged.index}"
        created = int(logged.at_wall)
        if logged.stream:
            return await self._stream_turn(
                request,
                turn,
                turn_index=turn_index,
                model=model,
                completion_id=completion_id,
                created=created,
                headers=headers,
                request_index=logged.index,
            )
        # 非流式也撑得住"响应未到"的窗口：压缩这类非流式调用没有分片可断，只靠
        # 首帧前的那一段等待（``first_delay`` 优先，其次 ``delay``）表达慢调用。
        delay = turn.first_delay if turn.first_delay is not None else turn.delay
        delay = max(delay, turn.header_delay)
        if delay:
            await self._wait_delay(request, delay)
        anthropic = request.path.endswith(MESSAGES_PATH)
        payload = (
            anthropic_message_response(
                turn,
                turn_index=turn_index,
                model=model,
                message_id=f"msg-probe-{logged.index}",
            )
            if anthropic
            else completion_response(
                turn,
                turn_index=turn_index,
                model=model,
                completion_id=completion_id,
                created=created,
            )
        )
        return web.json_response(payload, headers=headers)

    async def _stream_turn(
        self,
        request: web.Request,
        turn: Turn,
        *,
        turn_index: int,
        model: str,
        completion_id: str,
        created: int,
        headers: dict[str, str],
        request_index: int,
    ) -> web.StreamResponse:
        # 两种编码器都用 Turn.content_chunks，空文本不生成正文帧。
        response = web.StreamResponse(
            status=200,
            headers={
                "Content-Type": SSE_CONTENT_TYPE,
                "Cache-Control": "no-cache",
                **headers,
            },
        )
        if turn.header_delay:
            # 响应头之前就等：客户端的首块超时（timeout_first_chunk）包住整个
            # "请求到响应头"的窗口，因此这个相位才能触发它。等过了头也没人收
            # （客户端已按超时断开）是常态，不是错误。
            await self._wait_delay(request, turn.header_delay)
        try:
            await response.prepare(request)
        except ConnectionResetError:
            return response
        # 闸门在响应头交出之后才领取：与 ``header_delay`` 同轮时不会被"领取后放弃"
        # （那会让 ``reached`` 永不置位，场景只能靠自身超时兜底）。
        first_content_gate = (
            self._first_content_gates.pop(model, None) if turn.text else None
        )
        if request.path.endswith(MESSAGES_PATH):
            frames = anthropic_stream_frames(
                turn,
                turn_index=turn_index,
                model=model,
                message_id=f"msg-probe-{request_index}",
            )
        else:
            frames = stream_frames(
                turn,
                turn_index=turn_index,
                model=model,
                completion_id=completion_id,
                created=created,
            )
        before_first_content = (
            partial(
                self._wait_for_release,
                request,
                *first_content_gate,
                model=model,
                request_index=request_index,
            )
            if first_content_gate is not None
            else None
        )
        try:
            await self._write_frames(
                response,
                frames,
                request_index=request_index,
                request=request,
                before_first_content=before_first_content,
            )
            await response.write_eof()
        except ConnectionResetError:
            # 客户端中途断开（interrupt 场景的常态）——不是错误。
            return response
        return response

    @staticmethod
    async def _wait_delay(request: web.Request, seconds: float) -> None:
        """可中止的等待：客户端一断就返回（不把 sleep 睡满）。

        响应头、非流式响应、流式帧都要守住剧本的延迟。客户端因超时、interrupt 或
        场景结束而断开后，继续等待只会拖长 teardown。
        """
        deadline = time.monotonic() + seconds
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return
            transport = request.transport
            if transport is None or transport.is_closing():
                return
            await asyncio.sleep(min(_DISCONNECT_POLL, remaining))

    async def _wait_for_release(
        self,
        request: web.Request,
        reached: asyncio.Event,
        release: asyncio.Event,
        *,
        model: str,
        request_index: int,
    ) -> None:
        reached.set()
        try:
            async with asyncio.timeout(_FIRST_CONTENT_GATE_TIMEOUT):
                while not release.is_set():
                    # aiohttp 默认等下一次写入才报告断连，暂停期间需主动看 transport。
                    transport = request.transport
                    if transport is None or transport.is_closing():
                        raise ConnectionResetError
                    try:
                        async with asyncio.timeout(0.05):
                            await release.wait()
                    except TimeoutError:
                        pass
        except TimeoutError as exc:
            raise RuntimeError(
                f"first-content gate for model {model!r}, request probe-{request_index} "
                f"timed out after {_FIRST_CONTENT_GATE_TIMEOUT:g}s without release"
            ) from exc

    async def _write_frames(
        self,
        response: web.StreamResponse,
        frames: Sequence[SSEFrame],
        *,
        request_index: int,
        request: web.Request | None = None,
        before_first_content: Callable[[], Awaitable[None]] | None = None,
    ) -> None:
        """逐帧等待 + 写；每写成一帧登记一次发射时刻（``[DONE]`` 不登记）。"""
        frame_index = 0
        for frame in frames:
            if frame.delay:
                if request is None:
                    await asyncio.sleep(frame.delay)
                else:
                    await self._wait_delay(request, frame.delay)
                    if request.transport is None or request.transport.is_closing():
                        raise ConnectionResetError
            if before_first_content is not None and frame.kind == "content":
                await before_first_content()
                before_first_content = None
            payload = frame.encode()
            at = time.monotonic()
            await response.write(payload)
            if frame.data is None:
                continue
            self._emits_by_request.setdefault(request_index, []).append(
                FrameEmit(
                    request_index=request_index,
                    frame_index=frame_index,
                    at=at,
                    kind=frame.kind,
                )
            )
            frame_index += 1


__all__ = ["CHAT_PATH", "FakeProvider", "FrameEmit"]
