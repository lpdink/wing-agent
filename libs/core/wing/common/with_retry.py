import asyncio
import inspect
from collections.abc import AsyncIterator, Callable
from contextvars import ContextVar
from dataclasses import dataclass, field
from functools import wraps
from typing import Any

from .logger import log


# 默认最大重试次数（config 未提供时兜底）。
DEFAULT_MAX_RETRIES = 10
# 默认最大重试间隔（秒，3 分钟）。指数退避被 clamp 到该上限。
DEFAULT_MAX_DELAY = 180.0


_retry_observer: Callable[[str, Exception, bool], None] | None = None


def set_retry_observer(observer: Callable[[str, Exception, bool], None] | None) -> None:
    """Observe failed attempts just before backoff or final propagation."""
    global _retry_observer
    _retry_observer = observer


@dataclass
class _RetryObservation:
    # Tasks spawned from a retry attempt inherit its context but own their failures.
    task_id: int
    parent: "_RetryObservation | None"
    nested_failures: list[Exception] = field(default_factory=list)


_retry_observation: ContextVar[_RetryObservation | None] = ContextVar(
    "retry_observation", default=None
)


def _notify_retry_observer(
    subject: str, exc: Exception, *, exhausted: bool, outer: bool = False
) -> None:
    observer = _retry_observer
    if observer is None:
        return
    try:
        observation = _retry_observation.get() if exhausted else None
        if observation is not None and observation.task_id == id(
            asyncio.current_task()
        ):
            parent = observation.parent if outer else observation
            if parent is not None and parent.task_id == observation.task_id:
                parent.nested_failures.append(exc)
            if outer and any(exc is nested for nested in observation.nested_failures):
                return
        observer(subject, exc, exhausted)
    except Exception:
        pass


def notify_retry_failure(subject: str, exc: Exception) -> None:
    """Report an immediate final failure at an entry point that bypasses the retry loop."""
    _notify_retry_observer(subject, exc, exhausted=True)


def _emit_retry_event(
    attempt: int, max_retries: int, subject: str, exc: Exception, delay: float
) -> None:
    """通过 EventBus 向前端发送重试通知。

    用 NoticeEvent 而非 ErrorEvent：重试中的 turn 并没有结束，而前端把任何
    error 都当作「这一轮结束了」（终结 turn + 错误单元 + 通知）——那会把
    "会自愈的失败"误报成真错误。notice 不终结 turn、不落盘。

    懒加载避免循环导入。
    """
    try:
        from wing.event import EventTarget, NoticeEvent
        from wing.event_bus import event_bus

        from .utils import format_exception_chain

        error_detail = format_exception_chain(exc)
        event_bus.emit(
            NoticeEvent(
                level="warning",
                message=(
                    f"{subject} 调用失败 ({attempt + 1}/{max_retries}): "
                    f"{error_detail}, {delay:.0f}s 后重试"
                ),
                attempt=attempt + 1,
                max_attempts=max_retries,
                retry_in_s=delay,
                target=EventTarget(scope="session"),
            )
        )
    except Exception as e:
        log.debug(f"Failed to emit retry event: {e}")


def _resolve_retry_params(
    self: object, max_retries: int | None, max_delay: float | None
) -> tuple[int, float]:
    """从调用方实例的 config 解析重试参数（未显式传入时）。

    优先读取 ``self._config.max_retries`` / ``self._config.max_retry_delay``，
    缺失时回落到默认值。
    """
    cfg = getattr(self, "_config", None)
    if cfg is not None:
        if max_retries is None:
            max_retries = getattr(cfg, "max_retries", DEFAULT_MAX_RETRIES)
        if max_delay is None:
            max_delay = getattr(cfg, "max_retry_delay", DEFAULT_MAX_DELAY)
    return (
        max_retries if max_retries is not None else DEFAULT_MAX_RETRIES,
        max_delay if max_delay is not None else DEFAULT_MAX_DELAY,
    )


def _should_retry(exc: Exception, retry_on: tuple[type[Exception], ...] | None) -> bool:
    """本次失败是否值得重试：``retry_on`` 为 None 时重试全部 ``Exception``。"""
    return retry_on is None or isinstance(exc, retry_on)


async def _await_backoff(
    attempt: int,
    *,
    max_retries: int,
    subject: str,
    exc: Exception,
    base_delay: float,
    max_delay: float,
) -> None:
    """一次失败后的退避阶梯（日志 → 前端通知 → 睡眠），协程与生成器两条路径共用。"""
    log.error(
        f"call {subject} failed (attempt {attempt + 1}): "
        f"{type(exc).__name__}: {exc}, retrying..."
    )
    delay = min(base_delay * (2**attempt), max_delay)
    _emit_retry_event(attempt, max_retries, subject, exc, delay)
    _notify_retry_observer(subject, exc, exhausted=False)
    await asyncio.sleep(delay)


def with_retry(
    max_retries: int | None = None,
    base_delay: float = 3.0,
    max_delay: float | None = None,
    retry_on: tuple[type[Exception], ...] | None = None,
    label: str | None = None,
    *,
    coalesce_nested_failures: bool = False,
) -> Callable:
    """指数退避重试装饰器 - 支持普通 async 函数和 async generators。

    max_retries: 最大重试次数。为 None 时从被装饰实例的 config 读取
        (``self._config.max_retries``)，默认 10。
    base_delay: 基础延迟（秒）。
    max_delay: 最大延迟上限（秒）。为 None 时从 config 读取
        (``self._config.max_retry_delay``)，默认 180 秒（3 分钟）。
        延迟计算为 ``delay = min(base_delay * 2**attempt, max_delay)``，
        避免退避无限增长。
    retry_on: 仅重试这些异常类型（isinstance 判定）；None（默认）重试全部
        ``Exception``。用于只应重试特定语义错误的调用方——避免与外层
        （如 provider 的传输重试）叠加放大重试次数。
    label: 通知 / 日志里的可读主体名（如「模型生成」）；None 时用函数名。
    coalesce_nested_failures: 协程的单次尝试中，内层已报告的同一终态异常不重复
        通知；独立任务和后续尝试各自报告。
    """

    def decorator(func: Callable) -> Callable:
        fn_name = getattr(func, "__name__", repr(func))
        subject = label or fn_name
        # 装饰器拿到的是裸 `Callable`，两个 wrapper 的签名在这里没有可保留的
        # 精度：模块级 ParamSpec 只会让 ty 报 out-of-scope（见 #307 的依赖升级）。
        if inspect.iscoroutinefunction(func):

            @wraps(func)
            async def wrapper(*args: Any, **kwargs: Any) -> object:
                resolved_retries, resolved_max_delay = _resolve_retry_params(
                    args[0] if args else None, max_retries, max_delay
                )
                last_exc: Exception | None = None
                for attempt in range(resolved_retries + 1):
                    observation = (
                        _RetryObservation(
                            id(asyncio.current_task()), _retry_observation.get()
                        )
                        if coalesce_nested_failures and _retry_observer is not None
                        else None
                    )
                    token = _retry_observation.set(observation) if observation else None
                    try:
                        return await func(*args, **kwargs)
                    except Exception as e:
                        if (
                            not _should_retry(e, retry_on)
                            or attempt == resolved_retries
                        ):
                            _notify_retry_observer(
                                subject,
                                e,
                                exhausted=True,
                                outer=observation is not None,
                            )
                            raise
                        last_exc = e
                    finally:
                        if observation is not None and token is not None:
                            observation.nested_failures.clear()
                            _retry_observation.reset(token)
                    await _await_backoff(
                        attempt,
                        max_retries=resolved_retries,
                        subject=subject,
                        exc=last_exc,
                        base_delay=base_delay,
                        max_delay=resolved_max_delay,
                    )
                raise last_exc  # ty: ignore # unreachable

            return wrapper

        @wraps(func)
        async def async_gen_wrapper(
            *args: Any,
            **kwargs: Any,
        ) -> AsyncIterator[object]:
            resolved_retries, resolved_max_delay = _resolve_retry_params(
                args[0] if args else None, max_retries, max_delay
            )
            last_exc: Exception | None = None
            for attempt in range(resolved_retries + 1):
                try:
                    async for item in func(*args, **kwargs):
                        yield item
                    return
                except Exception as e:
                    if not _should_retry(e, retry_on):
                        _notify_retry_observer(subject, e, exhausted=True)
                        raise
                    last_exc = e
                    if attempt == resolved_retries:
                        _notify_retry_observer(subject, e, exhausted=True)
                        raise last_exc
                    await _await_backoff(
                        attempt,
                        max_retries=resolved_retries,
                        subject=subject,
                        exc=e,
                        base_delay=base_delay,
                        max_delay=resolved_max_delay,
                    )

        return async_gen_wrapper

    return decorator
