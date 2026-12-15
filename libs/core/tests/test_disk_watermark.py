"""磁盘水位心跳：滞回状态机 + 翻转时才发给「有人看着」的会话。

被守的语义（``gateway.disk_watermark`` + 网关的 ``disk-watermark`` 后台 job）：

- **one-shot**：free 跌破预警线（5 GiB / 总量 2%，取大者）时返回一次 ``warn``，
  同读数再调多少次都是 ``None``；free 回升到 5.1 GiB 也不解除（滞回），
  **超过**清除线（预警线 × 1.6）才返回一次 ``ok``；
- **读不到就不猜**：``statvfs`` 失败（读数为 ``None``）或 ``total <= 0`` 时
  既不翻状态也不发信号；
- **只在有人看时开口**：``announce`` 用 ``scope="session"`` 逐会话发
  ``NoticeEvent``（``persist=False``，磁盘满时照样送得到），没有订阅者的会话
  解析成空收件人、不产生事件；顺序**先 notice 后日志**；
- **注册幂等**：``_install_disk_job`` 连调两次只留一个 job，状态留在
  ``self._disk_watermark`` 上（``wing reload`` 不重置 warn 状态）。

全部用注入的读数函数，不碰真磁盘（唯一的真读数是 ``home_disk_usage`` 那一条）。
"""

from __future__ import annotations

import time
from pathlib import Path

import pytest
import wing.event_bus as event_bus_module

from wing.config import get_wing_home
from wing.event import EVENT_TYPES, NoticeEvent, WingEvent
from wing.event_bus import EventBus
from wing.gateway import disk_watermark
from wing.gateway.disk_watermark import (
    CLEAR_RATIO,
    SAMPLE_INTERVAL_SECONDS,
    WARN_FRACTION,
    WARN_MIN_BYTES,
    DiskWatermark,
    Transition,
    announce,
    home_disk_usage,
    thresholds,
)

GIB = 1 << 30

#: 基线机器的盘：228 GiB → 预警线取兜底常量 5 GiB（2% 只有 4.56 GiB）。
TOTAL = 228 * GIB
#: 事故 C（12-15 14:32）击穿 5 GiB 时的读数。
LOW = int(4.6 * GIB)


class _Readings:
    """可变读数：测试里换读数不用碰状态机的私有字段。"""

    def __init__(self, value: tuple[int, int] | None) -> None:
        self.value = value

    def __call__(self) -> tuple[int, int] | None:
        return self.value


class _RecordingLog:
    """替掉模块级 ``log``：只记 level 名，供「事件在前、日志在后」的顺序断言。"""

    def __init__(self, calls: list[str]) -> None:
        self._calls = calls

    def warning(self, message: str) -> None:
        self._calls.append("warning")

    def info(self, message: str) -> None:
        self._calls.append("info")


@pytest.fixture
def bus(monkeypatch: pytest.MonkeyPatch) -> EventBus:
    """换成干净的 ``EventBus``：``announce`` 懒加载 ``wing.event_bus.event_bus``，
    函数体内的 ``from ... import`` 每次调用都重新取模块属性，所以替换这个属性即可。"""
    fresh = EventBus()
    monkeypatch.setattr(event_bus_module, "event_bus", fresh)
    return fresh


def _record_level(calls: list[str]):
    """订阅者：只记事件 level（断言「事件在日志之前」用）。"""

    def record(event: WingEvent) -> None:
        assert isinstance(event, NoticeEvent)
        calls.append(f"event:{event.level}")

    return record


def _recipients(event: WingEvent) -> tuple[str, ...]:
    """事件定型后的收件人（``emit`` 已把 ``scope="session"`` 翻成 client_ids）。"""
    assert event.target is not None
    return tuple(event.target.client_ids)


def _gateway(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    """tmp WING_HOME + 真 ``GatewayServer``（合法最小配置 ⇒ 转入正常模式）。"""
    from wing.config import reset_config

    monkeypatch.setenv("WING_HOME", str(tmp_path))
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    reset_config()
    path = tmp_path / "core" / "config.yaml"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(_MINIMAL_YAML, encoding="utf-8")
    from wing.gateway.server import GatewayServer

    return GatewayServer()


_MINIMAL_YAML = """\
providers:
  - name: p
    base_url: http://127.0.0.1:1/v1
    api_key: k
    models: [{name: m}]
agents:
  - name: default
    model: m
"""


# ── 状态机 ────────────────────────────────────────────────────


def test_low_free_space_flips_to_warn_exactly_once():
    """I1：4.6 GiB → 一次 warn；同一读数连调 5 次只有第一次返回 Transition。"""
    watermark = DiskWatermark(read=lambda: (TOTAL, LOW))

    first = watermark.sample()
    assert first == Transition(level="warn", total=TOTAL, free=LOW)
    assert [watermark.sample() for _ in range(5)] == [None] * 5


def test_recovery_needs_the_clear_line():
    """I2：5.1 GiB 仍不解除（滞回）；8.1 GiB 才返回一次 ok，再调回到 None。"""
    readings = _Readings((TOTAL, LOW))
    watermark = DiskWatermark(read=readings)
    assert watermark.sample() is not None

    for free in (5.1, 7.9):
        readings.value = (TOTAL, int(free * GIB))
        assert watermark.sample() is None, f"{free} GiB 不该解除预警（滞回）"

    readings.value = (TOTAL, int(8.1 * GIB))
    assert watermark.sample() == Transition(
        level="ok", total=TOTAL, free=int(8.1 * GIB)
    )
    assert watermark.sample() is None


def test_unreadable_volume_leaves_the_state_alone():
    """I3：读数 None（statvfs 失败）与 total <= 0 都不猜——不翻状态、不发信号。"""
    readings = _Readings(None)
    watermark = DiskWatermark(read=readings)
    assert watermark.sample() is None
    assert watermark.sample() is None

    readings.value = (0, 0)
    assert watermark.sample() is None

    # 已经 warn 了也一样：读不到读数不得把状态清回 ok
    readings.value = (TOTAL, LOW)
    assert watermark.sample() is not None
    readings.value = None
    assert watermark.sample() is None
    readings.value = (0, 0)
    assert watermark.sample() is None
    readings.value = (TOTAL, LOW)
    assert watermark.sample() is None  # 还在 warn：不重复发


def test_thresholds_follow_the_volume_size():
    """I4：小盘用兜底常量 5 GiB，大盘按总量 2% 走（清除线 = 预警线 × 1.6）。"""
    assert WARN_MIN_BYTES == 5 * GIB
    assert WARN_FRACTION == 0.02
    assert CLEAR_RATIO == 1.6

    assert thresholds(64 * GIB) == (5 * GIB, 8 * GIB)

    warn, clear = thresholds(4 << 40)
    assert round(warn / GIB, 1) == 81.9
    assert round(clear / GIB, 1) == 131.1


def test_default_reader_reads_the_wing_home_volume(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """缺省读数读的是 ``get_wing_home()`` 那一卷（不是写死的某个路径），返回值透传。"""
    monkeypatch.setenv("WING_HOME", str(tmp_path))
    asked: list[object] = []

    def fake_disk_usage(path: object) -> tuple[int, int]:
        asked.append(path)
        return (100, 40)

    monkeypatch.setattr(disk_watermark.process, "disk_usage", fake_disk_usage)

    assert home_disk_usage() == (100, 40)
    assert asked == [get_wing_home()] == [tmp_path / "core"]


def test_sample_and_announce_only_speaks_on_a_transition(bus: EventBus) -> None:
    """job 体：翻转发一次、不翻转什么都不做（一轮采样一次 statvfs）。"""
    bus.route_attach("c1", "s1")
    seen: list[WingEvent] = []
    bus.subscribe(seen.append)
    watermark = DiskWatermark(read=lambda: (TOTAL, LOW))

    watermark.sample_and_announce()
    watermark.sample_and_announce()

    assert len(seen) == 1
    assert isinstance(seen[0], NoticeEvent)
    assert seen[0].level == "warning"


def test_a_flip_nobody_saw_is_delivered_to_the_first_watcher(
    bus: EventBus, monkeypatch: pytest.MonkeyPatch
) -> None:
    """翻转时没人 attach（守护式长跑）→ 挂起，等第一个来看的会话；日志只写一次。"""
    logged: list[str] = []
    monkeypatch.setattr(disk_watermark, "log", _RecordingLog(logged))
    readings = _Readings((TOTAL, LOW))
    watermark = DiskWatermark(read=readings)

    watermark.sample_and_announce()  # ok → warn，但没人在看
    assert logged == ["warning"]
    assert bus.routed_sessions() == []

    watermark.sample_and_announce()  # 还没人看：不重复写日志
    assert logged == ["warning"]

    seen: list[WingEvent] = []
    bus.subscribe(seen.append)
    bus.route_attach("c1", "s1")
    readings.value = (TOTAL, int(1.2 * GIB))  # 挂起期间盘继续掉
    watermark.sample_and_announce()

    assert len(seen) == 1
    assert isinstance(seen[0], NoticeEvent)
    assert seen[0].session_id == "s1"
    # 现值跟着最新读数走（不是翻转那一刻的 4.6 GiB）
    assert "1.2 GiB" in seen[0].message
    assert logged == ["warning"]  # 补送不重复写日志

    watermark.sample_and_announce()  # 送达即清：不再重复发
    assert len(seen) == 1


def test_a_pending_warning_is_dropped_when_the_disk_recovers(
    bus: EventBus, monkeypatch: pytest.MonkeyPatch
) -> None:
    """没人看过预警、盘就恢复了 → 那条 warn 作废，也不补一条迟到的「预警解除」。"""
    logged: list[str] = []
    monkeypatch.setattr(disk_watermark, "log", _RecordingLog(logged))
    readings = _Readings((TOTAL, LOW))
    watermark = DiskWatermark(read=readings)

    watermark.sample_and_announce()  # ok → warn（没人看）
    readings.value = (TOTAL, int(8.9 * GIB))
    watermark.sample_and_announce()  # warn → ok（还是没人看）

    seen: list[WingEvent] = []
    bus.subscribe(seen.append)
    bus.route_attach("c1", "s1")
    watermark.sample_and_announce()

    assert seen == []
    assert logged == ["warning", "info"]  # 两次翻转各写一次日志


def test_a_slow_creep_is_announced_once_the_first_watcher_arrives(
    bus: EventBus, monkeypatch: pytest.MonkeyPatch
) -> None:
    """盘一路往下掉但始终没人看：挂起项一直刷新，不会因为「已 warn」就丢掉。"""
    monkeypatch.setattr(disk_watermark, "log", _RecordingLog([]))
    readings = _Readings((TOTAL, LOW))
    watermark = DiskWatermark(read=readings)
    watermark.sample_and_announce()

    for free in (0.9, 0.2):
        readings.value = (TOTAL, int(free * GIB))
        watermark.sample_and_announce()  # 已 warn：sample() 返回 None，挂起项留着

    seen: list[WingEvent] = []
    bus.subscribe(seen.append)
    bus.route_attach("c1", "s1")
    readings.value = (TOTAL, int(0.1 * GIB))
    watermark.sample_and_announce()

    assert len(seen) == 1
    assert isinstance(seen[0], NoticeEvent)
    assert "0.1 GiB" in seen[0].message


# ── 通知 ──────────────────────────────────────────────────────


def test_announce_sends_one_notice_to_the_default_subscribers(bus: EventBus) -> None:
    """I5：默认订阅（不传 kinds）的两个 client 都收到这一条。"""
    bus.route_attach("c1", "s1")
    bus.route_attach("c2", "s1")
    seen: list[WingEvent] = []
    bus.subscribe(seen.append)

    deliver_count = announce(Transition(level="warn", total=TOTAL, free=LOW))

    assert deliver_count == 1
    assert len(seen) == 1
    event = seen[0]
    assert isinstance(event, NoticeEvent)
    assert event.type == "notice"
    assert event.level == "warning"
    assert event.session_id == "s1"
    assert event.target is not None
    assert event.target.client_ids == ["c1", "c2"]
    assert "4.6 GiB" in event.message
    assert "228 GiB" in event.message
    assert "8.0 GiB" in event.message  # 文案里写明滞回解除线


def test_announce_sends_nothing_when_nobody_is_watching(bus: EventBus) -> None:
    """I6：没有订阅者的会话不产生事件、不调用 subscriber、不抛异常。"""
    calls: list[WingEvent] = []
    bus.subscribe(calls.append)
    bus.route_attach("c1", "s1")
    bus.route_detach("c1", "s1")

    delivered = announce(Transition(level="warn", total=TOTAL, free=LOW))

    assert delivered == 0
    assert bus.routed_sessions() == []
    assert calls == []


def test_announce_emits_before_logging_and_picks_the_level(
    bus: EventBus, monkeypatch: pytest.MonkeyPatch
) -> None:
    """I7：先发事件后写日志；warn 走 ``log.warning``、ok 走 ``log.info``。"""
    calls: list[str] = []
    bus.route_attach("c1", "s1")
    bus.subscribe(_record_level(calls))
    monkeypatch.setattr(disk_watermark, "log", _RecordingLog(calls))

    announce(Transition(level="warn", total=TOTAL, free=LOW))
    assert calls == ["event:warning", "warning"]

    calls.clear()
    announce(Transition(level="ok", total=TOTAL, free=int(8.9 * GIB)))
    assert calls == ["event:info", "info"]


def test_describe_tolerates_a_zero_total(
    bus: EventBus, monkeypatch: pytest.MonkeyPatch
) -> None:
    """直接构造 ``Transition(total=0)`` 不该炸（占比按 0% 报，``sample()`` 已挡掉这种读数）。"""
    calls: list[str] = []
    monkeypatch.setattr(disk_watermark, "log", _RecordingLog(calls))

    announce(Transition(level="warn", total=0, free=0))

    assert calls == ["warning"]


@pytest.mark.usefixtures("cleanup_event_bus")
def test_announce_reaches_a_real_gateway_subscriber(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """端到端：真 ``GatewayServer`` 的 ``_on_event`` + **真全局** ``event_bus`` 的路由表。

    钉住最容易静默失效的那一环：客户端 attach 用的 session_id 与 ``routed_sessions()``
    的键是同一口径 → ``emit`` 把 ``scope="session"`` 翻成该 client → ``_on_event``
    落成一帧 ``notice``（送不到且不报错的那条路，这里会红）。
    """
    from wing.event_bus import event_bus as global_bus

    server = _gateway(tmp_path, monkeypatch)
    sent: list[tuple[object, str]] = []
    monkeypatch.setattr(
        server,
        "_schedule_send",
        lambda ws, frames, of_type, **_: sent.append((ws, of_type)) or True,
    )
    ws = object()
    server._client_to_ws = {"c1": ws}
    global_bus.subscribe(server._on_event)
    global_bus.route_attach("c1", "s-real")

    announce(Transition(level="warn", total=TOTAL, free=LOW))

    assert sent == [(ws, "notice")]


def test_announce_reaches_every_supervised_session(bus: EventBus) -> None:
    """每个有订阅者的会话各一条（互不串台）；没人看的会话收不到。"""
    bus.route_attach("c1", "s1")
    bus.route_attach("c2", "s2")
    seen: list[WingEvent] = []
    bus.subscribe(seen.append)

    announce(Transition(level="warn", total=TOTAL, free=LOW))

    assert sorted((e.session_id, _recipients(e)) for e in seen) == [
        ("s1", ("c1",)),
        ("s2", ("c2",)),
    ]


def test_notice_is_a_registered_event_type() -> None:
    """``notice`` 是注册事件类型——``kinds`` 白名单的判据（#371 的
    ``event_type in kinds``）认得出它。**只钉这一条前提**：白名单过滤本身等 #371 落地
    后按 ``route_attach(..., kinds=…)`` 断言（本分支上 ``route_attach`` 还没有 kinds）。"""
    assert EVENT_TYPES["notice"] is NoticeEvent


def test_routed_sessions_is_a_snapshot(bus: EventBus) -> None:
    """``routed_sessions()`` 返回副本：遍历期间路由表变化不影响本轮。"""
    bus.route_attach("c1", "s1")
    bus.route_attach("c1", "s2")

    snapshot = bus.routed_sessions()
    bus.route_detach("c1", "s1")

    assert sorted(snapshot) == ["s1", "s2"]
    assert bus.routed_sessions() == ["s2"]


# ── 注册 ──────────────────────────────────────────────────────


def test_install_disk_job_replaces_instead_of_stacking(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """I8：转入正常模式就装上；连调两次仍只有一个 job（每 60 s 一轮、首轮立即）。"""
    server = _gateway(tmp_path, monkeypatch)

    assert server._background.jobs.count("disk-watermark") == 1
    job = server._background._jobs["disk-watermark"]
    assert job.interval == SAMPLE_INTERVAL_SECONDS == 60.0
    # initial_delay_seconds=0：下一个 tick 就跑一轮（开机时盘已经满也要说）
    assert job.next_run <= time.monotonic()

    server._install_disk_job()
    server._install_disk_job()
    assert server._background.jobs.count("disk-watermark") == 1


def test_reinstalling_keeps_the_watermark_state(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """重入只换 job、不重建状态机：warn 之后同一读数不再重复发。"""
    server = _gateway(tmp_path, monkeypatch)
    server._disk_watermark = DiskWatermark(read=lambda: (TOTAL, LOW))
    server._install_disk_job()
    assert server._disk_watermark.sample() is not None  # ok → warn

    server._install_disk_job()
    assert server._disk_watermark.sample() is None
