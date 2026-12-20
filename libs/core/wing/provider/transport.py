# wing/provider/transport.py
"""provider 层共享的传输管道与错误面（两个协议同构）。

- httpx client 构造（统一超时与连接池口径）；
- SSE 行解析与响应体闲置超时（OpenAI / Anthropic 流式共用）；
- HTTP / 流错误类型与 `raise_with_body`（错误 body 进异常现场）。

只做「传输」——协议差异（请求体与流事件语义）留在两个 provider 实现。
"""

from __future__ import annotations

import json
from collections.abc import AsyncGenerator, AsyncIterator, Awaitable, Callable
from dataclasses import dataclass

import httpx

from wing.common.clock import Clock, Deadline, coerce_clock, wait_for_deadline
from wing.common.logger import log

# ── httpx 构造 ──────────────────────────────────────────────────

# httpx 层超时是底层兜底——必须 > 应用层 timeout_total（默认 600s），否则非流式
# 调用（如压缩 LLM decode）会在 httpx 层先被杀。实际生效的超时由调用侧
# asyncio.wait_for（timeout_first_chunk / timeout_total）控制。
_DEFAULT_TIMEOUT = 1200.0
_CONNECT_TIMEOUT = 5.0

#: 连接池 keepalive 上限的天花板（httpx 默认值）。keepalive 超过连接上限没有意义，
#: 而调大连接上限不该顺带抬高空闲 socket 的驻留量——装配时取 min(见 make_http_limits)。
_KEEPALIVE_CAP = 20


def make_http_timeout() -> httpx.Timeout:
    """provider httpx client 的统一超时构造。"""
    return httpx.Timeout(_DEFAULT_TIMEOUT, connect=_CONNECT_TIMEOUT)


def make_http_limits(max_connections: int | None) -> httpx.Limits | None:
    """provider httpx client 的连接池上限；``None`` = 不设限，沿用 httpx 默认池。

    返回 ``None`` 时调用方**不得**传 ``limits=``：显式传一个近似默认的 ``Limits()``
    会把 httpx 的默认口径抄进本仓库，httpx 改默认即失真。
    """
    if max_connections is None:
        return None
    return httpx.Limits(
        max_connections=max_connections,
        max_keepalive_connections=min(max_connections, _KEEPALIVE_CAP),
    )


# ── SSE 行解析 ──────────────────────────────────────────────────

# 响应体闲置阈值（秒）：两次读取之间超过它即判定停滞。硬编码——健康的生成即便很慢也持续吐 token，而"响应头已到、
# 随后一字不发"只可能是坏连接或上游卡死。停滞抛 TimeoutError，交由既有 with_retry 重试（不另写重试逻辑）。
STREAM_IDLE_TIMEOUT = 120.0


@dataclass
class SSEEvent:
    """一个完整的 SSE 事件。"""

    event: str = ""
    data: str = ""


class SSEParser:
    """增量式 SSE 解析器。

    逐行喂入（feed），在遇到空行时产出完整事件。
    支持多行 data 拼接（用 \\n 连接）。
    """

    def __init__(self) -> None:
        self._event_type: str = ""
        self._data_lines: list[str] = []

    def feed(self, line: str) -> SSEEvent | None:
        """喂入一行（不含尾部换行符）。返回完整事件或 None。"""
        # 注释行（以 : 开头）——keep-alive ping 等
        if line.startswith(":"):
            return None

        # 空行 = 事件边界
        if not line:
            if self._data_lines:
                event = SSEEvent(
                    event=self._event_type,
                    data="\n".join(self._data_lines),
                )
                self._event_type = ""
                self._data_lines = []
                return event
            self._event_type = ""
            return None

        if ":" in line:
            field_name, _, value = line.partition(":")
            # SSE 规范：冒号后有一个可选空格
            if value.startswith(" "):
                value = value[1:]
        else:
            field_name = line
            value = ""

        if field_name == "data":
            self._data_lines.append(value)
        elif field_name == "event":
            self._event_type = value
        # 其他字段（id, retry）忽略

        return None


class _SSELineDecoder:
    """Split decoded text at LF, CRLF or CR and keep a partial line across reads."""

    def __init__(self) -> None:
        self._partial: list[str] = []
        self._skip_lf = False

    def decode(self, text: str) -> list[str]:
        if not text:
            return []
        if self._skip_lf:
            # The preceding CR already completed a line.
            text = text.removeprefix("\n")
            self._skip_lf = False
        if "\r" in text:
            self._skip_lf = text.endswith("\r")
            text = text.replace("\r\n", "\n").replace("\r", "\n")
        lines = text.split("\n")
        tail = lines.pop()
        if lines and self._partial:
            self._partial.append(lines[0])
            lines[0] = "".join(self._partial)
            self._partial.clear()
        if tail:
            self._partial.append(tail)
        return lines


async def _line_batches(
    chunks: AsyncIterator[str], timeout: float, context: str, clock: Clock
) -> AsyncIterator[list[str]]:
    decoder = _SSELineDecoder()
    while True:
        try:
            # Partial data does not extend the deadline. Any complete line,
            # including a comment, starts a fresh deadline on the next read.
            deadline = Deadline.after(clock, timeout)
            while not (
                lines := decoder.decode(
                    await wait_for_deadline(anext(chunks), deadline)
                )
            ):
                pass
        except StopAsyncIteration:
            return  # A partial line cannot terminate an SSE event.
        except TimeoutError:
            log.error(
                f"{context}: no complete SSE line for {timeout:.0f}s after response header — "
                f"treating the stream as stalled"
            )
            error = TimeoutError(
                f"{context} stalled: no complete SSE line for {timeout:.0f}s after response header"
            )
            error.__dict__["error_class"] = "stream_idle"
            raise error from None
        yield lines


async def parse_sse_stream(
    chunks: AsyncIterator[str],
    *,
    timeout: float = STREAM_IDLE_TIMEOUT,
    context: str = "LLM stream",
    clock: Clock | None = None,
) -> AsyncGenerator[SSEEvent]:
    """Parse SSE from decoded response batches, with a complete-line idle timeout."""
    parser = SSEParser()
    async for lines in _line_batches(chunks, timeout, context, coerce_clock(clock)):
        for line in lines:
            event = parser.feed(line)
            if event is not None:
                if event.data == "[DONE]":
                    return
                yield event


def parse_json_event(event: SSEEvent) -> dict | None:
    """将 SSE 事件的 data 解析为 JSON dict。解析失败返回 None。"""
    try:
        return json.loads(event.data)
    except ValueError:
        return None


# ── 错误面 ──────────────────────────────────────────────────────

_BODY_SNIPPET_LIMIT = 1000
_ERROR_SNIPPET_LIMIT = 200


def payload_error_snippet(data: dict) -> str:
    """200 响应里 `error` 字段的摘要（形如 ``": {...}"``；没有则空串）。

    部分兼容网关用 200 回错误体，响应解析于是退化成空响应——这条摘要给告警
    日志留现场（`ProviderStreamError` 之外，非流式也需要）。
    """
    detail = data.get("error")
    if not detail:
        return ""
    return f": {str(detail)[:_ERROR_SNIPPET_LIMIT]}"


class ProviderHTTPError(Exception):
    """模型 API 返回 4xx/5xx（携带响应 body）。"""

    def __init__(self, status_code: int, url: str, body: str) -> None:
        self.status_code = status_code
        self.url = url
        self.body = body
        snippet = body[:_BODY_SNIPPET_LIMIT] if body else "<empty body>"
        super().__init__(f"LLM API error {status_code} for url {url}: {snippet}")


class ProviderStreamError(Exception):
    """流中 error 事件（overloaded / rate limit / 中途终止等）。

    抛出后 with_retry 触发重试；重试耗尽经 loop 错误路径上报——截断轮次
    绝不作为成功 turn 提交。
    """

    error_class = "stream_error"

    def __init__(self, data: dict) -> None:
        self.data = data
        err = data.get("error") or {}
        super().__init__(f"LLM stream error: {err.get('message') or data}")


#: 4xx 里**还值得重试**的状态码：408 请求超时 / 425 Too Early / 429 限流。
#: 其余 4xx 是终态——model 名写错、key 过期、URL 写错、上下文超窗，再发十次
#: 也一样，只是把报错时间拖成整条退避阶梯（11 次尝试 / 909 秒）。
_RETRYABLE_HTTP_STATUS = frozenset({408, 425, 429})


def is_retryable_error(exc: Exception) -> bool:
    """这次上游失败是否值得重试——``with_retry(should_retry=...)`` 的判据。

    只对 4xx 说「不」：除 408 / 425 / 429 外的 4xx 是上游对请求本身的终态
    拒绝，重试不会改变结果。5xx、超时、连接错误、流中断以及一切非
    ``ProviderHTTPError`` 都照旧重试。

    只读 ``status_code``：这个判据在重试装饰器的 ``except`` 块里被直接调用
    （装饰器会把抛出的异常收成「终态」，但那既不精确又白记一条日志）。
    """
    if isinstance(exc, ProviderHTTPError) and 400 <= exc.status_code < 500:
        return exc.status_code in _RETRYABLE_HTTP_STATUS
    return True


async def raise_with_body(resp: httpx.Response) -> None:
    """4xx/5xx 时先读 body 再抛 ProviderHTTPError；2xx/3xx 直通。"""
    if not resp.is_error:
        return
    await resp.aread()
    log.error(f"LLM API error {resp.status_code} url={resp.url} body={resp.text}")
    raise ProviderHTTPError(resp.status_code, str(resp.url), resp.text)


async def open_stream(
    client: httpx.AsyncClient,
    request: httpx.Request,
    timeout: float,
    *,
    clock: Clock | None = None,
) -> httpx.Response:
    try:
        response = await wait_for_deadline(
            client.send(request, stream=True),
            Deadline.after(coerce_clock(clock), timeout),
        )
    except TimeoutError:
        message = (
            f"LLM response header timeout after {timeout}s "
            f"(no response to the streaming request)"
        )
        log.error(message)
        error = TimeoutError(message)
        error.__dict__["error_class"] = "header_timeout"
        raise error
    await raise_with_body(response)
    return response


async def await_post(
    post: Callable[[], Awaitable[httpx.Response]],
    timeout: float,
    *,
    clock: Clock | None = None,
) -> httpx.Response:
    try:
        response = await wait_for_deadline(
            post(), Deadline.after(coerce_clock(clock), timeout)
        )
        await raise_with_body(response)
    except TimeoutError:
        log.error(f"LLM request timeout after {timeout}s")
        error = TimeoutError(f"LLM request timeout after {timeout}s")
        error.__dict__["error_class"] = "total_timeout"
        raise error
    return response
