"""
Logging for the wing backend.

Policy (kept in sync with the TUI frontend):

- One file per **local** calendar day: ``wing_YYYY-MM-DD.log`` under
  ``$WING_HOME/core/logs/`` (default ``~/.wing/core/logs/``), opened in
  append mode so gateway restarts never truncate or fork the log.
- The ``new.log`` symlink in that directory always points at the active
  daily file (refreshed on every rotation and on every setup).
- Files older than ``RETENTION_DAYS`` days are pruned on setup and rotation.
- **No import side effects**: importing ``wing`` never touches the
  filesystem — file/console handlers attach only via :func:`setup_logger`,
  called explicitly by the gateway CLI entry point.
- Line format: ``YYYY-MM-DD HH:MM:SS - LEVEL - [<session_id> <request_id>] - path:line - message``.
  The correlation section comes from the ``context`` provider handed to
  :func:`setup_logger` (see :class:`LogContext`); it is omitted when the
  current coroutine carries no ids. Source paths of package files render
  as ``wing/...`` (relative to the parent of the ``wing`` package); files
  outside the package (user hooks, site customizations) fall back to
  absolute paths — the only way to locate them. Loop-level fallback logs
  (``install_loop_exception_logger``) opt out of correlation: they fire at
  GC time, where the ambient context may belong to an unrelated task.
"""

from __future__ import annotations

import asyncio
import logging
import queue
import re
import sys
import threading
from collections.abc import Callable
from datetime import date, datetime, timedelta
from logging.handlers import QueueHandler, QueueListener
from pathlib import Path
from typing import IO, Any, Protocol

_LOGGER_NAME = "wing"
_LOG_CAPACITY = 4096
_WARNING_RESERVE = 64
RETENTION_DAYS = 7

#: 每日日志文件名（本地日期）。除它之外没有别的日志命名。
_LOG_NAME_RE = re.compile(r"^wing_(\d{4}-\d{2}-\d{2})\.log$")

_COLORS = {
    "DEBUG": "\033[90m",
    "INFO": "\033[97m",
    "WARNING": "\033[93m",
    "ERROR": "\033[91m",
    "CRITICAL": "\033[91;1m",
}


class LogContext(Protocol):
    """日志关联标识的只读视图（``session_id`` / ``request_id``）。

    实现方是 ``wing.request_context.RequestContext``——logger 住 L0、request
    上下文住 L2，分层规则不允许反向 import（`test_layering.py`），因此这里只声明
    **结构化契约**，接线由组合根完成：``gateway/cli.py`` 把 ``get_request_context``
    交给 :func:`setup_logger`，日志入队前在调用方协程里读取。
    """

    session_id: str | None
    request_id: str | None


#: 返回当前协程关联上下文的 provider；无任何上下文时返回 None。
LogContextProvider = Callable[[], LogContext | None]

#: logging record 属性：置真时该行**跳过关联段**。给「当前上下文不可信」的记录方一个声明口——典型是事件
#: 循环兜底日志：它在 GC 时机触发，此刻恰好在跑的可能是任意无关任务，拿到它的 session/request 标注 = 错误
#: 归属（比不标注更误导）。用 ``log.error(..., extra={NO_CORRELATION: True})`` 声明。
NO_CORRELATION = "wing_no_correlation"


def utf8_safe(text: str) -> str:
    """把非法码点（孤立代理字符）转成 ``\\ud800`` 这种可编码的文本形式。

    合法 JSON 允许 ``"\\ud800"``，但它不是合法 UTF-8：日志文件按 utf-8 strict 写
    会抛错（整行日志丢失），xdist 把 test report 经 execnet 送回 controller 时要求
    字符串可编码（抛 ``DumpError``，整轮测试崩溃）。日志内容不该有能力打挂进程。
    """
    if text.isascii():
        return text
    try:
        text.encode("utf-8")
    except UnicodeEncodeError:
        return text.encode("utf-8", "backslashreplace").decode("utf-8")
    return text


def log_excerpt(text: str, limit: int) -> str:
    """日志里的用户输入摘要：截断到 ``limit`` 字符并走 :func:`utf8_safe`。

    回显用户输入的地方（routing / 队列摘要）专用：``content[:50]`` 这种原样切片
    会把孤立代理字符带进日志记录，而记录还会被再序列化一次（见 ``utf8_safe``）。
    """
    return utf8_safe(text[:limit])


#: 源文件路径的渲染 root：**`wing` 包的父目录**（parents [0]=wing/common、[1]=wing、[2]=wing 的父目录——
#: dev 的 libs/core 与安装态 site-packages 都得同一个 ``wing/provider/...py:328`` 形态）。
#: 旧实现用 [0] 当 root，除 common 自身外全部回退绝对路径（回归见 test_logger）。
SOURCE_ROOT = Path(__file__).resolve().parents[2]


def source_path(pathname: str, *, root: Path = SOURCE_ROOT) -> str:
    """源文件路径的日志口径：包内缩成 ``wing/...``，包外保持绝对路径。

    日志格式器与事件循环看门狗（`gateway/loop_watchdog.py` 的卡顿栈）共用这一处
    ——两个面的路径口径必须同源，否则前缀会各自漂移；同一条卡顿里的行号才跟
    当天日志里别的行对得上。
    """
    abs_path = Path(pathname).resolve()
    try:
        return str(abs_path.relative_to(root))
    except ValueError:
        return str(abs_path)


def _correlation(provider: LogContextProvider | None, record: logging.LogRecord) -> str:
    """当前协程关联上下文的渲染段（无值 / 被显式抑制 = 空串，省略整段）。"""
    if provider is None or getattr(record, NO_CORRELATION, False):
        return ""
    try:
        ctx = provider()
        ids = [
            value
            for value in (
                getattr(ctx, "session_id", None),
                getattr(ctx, "request_id", None),
            )
            if value
        ]
    except Exception:  # noqa: BLE001 - 日志格式化不得外溢（含坏 provider 的属性访问）
        return ""
    return f"[{' '.join(ids)}] - " if ids else ""


class _PathFormatter(logging.Formatter):
    """行格式：``时间 - 级别 - [关联] - 路径:行号 - 消息``。

    - 路径按 ``root`` 相对化（生产 root = wing 包的父目录 → 包内文件渲染为
      ``wing/provider/openai/provider.py:328``）；root 之外的文件回退绝对路径。
    - 关联段取 ``context`` provider 的当前值：session / request 都在时同帧
      展示 ``[<session_id> <request_id>]``，只有一个时展示一个，都没有时整段
      省略（不留空壳）。provider 抛错、属性访问抛错（坏 provider）一律按
      "无上下文"处理——日志格式化不得外溢，整行日志更不能因此丢掉。
    """

    def __init__(
        self,
        root: Path,
        use_color: bool = False,
        context: LogContextProvider | None = None,
    ) -> None:
        super().__init__(
            "%(asctime)s - %(levelname)s - %(correlation)s%(relpath)s - %(message)s",
            "%Y-%m-%d %H:%M:%S",
        )
        self._root = root
        self._use_color = use_color
        self._context = context
        # pathname → 相对 root 的路径 memo。`Path(...).resolve()` 是一次真实
        # 文件系统调用（realpath），逐条日志都做会在流式 DEBUG 日志这类热路径上
        # 累积。产出它的源文件集合有界（仓库源码 + 用户 hooks），无需淘汰策略。
        self._rel_paths: dict[str, str] = {}

    def _rel_path(self, pathname: str) -> str:
        cached = self._rel_paths.get(pathname)
        if cached is not None:
            return cached
        rel = source_path(pathname, root=self._root)
        self._rel_paths[pathname] = rel
        return rel

    def format(self, record: logging.LogRecord) -> str:
        record.relpath = f"{self._rel_path(record.pathname)}:{record.lineno}"
        if not hasattr(record, "wing_correlation"):
            record.correlation = _correlation(self._context, record)
        else:
            record.correlation = record.wing_correlation

        msg = utf8_safe(super().format(record))
        if self._use_color and record.levelname in _COLORS:
            return f"{_COLORS[record.levelname]}{msg}\033[0m"
        return msg


def _daily_file(log_dir: Path, day: date) -> Path:
    return log_dir / f"wing_{day:%Y-%m-%d}.log"


def _update_new_symlink(log_dir: Path, target: Path) -> None:
    """Point ``new.log`` at the active daily file (best-effort)."""
    symlink = log_dir / "new.log"
    try:
        if symlink.is_symlink() or symlink.exists():
            symlink.unlink()
        symlink.symlink_to(target.name)
    except OSError:
        pass  # Symlink maintenance failed, not critical


def _parse_log_date(name: str) -> date | None:
    """Extract the day encoded in a daily log file name, if any.

    Malformed dates (e.g. ``wing_2026-13-45.log`` — regex-shaped but not a
    real calendar day) yield ``None`` so pruning never raises on foreign
    files, mirroring the Rust side's ``parse_log_date``.
    """
    match = _LOG_NAME_RE.match(name)
    if match is None:
        return None
    try:
        return date.fromisoformat(match.group(1))
    except ValueError:
        return None


def _prune_old_logs(log_dir: Path, today: date) -> None:
    """Delete daily log files older than the retention window."""
    cutoff = today - timedelta(days=RETENTION_DAYS - 1)
    for path in log_dir.glob("wing_*.log"):
        day = _parse_log_date(path.name)
        if day is not None and day < cutoff:
            try:
                path.unlink()
            except OSError:
                pass


class _DailyFileHandler(logging.Handler):
    """Append-only daily log file named by local date.

    The file is opened lazily on the first record (silent processes never
    create empty files) and re-checked on every emit, so a long-running
    gateway rolls at local midnight without a restart.
    """

    def __init__(
        self, log_dir: Path, now: Callable[[], datetime] = datetime.now
    ) -> None:
        super().__init__()
        self.directory = log_dir
        self._now = now
        self._day: date | None = None
        self._stream: IO[str] | None = None

    def emit(self, record: logging.LogRecord) -> None:
        try:
            day = getattr(record, "wing_day", None) or self._now().date()
            if day != self._day:
                self._rotate(day)
            stream = self._stream
            if stream is not None:
                stream.write(self.format(record) + "\n")
                stream.flush()
        except Exception:  # noqa: BLE001 - logging must never raise
            self.handleError(record)

    def _rotate(self, day: date) -> None:
        if self._stream is not None:
            try:
                self._stream.close()
            except OSError:
                pass
            self._stream = None
        self.directory.mkdir(parents=True, exist_ok=True)
        target = _daily_file(self.directory, day)
        self._stream = target.open("a", encoding="utf-8")
        self._day = day
        _update_new_symlink(self.directory, target)
        _prune_old_logs(self.directory, day)

    def close(self) -> None:
        if self._stream is not None:
            try:
                self._stream.close()
            except OSError:
                pass
            self._stream = None
        super().close()


def _format_loop_exception(context: dict[str, object]) -> str:
    """asyncio 异常上下文的单行摘要（task / future / handle 等关键键在内）。"""
    parts = [f"message={context.get('message')!r}"]
    for key in ("task", "future", "handle", "protocol", "transport"):
        value = context.get(key)
        if value is None:
            continue
        text = repr(value)
        parts.append(f"{key}={text if len(text) <= 200 else text[:200] + '…'}")
    return "asyncio unhandled: " + " ".join(parts)


class _LoopExceptionLogger:
    """loop 异常处理器：落一条 wing 日志（带 traceback）后转发给原处理器。

    同时充当"已安装"标记（`isinstance` 判定）——重复安装不叠处理器。
    """

    def __init__(self, previous: Any) -> None:
        self._previous = previous

    def __call__(
        self, loop: asyncio.AbstractEventLoop, context: dict[str, Any]
    ) -> None:
        try:
            exception = context.get("exception")
            # 兜底日志的当前上下文不可信（`Task.__del__` 在 GC 时机触发，
            # 此刻恰好在跑的可能是不相干的另一任务）——显式声明跳过关联段：
            # 错误归属比不归属更误导。见 NO_CORRELATION。
            log.error(
                _format_loop_exception(context),
                exc_info=exception if isinstance(exception, BaseException) else None,
                extra={NO_CORRELATION: True},
            )
        except Exception:  # noqa: BLE001 - 日志不得外溢
            pass
        if self._previous is not None:
            self._previous(loop, context)
        else:
            loop.default_exception_handler(context)


def install_loop_exception_logger() -> None:
    """把 asyncio 的未处理异常转写进 wing 日志（gateway 启动时调用）。

    默认处理器只把 "Task exception was never retrieved" / "Task was
    destroyed but it is pending" 这类暗角信息打到 stderr——守护进程场景
    重定向进 gateway.log，既不随日志轮转，也不在按日检索的日志面里。
    这里先落一条 wing 日志（带 traceback），再把 context 原样交给原处理器
    （stderr 行为不变）。幂等；不在运行中的事件循环内调用时静默跳过
    （库导入不得有副作用）。
    """
    try:
        loop = asyncio.get_running_loop()
    except RuntimeError:
        return

    previous = loop.get_exception_handler()
    if isinstance(previous, _LoopExceptionLogger):
        return
    loop.set_exception_handler(_LoopExceptionLogger(previous))


class _LogListener(QueueListener):
    """Report losses on the consumer after the backlog subsides."""

    def __init__(
        self, records: queue.Queue[logging.LogRecord], *outputs: logging.Handler
    ) -> None:
        super().__init__(records, *outputs, respect_handler_level=True)
        self._records = records
        self._lock = threading.Lock()
        self._dropped = 0

    def offer(self, record: logging.LogRecord) -> None:
        if (
            record.levelno >= logging.WARNING
            or self._records.qsize() < _LOG_CAPACITY - _WARNING_RESERVE
        ):
            try:
                self._records.put_nowait(record)
                return
            except queue.Full:
                pass
        with self._lock:
            self._dropped += 1

    def handle(self, record: logging.LogRecord) -> None:
        super().handle(record)
        if self._records.qsize() <= _LOG_CAPACITY // 2:
            with self._lock:
                dropped, self._dropped = self._dropped, 0
            if dropped:
                super().handle(
                    logging.LogRecord(
                        _LOGGER_NAME,
                        logging.WARNING,
                        __file__,
                        0,
                        "log queue overloaded, dropped %d records",
                        (dropped,),
                        None,
                    )
                )


class _LogQueue(QueueHandler):
    """Capture coroutine-local fields before handing both outputs to one listener."""

    def __init__(
        self,
        context: LogContextProvider | None,
        now: Callable[[], datetime],
        console: logging.StreamHandler,
        daily: _DailyFileHandler,
    ) -> None:
        self._records: queue.Queue[logging.LogRecord] = queue.Queue(_LOG_CAPACITY)
        super().__init__(self._records)
        self._context = context
        self._now = now
        self.console = console
        self.daily = daily
        self.listener = _LogListener(self._records, console, daily)
        self.listener.start()

    def reload(
        self,
        directory: Path,
        level: int,
        context: LogContextProvider | None,
        now: Callable[[], datetime],
    ) -> bool:
        if (
            self.listener is None
            or self.daily.directory != directory
            or self._now != now
        ):
            return False
        self._context = context
        self.console.setLevel(level)
        return True

    def prepare(self, record: logging.LogRecord) -> logging.LogRecord:
        prepared = super().prepare(record)
        prepared.wing_correlation = _correlation(self._context, record)
        prepared.wing_day = self._now().date()
        return prepared

    def enqueue(self, record: logging.LogRecord) -> None:
        if isinstance(self.listener, _LogListener):
            self.listener.offer(record)

    def flush(self) -> None:
        self._records.join()

    def close(self) -> None:
        # logging.shutdown 逆序关闭 handler，先排空队列，再关两路输出。热重载也走这里。
        self.acquire()
        try:
            listener, self.listener = self.listener, None
        finally:
            self.release()
        if listener is not None:
            self.flush()  # 停止接收后排空，确保 QueueListener 的停止标记有空位。
            listener.stop()
            for output in listener.handlers:
                output.close()
        super().close()


def setup_logger(
    level: str = "WARNING",
    log_dir: str | Path | None = None,
    *,
    context: LogContextProvider | None = None,
    now: Callable[[], datetime] = datetime.now,
) -> logging.Logger:
    """Attach console + daily-file handlers to the ``wing`` logger.

    Called explicitly by the gateway CLI; importing ``wing`` alone never
    writes log files.

    Args:
        level: Console log level (stdout); the daily file always logs DEBUG.
        log_dir: Log directory, default ``$WING_HOME/core/logs``.
        context: 关联上下文 provider（组合根传入
            ``wing.request_context.get_request_context`` 这类零参可调用对象）；
            缺省 None = 行内不产生关联段（测试 / 嵌入式使用零依赖）。
        now: Clock override for tests.
    """
    if log_dir is None:
        from wing.config import get_wing_home

        log_dir = get_wing_home() / "logs"
    log_dir = Path(log_dir).expanduser()
    logger = logging.getLogger(_LOGGER_NAME)
    console_level = getattr(logging, level.upper(), logging.INFO)
    for handler in logger.handlers:
        if isinstance(handler, _LogQueue) and handler.reload(
            log_dir, console_level, context, now
        ):
            return logger
    for handler in logger.handlers[:]:
        logger.removeHandler(handler)
        if isinstance(handler, _LogQueue):
            handler.close()
    logger.setLevel(logging.DEBUG)  # Logger captures all, handlers filter
    logger.propagate = False

    # 包内文件相对 **wing 包的父目录** 渲染（``wing/provider/...py:328``）——
    # root 只在 `SOURCE_ROOT` 那一处定义（看门狗也读它）。
    root = SOURCE_ROOT

    # Console handler - controlled by config. 只在真正的终端上色：守护进程 stdout 落 gateway.log（非 tty）时，
    # 色码只会污染按行检索。sys.stdout 可能为 None（pythonw / 嵌入式宿主）——`StreamHandler(None)` 本就回落
    # stderr，这里不能把"无 stdout"变成启动崩溃路径。
    console = logging.StreamHandler(sys.stdout)
    console.setLevel(console_level)
    console.setFormatter(
        _PathFormatter(
            root,
            use_color=sys.stdout is not None and sys.stdout.isatty(),
        )
    )

    # File handler - always DEBUG level, one file per local day
    file_handler = _DailyFileHandler(log_dir, now=now)
    file_handler.setLevel(logging.DEBUG)
    file_handler.setFormatter(_PathFormatter(root))

    # Prune stale files at startup, even before the first record.
    log_dir.mkdir(parents=True, exist_ok=True)
    _prune_old_logs(log_dir, now().date())

    logger.addHandler(_LogQueue(context, now, console, file_handler))
    return logger


# Library logger — inert (NullHandler, no propagation) until setup_logger()
# is called by the gateway CLI. Importing wing never touches the filesystem.
log = logging.getLogger(_LOGGER_NAME)
log.addHandler(logging.NullHandler())
log.propagate = False
