# wing/gateway/disk_watermark.py — 磁盘水位心跳

"""磁盘水位心跳：把「WING_HOME 所在卷快满了」变成一条用户看得见的信号。

网关唯一的磁盘读数（``/metrics`` 的 ``wing_home_disk_free_bytes``）绑在 scrape
上下文上（``metrics._pair_value`` 在 ``_scrape.get() is None`` 时恒返回 ``None``）
——两次 scrape 之间进程内根本没有这个数。这里每 60 s 自己 ``statvfs`` 一次，
free 跌破预警线时向**有订阅者的会话**发一条不落盘的 ``NoticeEvent``（+ 一行日志），
回升到清除线以上再发一条「恢复」：滞回保证「盘在阈值附近来回晃」不会刷屏。
翻转那一刻没人 attach（守护式长跑）时这条会挂起，等第一个来看的人（每轮试一次）。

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
    """``get_wing_home()`` 所在卷的 ``(total, free)`` 字节数（读失败为 None）。

    **「WING_HOME 的盘还剩多少」只有这一份口径**：心跳（缺省读数）与 ``/metrics`` 的
    ``wing_home_disk_free_bytes`` / ``wing_home_disk_total_bytes`` 都调它（``metrics``
    只在自己的 scrape 上下文里缓存一轮）。底下是 ``telemetry.process.disk_usage``——
    全仓唯一的 ``os.statvfs`` 调用点，已经吃掉了 ``OSError`` / ``ValueError``。
    """
    return process.disk_usage(get_wing_home())


class DiskWatermark:
    """ok ↔ warn 的滞回状态机：一轮一次采样，只有翻转才返回 :class:`Transition`。

    初始态 ``ok``（首次采样若已经低于预警线就翻成 ``warn`` —— 开机时盘已经满
    也要说）。读不到读数（``None`` / ``total <= 0``）时**不改状态、不发信号**：不猜。

    翻转那一条 notice 是**一次性**的，但送达要有人看：翻转那一刻没人 attach
    （守护式长跑）时把它挂起（``_pending``），之后每轮试一次，谁先来看谁就收到
    ——见 :meth:`sample_and_announce`。
    """

    def __init__(
        self, read: Callable[[], tuple[int, int] | None] | None = None
    ) -> None:
        self._read = home_disk_usage if read is None else read
        self._level: _Level = "ok"
        self._pending: Transition | None = None

    def sample(self) -> Transition | None:
        """采样一次；翻转则返回 :class:`Transition`，否则 ``None``。"""
        values = self._read()
        if values is None:
            return None
        total, free = values
        if total <= 0:
            return None
        if self._pending is not None:
            # 挂起的那一条还没送出去：现值跟着最新读数走（翻转可能发生在几小时前，
            # 那时报的「只剩 4.6 GiB」早就不成立了）。
            self._pending = Transition(
                level=self._pending.level, total=total, free=free
            )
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
        """BackgroundScheduler 的 job 体：采样 → 翻转了就 announce，没人在看就挂起。

        「没人在看」= ``announce`` 送达 0 个会话（``routed_sessions()` 为空）——此时不
        产生噪声，只把这条记下来，之后每轮试一次补送（不重复写日志）。反过来：
        ‣ 送到了就清掉挂起项（一次性信号，不再重发）；
        ‣ 挂起期间盘恢复了（翻成 ``ok``）→ 旧的 ``warn`` 作废，没人看过预警也就
          不需要一条迟到的「预警解除」；
        ‣ 一路往下掉但一直没人看：挂起项一直刷新现值，等第一个 attach 的人。
        """
        transition = self.sample()
        if transition is not None:
            delivered = announce(transition)
            if delivered or transition.level == "ok":
                self._pending = None
            else:
                self._pending = transition
            return
        if self._pending is not None and _send_notice(
            _describe(self._pending), self._pending.level
        ):
            self._pending = None


def _describe(t: Transition) -> str:
    """notice 与日志共用的那一份文案（带现值 / 占比 / 总量）。

    ``t.total == 0`` 只在直接构造 ``Transition`` 时才可能出现（``sample()`` 已挡掉）：
    这时占比按 0% 报，不抛 ``ZeroDivisionError``。
    """
    free_gib = t.free / _GIB
    total_gib = t.total / _GIB
    share = 100.0 * t.free / t.total if t.total > 0 else 0.0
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


def _send_notice(message: str, level: _Level) -> int:
    """把这条文案发给当前有订阅者的每个会话；返回送达的会话数（0 = 没人在看）。

    收件人用 ``scope="session"`` 逐会话发：``emit`` 把 scope 翻成
    ``_clients_by_session[session_id]``，没订阅者的会话解析成空列表（网关的
    ``_on_event`` 在那里直接 return）——没人在看就没有噪声。
    """
    # 懒加载：gateway ↔ event_bus 的循环导入（照 common/with_retry.py 的手法）
    from wing.event import EventTarget, NoticeEvent
    from wing.event_bus import event_bus

    notice_level: Literal["warning", "info"] = "warning" if level == "warn" else "info"
    sessions = event_bus.routed_sessions()
    for session_id in sessions:
        event_bus.emit(
            NoticeEvent(
                # session_id **必须**显式给：emit 只在 event.session_id is None 时才去
                # RequestContext 里补——后台 job 没有请求上下文，不补就是 client_ids=[]
                # （一条都送不到，且不报错）。
                session_id=session_id,
                level=notice_level,
                message=message,
                target=EventTarget(scope="session"),
            )
        )
    return len(sessions)


def announce(t: Transition) -> int:
    """翻转那一刻开口：先 notice（不碰磁盘），再写一行日志；返回送达的会话数。

    顺序写死：**先 notice，再日志**——磁盘满时日志可能写不进去，而 notice
    （``persist=False``）完全不碰磁盘。返回 0 表示现在没人 attach：调用方
    （:meth:`DiskWatermark.sample_and_announce`）可以把这条留到有人看时再送；
    日志只在这里写一次，补送不重复写。
    """
    # 文案里的路径是 ``get_wing_home()``（同机 operator 一眼看得出是哪一卷）；订阅者本来
    # 就是这台网关的已认证客户端，这里接受「本地优先」的取舍（提案 §方案·3 的原文案）。
    message = _describe(t)
    delivered = _send_notice(message, t.level)
    if t.level == "warn":
        log.warning(message)
    else:
        log.info(message)
    return delivered
