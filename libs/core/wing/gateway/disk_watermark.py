# wing/gateway/disk_watermark.py — 磁盘水位心跳

"""磁盘水位心跳：把「WING_HOME 所在卷快满了」变成一条用户看得见的信号。

网关唯一的磁盘读数（``/metrics`` 的 ``wing_home_disk_free_bytes``）绑在 scrape
上下文上（``metrics._pair_value`` 在 ``_scrape.get() is None`` 时恒返回 ``None``）
——两次 scrape 之间进程内根本没有这个数。这里每 60 s 自己 ``statvfs`` 一次，
free 跌破预警线时向**有订阅者的会话**发一条不落盘的 ``NoticeEvent``（+ 一行日志），
回升到清除线以上再发一条「恢复」：滞回保证「盘在阈值附近来回晃」不会刷屏。

阈值（**常量，不是配置面**——与 ``common.logger.RETENTION_DAYS`` 同一手法）：
  WARN_MIN_BYTES = 5 GiB      —— 预警线下限
  WARN_FRACTION  = 0.02       —— 或总量的 2%，取大者
  CLEAR_RATIO    = 1.6        —— 清除线 = 预警线 × 1.6（滞回）
  SAMPLE_INTERVAL_SECONDS = 60.0
"""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from typing import Literal

from wing.common.logger import log
from wing.config import get_wing_home
from wing.telemetry import process

_GIB = 1 << 30
WARN_FRACTION = 0.02
WARN_MIN_BYTES = 5 * _GIB
CLEAR_RATIO = 1.6
SAMPLE_INTERVAL_SECONDS = 60.0

_Level = Literal["ok", "warn"]


@dataclass(frozen=True, slots=True)
class Transition:
    """一次水位翻转：``level`` 是**翻转后**的状态，``total`` / ``free`` 是这次采样的读数。"""

    level: _Level
    total: int
    free: int


def thresholds(total: int) -> tuple[int, int]:
    """(预警线, 清除线)。本机 228 GiB → (5 GiB, 8 GiB)；4 TiB → (81.9 GiB, 131.1 GiB)。"""
    warn = max(WARN_MIN_BYTES, int(total * WARN_FRACTION))
    return warn, int(warn * CLEAR_RATIO)


def home_disk_usage() -> tuple[int, int] | None:
    """缺省读数：``get_wing_home()`` 所在卷的 ``(total, free)`` 字节数（失败为 None）。

    复用 ``telemetry.process.disk_usage``——全仓唯一的 ``os.statvfs`` 调用点，
    已经吃掉了 ``OSError`` / ``ValueError``。
    """
    return process.disk_usage(get_wing_home())


class DiskWatermark:
    """ok ↔ warn 的滞回状态机：一轮一次采样，只有翻转才返回 :class:`Transition`。

    初始态 ``ok``（首次采样若已经低于预警线就翻成 ``warn`` —— 开机时盘已经满
    也要说）。读不到读数（``None`` / ``total <= 0``）时**不改状态、不发信号**：不猜。
    """

    def __init__(
        self, read: Callable[[], tuple[int, int] | None] | None = None
    ) -> None:
        self._read = home_disk_usage if read is None else read
        self._level: _Level = "ok"

    def sample(self) -> Transition | None:
        """采样一次；翻转则返回 :class:`Transition`，否则 ``None``。"""
        values = self._read()
        if values is None:
            return None
        total, free = values
        if total <= 0:
            return None
        warn, clear = thresholds(total)
        if self._level == "ok":
            if free >= warn:
                return None
            self._level = "warn"
        elif free <= clear:
            return None
        else:
            self._level = "ok"
        return Transition(level=self._level, total=total, free=free)

    def sample_and_announce(self) -> None:
        """BackgroundScheduler 的 job 体：采样 → 翻转了就 announce（不翻转什么都不做）。"""
        if (transition := self.sample()) is not None:
            announce(transition)


def _describe(t: Transition) -> str:
    """notice 与日志共用的那一份文案（带现值 / 占比 / 总量）。"""
    free_gib = t.free / _GIB
    total_gib = t.total / _GIB
    share = 100.0 * t.free / t.total
    if t.level == "warn":
        clear_gib = thresholds(t.total)[1] / _GIB
        return (
            f"磁盘快满了：{get_wing_home()} 所在卷只剩 {free_gib:.1f} GiB"
            f"（{share:.1f}% / {total_gib:.0f} GiB）——再写下去会话的 turn 会以"
            f"写盘失败告终；请先释放空间（回升到 {clear_gib:.1f} GiB 以上自动解除）。"
        )
    return (
        f"磁盘水位恢复：还剩 {free_gib:.1f} GiB"
        f"（{share:.1f}% / {total_gib:.0f} GiB），预警解除。"
    )


def announce(t: Transition) -> None:
    """把一次水位翻转送到每个「有人看着」的会话 + 一行日志。

    顺序写死：**先 notice，再日志**——磁盘满时日志可能写不进去，而 notice
    （``persist=False``）完全不碰磁盘。收件人用 ``scope="session"`` 逐会话发：
    ``emit`` 把 scope 翻成 ``_clients_by_session[session_id]``，没订阅者的会话
    解析成空列表（网关的 ``_on_event`` 在那里直接 return）——没人在看就没有噪声。
    """
    # 懒加载：gateway ↔ event_bus 的循环导入（照 common/with_retry.py 的手法）
    from wing.event import EventTarget, NoticeEvent
    from wing.event_bus import event_bus

    message = _describe(t)
    level: Literal["warning", "info"] = "warning" if t.level == "warn" else "info"
    for session_id in event_bus.routed_sessions():
        event_bus.emit(
            NoticeEvent(
                # session_id **必须**显式给：emit 只在 event.session_id is None 时才去
                # RequestContext 里补——后台 job 没有请求上下文，不补就是 client_ids=[]
                # （一条都送不到，且不报错）。
                session_id=session_id,
                level=level,
                message=message,
                target=EventTarget(scope="session"),
            )
        )
    if level == "warning":
        log.warning(message)
    else:
        log.info(message)
