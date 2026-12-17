#!/usr/bin/env python3
"""capacity 的入口微基准：把「一帧事件在网关里要花多少 CPU」拆成可复现的 case。

它**只**测事件通路（上游 SSE 帧 → 解析 → 事件对象 → 广播 → WS 出网）的每事件 CPU；
每轮固定成本（上下文装配 / 落盘 fsync / 审计 INSERT / 整段序列化）不在本文件里，
那是另一条测量轴，随**轮次频率**变化。

case：

    read      单连接 20 ms 节奏下「每帧一次唤醒」的固定成本 vs 每事件边际成本
              （扫「一次读吃几帧」），再加目标档形态的多连接读数（1 → N 条连接 × 50 帧/s）。
    eventbus  固定一个收件人，测量不同会话和客户端规模下的 EventBus.emit。
    emit      每事件的对象构造 + `wire_dump` + `json.dumps` + `build_frames`。
    egress    基线发送调度与合帧实验（真 uvicorn + starlette WS）。
    all       上面四个 + 按基线发送调度估算的目标档预算（µs/事件 → 折合多少核）。

口径：

- 一律 `time.process_time()`（进程 CPU，不含阻塞等待）。上游（假 Provider）与出口的接收端
  都跑在**子进程**里，它们的 CPU 不进读数——与真实部署里「模型服务在另一个进程/另一台机器」同形。
- 全部核数按 `µs/事件 × 目标档事件率 / 1e6` 折算，事件率取目标连接数 × 50 帧/s。
  默认 1000 条目标连接对应 50 000 事件/s，`--conns` 可覆盖连接数。
- `--repeats` 是每个测量项的计时尝试次数（quick 默认 3、full 默认 4），预热另计。
  read 会筛掉批量读样本，报告中的样本数可能少于尝试次数。
- JSON 样本保留两位小数，代表值保留三位。用展示样本复算最小值或中位数时，
  允许 0.0055 µs 的舍入误差。极差和预算使用舍入前的读数。
- 单连接的唤醒成本和成批解析的收益都依赖负载形态。预算使用目标档实测值，
  `reads/event` 与该档的成本取自同一轮，便于判断是否发生批量读。
- 预算把载荷构帧计入 emit。egress 预先组装载荷，只计发送调度和 WebSocket 写入。
  采样和计费口径发生变化，跨版本比较时请用新口径重跑基线。

退出码：0 = 跑完（门禁通过）；1 = EventBus 规模门禁失败；2 = 参数无效或环境不满足。
"""

from __future__ import annotations

import argparse
import asyncio
import gc
import json
import math
import os
import platform
import resource
import statistics
import subprocess
import sys
import tempfile
import time
from collections.abc import AsyncIterator, Awaitable, Callable, Sequence
from contextlib import redirect_stderr, redirect_stdout
from dataclasses import dataclass, field
from io import StringIO
from pathlib import Path
from typing import Any
from unittest.mock import Mock, patch

import httpx

from wing.event import EventTarget, TextEvent, ToolCallResultEvent, WingEvent, wire_dump
from wing.event_bus import event_bus
from wing.gateway.frames import Frame, build_frames
from wing.provider.transport import parse_sse_stream

# ── 目标档与常量 ──────────────────────────────────────────────

#: 目标档：1000 条连接，每条每秒 50 帧（= 每个上游 delta 一帧）。
TARGET_CONNS = 1000
TARGET_FPS = 50
#: 单连接节奏：20 ms/帧 = 50 帧/s，与目标档的每连接帧率一致。
PACE_S = 0.02
#: 抬到多高（默认软限 256 开不下 1000 条连接）。
FD_TARGET = 8192
#: 目标档每个事件的 WS 载荷大小：一个文本 delta 的典型大小。
PAYLOAD_HINT_BYTES = 162

#: 上游写出的那一帧（每帧 2 行：`data:` + 空行）。子进程源码由它派生。
SSE_FRAME = b'data: {"choices":[{"delta":{"content":"hello world"}}]}\n\n'


def cores(us_per_event: float, conns: int) -> float:
    """每事件成本（µs）→ 目标档折合核数。"""
    return us_per_event * (conns * TARGET_FPS) / 1e6


def _median(samples: Sequence[float]) -> float:
    return statistics.median(samples)


def _spread(samples: Sequence[float]) -> float:
    """相对极差 (max-min)/median：判断读数够不够两位有效数字。"""
    med = _median(samples)
    return (max(samples) - min(samples)) / med if med else 0.0


@dataclass(slots=True)
class Reading:
    """一条读数：代表值 + 保留样本 + 上下文，`key` 供预算表稳定取用。"""

    key: str
    label: str
    us_per_event: float
    samples: list[float] = field(default_factory=list)
    extra: dict[str, float] = field(default_factory=dict)
    #: 取值口径：含 I/O 的读数取 ``min``（干扰只会抬高读数），纯 CPU 的取 ``median``。
    stat: str = "median"

    def as_dict(self, conns: int) -> dict[str, Any]:
        return {
            "key": self.key,
            "label": self.label,
            "us_per_event": round(self.us_per_event, 3),
            "cores_at_target": round(cores(self.us_per_event, conns), 3),
            "stat": self.stat,
            "samples": [round(s, 2) for s in self.samples],
            "spread": round(_spread(self.samples), 4),
            "extra": {k: round(v, 4) for k, v in self.extra.items()},
        }


@dataclass(slots=True)
class CaseResult:
    name: str
    readings: list[Reading] = field(default_factory=list)
    notes: list[str] = field(default_factory=list)

    def by_key(self, key: str) -> Reading:
        for reading in self.readings:
            if reading.key == key:
                return reading
        raise KeyError(f"{self.name}: no reading {key!r}")


# ── 上游：真 TCP + 真 SSE 字节流（子进程） ──────────────────────

# 服务端源码在运行期写到临时文件再以子进程启动：本文件因此只有一份源码，
# 且服务端的 CPU 不会混进被测进程的 process_time。
_SERVER_TEMPLATE = '''\
"""microbench 上游：每条连接按固定节奏写 SSE 帧（由 microbench 生成，非仓库模块）。"""

from __future__ import annotations

import argparse
import asyncio
import socket


FRAME = @@FRAME@@
HEAD = (
    b"HTTP/1.1 200 OK\\r\\n"
    b"Content-Type: text/event-stream\\r\\n"
    b"Connection: close\\r\\n\\r\\n"
)


async def serve(writer, frames, group, pace):
    sock = writer.get_extra_info("socket")
    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    try:
        writer.write(HEAD)
        await writer.drain()
        written = 0
        while written < frames:
            k = min(group, frames - written)
            writer.write(FRAME * k)
            written += k
            await writer.drain()
            if pace:
                await asyncio.sleep(pace)
    except (ConnectionResetError, BrokenPipeError):
        pass
    finally:
        writer.close()


async def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--frames", type=int, default=100)
    ap.add_argument("--group", type=int, default=1)
    ap.add_argument("--pace", type=float, default=0.0)
    ap.add_argument("--conns", type=int, default=1)
    args = ap.parse_args()

    barrier = asyncio.Event()
    arrived = {"n": 0}

    async def handle(reader, writer):
        try:
            await reader.readuntil(b"\\r\\n\\r\\n")
        except Exception:
            pass
        if args.conns > 1:
            arrived["n"] += 1
            if arrived["n"] >= args.conns:
                barrier.set()
            await barrier.wait()
        await serve(writer, args.frames, args.group, args.pace)

    server = await asyncio.start_server(handle, "127.0.0.1", 0, backlog=2048)
    port = server.sockets[0].getsockname()[1]
    print(f"READY {port}", flush=True)
    async with server:
        await asyncio.Event().wait()


if __name__ == "__main__":
    asyncio.run(main())
'''

SERVER_SRC = _SERVER_TEMPLATE.replace("@@FRAME@@", repr(SSE_FRAME))


class SseFarm:
    """一个上游 SSE 服务（子进程）+ 端口发现；一个 case 内复用它跑多次重复。

    `conns > 1` 时上游先等齐 `conns` 条连接再开始写（屏障），于是「全部响应头到手」
    与「上游开始吐帧」是同一时刻，稳态窗口里不会有连接提前跑掉。
    """

    def __init__(self, *, frames: int, group: int, pace: float, conns: int = 1) -> None:
        self._frames = frames
        self._group = group
        self._pace = pace
        self._conns = conns
        self._proc: subprocess.Popen[bytes] | None = None
        self._script: str | None = None
        self.port = 0

    def __enter__(self) -> SseFarm:
        fd, path = tempfile.mkstemp(prefix="capacity-sse-", suffix=".py")
        with os.fdopen(fd, "w") as handle:
            handle.write(SERVER_SRC)
        self._script = path
        self._proc = subprocess.Popen(
            [
                sys.executable,
                path,
                "--frames",
                str(self._frames),
                "--group",
                str(self._group),
                "--pace",
                str(self._pace),
                "--conns",
                str(self._conns),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        assert self._proc.stdout is not None
        ready = self._proc.stdout.readline().decode().strip()
        if not ready.startswith("READY "):
            self.__exit__()
            raise RuntimeError(f"upstream did not start: {ready!r}")
        self.port = int(ready.split()[1])
        return self

    def __exit__(self, *exc: object) -> None:
        if self._proc is not None:
            self._proc.kill()
            self._proc.wait()
            self._proc = None
        if self._script is not None:
            Path(self._script).unlink(missing_ok=True)
            self._script = None

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}/v1/chat/completions"


# ── read：读取路径的每帧成本 ──────────────────────────────────


#: 生产链：`aiter_text()` → `parse_sse_stream`，按批次分行并处理闲置超时。
#: 读次数靠临时替换实例方法 `aiter_raw` 统计；
#: 只多一层空 async generator（0.06 µs/读），对读数的影响 < 0.5%。
async def _consume_chain(resp: httpx.Response, reads: dict[str, int]) -> int:
    original = resp.aiter_raw

    def counted() -> AsyncIterator[bytes]:
        async def gen() -> AsyncIterator[bytes]:
            async for chunk in original():
                reads["n"] += 1
                yield chunk

        return gen()

    resp.aiter_raw = counted  # type: ignore[method-assign]
    events = 0
    async for _event in parse_sse_stream(
        resp.aiter_text(), context="capacity-microbench"
    ):
        events += 1
    return events


async def _stream_once(
    client: httpx.AsyncClient, url: str, expect: int
) -> tuple[float, int, int]:
    """跑一条连接，返回 (消费期 CPU 秒, 事件数, 读次数)。"""
    reads = {"n": 0}
    resp = await client.send(client.build_request("GET", url), stream=True)
    started = time.process_time()
    events = await _consume_chain(resp, reads)
    elapsed = time.process_time() - started
    await resp.aclose()
    if events != expect:
        raise RuntimeError(f"expected {expect} events, parsed {events}")
    return elapsed, events, reads["n"]


async def _read_wakeup(
    groups: Sequence[int], writes: int, repeats: int
) -> tuple[list[Reading], list[str]]:
    """单连接、20 ms/帧：扫「一次读吃几帧」，分离每次唤醒的固定成本与每事件边际成本。

    测的是：一次 socket 唤醒的**固定**开销（读系统调用 + httpx 解码 + 批次分行与
    闲置超时），以及每次读带回的每帧要额外付的解析成本。
    折算：`µs/读 = CPU / 实测读次数`（一次 write 不保证等于一次 read），
    再对「每读帧数 → µs/读」做最小二乘，分离出固定项与每帧边际项。
    每档固定写 `writes` 次（而不是固定帧数）：于是每个样本都平均同样多次唤醒，
    高「每读帧数」档不会退化成「只采到三五次唤醒」。
    拟合用的 `us_per_read` 取合格轮次的中位数。每事件成本及 `reads_per_write`
    取同一个最低成本轮次。目标连接数下的成本由 `_read_scale` 实测。
    """
    out: list[Reading] = []
    out_notes: list[str] = []
    async with httpx.AsyncClient(timeout=httpx.Timeout(120.0, connect=5.0)) as client:
        with SseFarm(frames=20, group=1, pace=PACE_S) as farm:
            await _stream_once(client, farm.url, 20)  # 丢弃：首条连接的初始化
        for group in groups:
            frames = writes * group
            accepted: list[tuple[float, float, float]] = []
            dropped = 0
            with SseFarm(frames=frames, group=group, pace=PACE_S) as farm:
                for _ in range(repeats):
                    elapsed, events, reads = await _stream_once(
                        client, farm.url, frames
                    )
                    if reads < 0.8 * writes:
                        dropped += 1
                        continue
                    accepted.append(
                        (elapsed / events * 1e6, reads / writes, elapsed / reads * 1e6)
                    )
            if not accepted:
                raise RuntimeError(
                    f"group={group}: 全部样本都发生了批量读，本机负载太高，重跑"
                )
            if dropped:
                out_notes.append(
                    f"group={group}: 丢弃 {dropped} 个「一次读吃多帧」的样本"
                )
            cost, reads_per_write, _ = min(accepted, key=lambda sample: sample[0])
            out.append(
                Reading(
                    key=f"wakeup:{group}",
                    label=f"每次读吃 {group:2d} 帧",
                    us_per_event=cost,
                    samples=[cost for cost, _, _ in accepted],
                    stat="min",
                    extra={
                        "frames_per_write": float(group),
                        "us_per_read": _median(
                            [per_read for _, _, per_read in accepted]
                        ),
                        "reads_per_write": reads_per_write,
                    },
                )
            )
    return out, out_notes


async def _run_conns(url: str, conns: int, frames: int) -> tuple[float, float]:
    """并发跑 `conns` 条连接；返回稳态窗口里的 (µs/事件, reads/event)。"""
    limits = httpx.Limits(max_connections=conns + 8)
    ready = asyncio.Event()
    arrived = {"n": 0}
    # 收集而不是跨 await 累加：`totals[k] += await f()` 会在 await 前先读旧值，
    # 并发任务互相覆盖（这正是本 case 最早读数只有一条连接的原因）。
    tally: list[tuple[int, int]] = []
    async with httpx.AsyncClient(
        timeout=httpx.Timeout(120.0, connect=5.0), limits=limits
    ) as client:

        async def one(index: int) -> None:
            # 错开建连：一次灌 N 个 SYN 会撞上游的 listen backlog（随机 ConnectError）。
            if index:
                await asyncio.sleep(index * 0.001)
            resp = await client.send(client.build_request("GET", url), stream=True)
            arrived["n"] += 1
            if arrived["n"] >= conns:
                ready.set()
            reads = {"n": 0}
            events = await _consume_chain(resp, reads)
            tally.append((events, reads["n"]))
            await resp.aclose()

        try:
            async with asyncio.TaskGroup() as tasks:
                for i in range(conns):
                    tasks.create_task(one(i))
                await ready.wait()
                started = time.process_time()
        except ExceptionGroup as exc:
            raise RuntimeError(f"{conns} 连接档读取失败：{exc.exceptions[0]}") from exc
        elapsed = time.process_time() - started

    events = sum(item[0] for item in tally)
    if events != conns * frames:
        raise RuntimeError(
            f"expected {conns * frames} events, got {events}"
            "（fd 上限不足时先抬 ulimit，或把档位调小）"
        )
    reads_per_event = sum(item[1] for item in tally) / events
    return elapsed / events * 1e6, reads_per_event


async def _read_scale(
    levels: Sequence[int], frames: int, repeats: int
) -> tuple[list[Reading], list[str]]:
    """目标档形态：N 条连接各 50 帧/s，每条一帧一次读。

    测的是：生产读取路径的成本（httpx 栈、批次分行与闲置超时、SSE 解析）。
    折算：`核 = µs/事件 × 50 000 / 1e6`。这一档是预算表里「读 + SSE 解析」的取值来源。
    `reads/event` 与成本取自同一轮。接近 1 时，每次读平均带回约一帧。
    """
    out: list[Reading] = []
    notes: list[str] = []
    for conns in levels:
        accepted: list[tuple[float, float]] = []
        dropped = 0
        for _ in range(repeats):
            # 每个重复起一份新上游：屏障只放行一次，复用会让第二次没有同步点。
            with SseFarm(frames=frames, group=1, pace=PACE_S, conns=conns) as farm:
                us_per_event, ratio = await _run_conns(farm.url, conns, frames)
            if ratio < 0.8:
                # 目标负载是「每条连接 50 帧/s ⇒ 一帧一次读」。读数远小于 1 说明进程
                # 跟不上、事件在 socket 里堆积被成批读走 —— 这一样本不代表目标形态。
                dropped += 1
                continue
            accepted.append((us_per_event, ratio))
        degraded = not accepted
        if degraded:
            accepted.append((us_per_event, ratio))
            notes.append(
                f"⚠ {conns} 连接档的所有样本都发生了批量读（reads/event < 0.8）："
                "进程跟不上 50 帧/s/连接，读数偏低，换台安静点的机器重跑"
            )
        elif dropped:
            notes.append(f"{conns} 连接档丢弃 {dropped} 个批量读样本")
        cost, reads_per_event = min(accepted, key=lambda sample: sample[0])
        extra = {
            "conns": float(conns),
            "reads_per_event": reads_per_event,
            "events_per_s": float(conns * TARGET_FPS),
        }
        if degraded:
            extra["degraded"] = 1.0
        out.append(
            Reading(
                key=f"scale:{conns}",
                label=f"{conns} 条连接 × {TARGET_FPS} 帧/s",
                us_per_event=cost,
                samples=[cost for cost, _ in accepted],
                stat="min",
                extra=extra,
            )
        )
    return out, notes


# ── eventbus：固定实际收件人数，增大会话与客户端工作集 ──────────────


EVENTBUS_SCALE = 10_000
EVENTBUS_MAX_GROWTH = 2.0
EVENTBUS_EVENT_TYPES = ("text", "tool_call_result")


def _emit_samples(event: WingEvent, iterations: int, repeats: int) -> list[float]:
    scope = EventTarget(scope="session")
    for _ in range(min(1000, iterations)):
        event.target = scope
        event_bus.emit(event)
    samples: list[float] = []
    for _ in range(repeats):
        started = time.process_time()
        for _ in range(iterations):
            event.target = scope
            event_bus.emit(event)
        samples.append((time.process_time() - started) / iterations * 1e6)
    return samples


async def _measure_eventbus(
    sizes: Sequence[int], iterations: int, repeats: int
) -> CaseResult:
    from wing.runtime import WingRuntime

    runtime = WingRuntime()
    runtime.reaper.attach()
    result = CaseResult("eventbus")
    client_sessions: list[str] = []
    try:
        for size in sizes:
            for i in range(len(client_sessions), size):
                sid = runtime.create_session(backend="memory").session_id
                event_bus.route_attach(f"bench-client-{i}", sid)
                client_sessions.append(sid)
            sid = client_sessions[-1]
            # 合成工具结果也经过会话记账分派，无执行时长因而无写盘。
            events = (
                TextEvent(session_id=sid, content="hello world"),
                ToolCallResultEvent(
                    session_id=sid,
                    tool_call_id="bench-tool",
                    tool_name="bench",
                    tool_args={},
                    tool_result="interrupted",
                    tool_success=False,
                    tool_media=[],
                ),
            )
            for event in events:
                samples = _emit_samples(event, iterations, repeats)
                result.readings.append(
                    Reading(
                        key=f"{event.type}:{size}",
                        label=f"{event.type} @ {size} 个会话 / 客户端",
                        us_per_event=_median(samples),
                        samples=samples,
                        extra={"subscribers": float(event_bus.subscriber_count)},
                    )
                )
    finally:
        for i in range(len(client_sessions)):
            event_bus.route_detach_client(f"bench-client-{i}")
        for session in runtime.sm.iter_sessions():
            runtime.sm.evict(session.session_id, reason="event bus benchmark")
        await runtime.sm.wait_teardowns()
        runtime.reaper.detach()
        runtime.wake.uninstall()
    return result


def _case_eventbus(sizes: Sequence[int], iterations: int, repeats: int) -> CaseResult:
    from wing.config import Config
    from wing.db import close_database

    config = Config.model_validate(
        {
            "providers": [
                {
                    "name": "bench",
                    "base_url": "http://127.0.0.1:1/v1",
                    "api_key": "bench",
                    "models": [{"name": "bench"}],
                }
            ],
            "agents": [{"name": "bench", "model": "bench", "tools": []}],
        }
    )
    with (
        tempfile.TemporaryDirectory(prefix="capacity-eventbus-") as root,
        patch.dict(os.environ, {"WING_HOME": root, "WING_SESSIONS_PATH": root}),
        patch("wing.config.loader._config", config),
    ):
        try:
            return run_sync(_measure_eventbus(sizes, iterations, repeats))
        finally:
            close_database()
            # 回收这次测量的 runtime 引用环及其弱订阅。
            gc.collect()


def _eventbus_scale_errors(result: CaseResult, sizes: Sequence[int]) -> list[str]:
    expected = {f"{kind}:{size}" for kind in EVENTBUS_EVENT_TYPES for size in sizes}
    missing = expected - {reading.key for reading in result.readings}
    if missing:
        return [f"Missing EventBus measurements: {', '.join(sorted(missing))}"]

    errors: list[str] = []
    for event_type in EVENTBUS_EVENT_TYPES:
        baseline = result.by_key(f"{event_type}:1")
        for size in sizes:
            reading = result.by_key(f"{event_type}:{size}")
            growth = reading.us_per_event / baseline.us_per_event
            reading.extra["growth"] = growth
            if growth > EVENTBUS_MAX_GROWTH:
                errors.append(
                    f"{reading.label}: {growth:.2f}x the 1-session cost "
                    f"(limit {EVENTBUS_MAX_GROWTH:g}x)"
                )
    initial_subscribers = result.by_key("text:1").extra["subscribers"]
    for size in sizes:
        subscribers = result.by_key(f"text:{size}").extra["subscribers"]
        if subscribers != initial_subscribers:
            errors.append(
                f"{size} sessions: {subscribers:g} bus subscribers "
                f"(expected {initial_subscribers:g})"
            )
    return errors


def _selftest_eventbus_check() -> None:
    conns = 100
    sizes = (1, conns, EVENTBUS_SCALE)
    args = ("--case", "eventbus", "--json", "--check", "--conns", str(conns))
    for cost, subscribers, expected_status in ((2.0, 5, 0), (2.5, 5, 1), (1.0, 6, 1)):
        result = CaseResult(
            "eventbus",
            [
                Reading(
                    key=f"{event_type}:{size}",
                    label=f"{event_type} @ {size}",
                    us_per_event=cost if size == EVENTBUS_SCALE else 1.0,
                    samples=[cost if size == EVENTBUS_SCALE else 1.0],
                    extra={"subscribers": subscribers if size == EVENTBUS_SCALE else 5},
                )
                for size in sizes
                for event_type in EVENTBUS_EVENT_TYPES
            ],
        )
        with (
            patch(f"{__name__}._case_eventbus", return_value=result),
            redirect_stdout(StringIO()) as stdout,
            redirect_stderr(StringIO()),
        ):
            status = main(args)
        assert status == expected_status, (cost, subscribers, status, expected_status)
        readings = json.loads(stdout.getvalue())["cases"]["eventbus"]["readings"]
        assert readings[0]["cores_at_target"] == 0.005
    result.readings.pop()
    with (
        patch(f"{__name__}._case_eventbus", return_value=result),
        redirect_stdout(StringIO()),
        redirect_stderr(StringIO()) as errors,
    ):
        assert main(args) == 1
    assert "Missing EventBus measurements" in errors.getvalue()


# ── emit：每个事件的对象与序列化 ────────────────────────────────


def _stage(fn: Callable[[], None], n: int, repeats: int) -> list[float]:
    """每轮调用 `fn` 处理 `n` 个事件，读数含每个事件的 Python 回调开销。"""
    samples: list[float] = []
    for _ in range(repeats):
        started = time.process_time()
        for _ in range(n):
            fn()
        samples.append((time.process_time() - started) / n * 1e6)
    return samples


def _case_emit(n: int, repeats: int) -> CaseResult:
    """`TextEvent(...)` + `wire_dump(...)` + `json.dumps(...)` + `build_frames(...)`。

    测的是：网关把「一个事件」变成「一帧 WS 载荷」的纯 CPU（不含 socket）。
    折算：纯 CPU，`核 = µs/事件 × 50 000 / 1e6`。
    不可外推：`persist=True` 的事件另有落盘成本（不在这里）；载荷更大（工具结果、媒体引用）
    时 `json.dumps` 随字节线性变贵 —— 本 case 用 ~162 B 的文本 delta。
    """
    session_id = "9f3a1c8e2b7d4a6190abcdef01234567"
    event = TextEvent(
        session_id=session_id, content="hello world", request_id="req_8f2a"
    )
    payload = json.dumps(wire_dump(event))

    def composite() -> None:
        fresh = TextEvent(
            session_id=session_id, content="hello world", request_id="req_8f2a"
        )
        build_frames(json.dumps(wire_dump(fresh)), "text")

    def dumps_only() -> None:
        json.dumps(wire_dump(event))

    def frames_only() -> None:
        build_frames(payload, "text")

    result = CaseResult("emit")
    stages = (
        ("composite", "TextEvent + wire_dump + json.dumps + build_frames", composite),
        ("dumps", "  ├ wire_dump + json.dumps", dumps_only),
        ("frames", "  └ build_frames", frames_only),
    )
    for key, label, fn in stages:
        samples = _stage(fn, n, repeats)
        result.readings.append(
            Reading(
                key=key,
                label=label,
                us_per_event=_median(samples),
                samples=samples,
                extra={"payload_bytes": float(len(payload))}
                if key == "composite"
                else {},
            )
        )
    return result


# ── egress：每事件一次投递 ──────────────────────────────────────

# 接收端（子进程）：只收，什么都不做 —— 于是 `create_task` / `wait_for(send_text)` 的读数
# 里不含对端的工作。用 `websockets` 是因为 `uvicorn[standard]` 已经依赖它。
_RECEIVER_SRC = '''\
"""microbench 出口的接收端（由 microbench 生成，非仓库模块）。"""

from __future__ import annotations

import argparse

from websockets.sync.client import connect


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--frames", type=int, required=True)
    args = ap.parse_args()
    with connect(f"ws://127.0.0.1:{args.port}/ws", max_size=None) as ws:
        for _ in range(args.frames):
            ws.recv()
    print("DONE", flush=True)


if __name__ == "__main__":
    main()
'''

#: 基线网关的单帧写超时。
WRITE_TIMEOUT_S = 60.0
WS_STARTUP_TIMEOUT_S = 10.0


def _egress_batches(payloads: Sequence[str], coalesce: int) -> list[list[Frame]]:
    return [
        build_frames(
            payloads[i]
            if coalesce == 1
            else "[" + ",".join(payloads[i : i + coalesce]) + "]",
            "text",
        )
        for i in range(0, len(payloads), coalesce)
    ]


async def _time_egress_send(
    send_text: Callable[[str], Awaitable[None]], batches: Sequence[Sequence[Frame]]
) -> float:
    async def send_frames(frames: Sequence[Frame]) -> None:
        for frame in frames:
            await asyncio.wait_for(send_text(frame.text), timeout=WRITE_TIMEOUT_S)

    loop = asyncio.get_running_loop()
    started = time.process_time()
    tasks = [loop.create_task(send_frames(frames)) for frames in batches]
    await asyncio.gather(*tasks)
    return time.process_time() - started


async def _egress_once(events: int, coalesce: int) -> float:
    """起一个真 uvicorn + starlette WS，把 `events` 个事件推给子进程里的接收端。

    `coalesce=1` 复现基线的每帧 `create_task` + `wait_for(send_text)`。
    `coalesce=M` 把 M 个事件合成一帧，用于估算合帧上限。
    """
    import uvicorn
    from starlette.applications import Starlette
    from starlette.routing import WebSocketRoute
    from starlette.websockets import WebSocket

    session_id = "9f3a1c8e2b7d4a6190abcdef01234567"
    payloads = [
        json.dumps(
            wire_dump(
                TextEvent(
                    session_id=session_id,
                    content="hello world",
                    request_id="req_8f2a",
                )
            )
        )
        for _ in range(events)
    ]
    batches = _egress_batches(payloads, coalesce)
    state: dict[str, float] = {}

    async def endpoint(ws: WebSocket) -> None:
        await ws.accept()
        state["cpu"] = await _time_egress_send(ws.send_text, batches)

    fd, script = tempfile.mkstemp(prefix="capacity-ws-", suffix=".py")
    with os.fdopen(fd, "w") as handle:
        handle.write(_RECEIVER_SRC)
    app = Starlette(routes=[WebSocketRoute("/ws", endpoint)])
    server = uvicorn.Server(
        uvicorn.Config(app, host="127.0.0.1", port=0, log_level="error", lifespan="off")
    )
    serving = asyncio.create_task(server.serve())
    try:
        try:
            async with asyncio.timeout(WS_STARTUP_TIMEOUT_S):
                while not server.started:
                    if serving.done():
                        serving.result()
                        raise RuntimeError("WebSocket server exited before startup")
                    await asyncio.sleep(0.01)
        except TimeoutError as exc:
            raise RuntimeError(
                f"WebSocket server did not start within {WS_STARTUP_TIMEOUT_S:g} s "
                f"(events={events}, coalesce={coalesce})"
            ) from exc
        port = server.servers[0].sockets[0].getsockname()[1]
        with subprocess.Popen(
            [
                sys.executable,
                script,
                "--port",
                str(port),
                "--frames",
                str(sum(len(frames) for frames in batches)),
            ],
            stdout=subprocess.PIPE,
            text=True,
        ) as receiver:
            assert receiver.stdout is not None
            line = await asyncio.get_running_loop().run_in_executor(
                None, receiver.stdout.readline
            )
            if line.strip() != "DONE":
                raise RuntimeError(f"receiver failed: {line!r}")
    finally:
        try:
            if server.started:
                server.should_exit = True
                await serving
            else:
                serving.cancel()
                await asyncio.gather(serving, return_exceptions=True)
        finally:
            Path(script).unlink(missing_ok=True)
    return state["cpu"] / events * 1e6


async def _egress_async(events: int, coalesce: int, repeats: int) -> list[float]:
    return [await _egress_once(events, coalesce) for _ in range(repeats)]


def _egress_warmup(events: int, coalesce: int) -> None:
    """丢弃一次：首条 WS 连接要付 uvicorn 的协议升级与 `websockets` 首帧的初始化。"""
    run_sync(_egress_async(events, coalesce, 1))


def _case_egress(events: int, repeats: int, coalesced: int) -> CaseResult:
    """每事件一次 `create_task` + `wait_for(ws.send_text)`（真 uvicorn + starlette WS）。

    测的是：预构帧交给 ASGI/uvicorn 并写入 socket 的 CPU 成本（含任务创建、定时器
    挂/摘和 WebSocket 协议编码）。单发与合帧都在计时前组装载荷，读数按原事件数摊销。
    不可外推：接收端在本机 loopback 且只收不发；跨网络的写会阻塞（走 `write_timeout` 分支）。
    """
    result = CaseResult("egress")
    result.notes.append(
        "Synthetic baseline sender with one task per WebSocket write; coalescing is experimental."
    )
    result.notes.append(
        "Baseline and coalesced sends use prebuilt frames, with cost reported per original event. "
        "Frame assembly is measured in emit. Rerun older baselines with this script for comparison."
    )
    for coalesce in (1, coalesced):
        _egress_warmup(min(events, 500), coalesce)
        samples = run_sync(_egress_async(events, coalesce, repeats))
        result.readings.append(
            Reading(
                key=f"coalesce:{coalesce}",
                label=f"每 {coalesce:2d} 个事件一帧",
                us_per_event=min(samples),
                samples=samples,
                stat="min",
                extra={"coalesce": float(coalesce)},
            )
        )
    return result


def _fit_fixed_marginal(readings: Sequence[Reading]) -> tuple[float, float]:
    """对「每读帧数 → µs/读」做最小二乘，返回 (每次唤醒的固定成本, 每帧的边际成本)。

    拟合使用单连接各档合格轮次的 `us_per_read` 中位数。各档报告的最低每事件成本
    和对应的读写比率供单独核对。
    """
    points = [(r.extra["frames_per_write"], r.extra["us_per_read"]) for r in readings]
    if len(points) < 2:
        return (0.0, 0.0)
    n = float(len(points))
    mean_x = sum(x for x, _ in points) / n
    mean_y = sum(y for _, y in points) / n
    denom = sum((x - mean_x) ** 2 for x, _ in points)
    slope = (
        sum((x - mean_x) * (y - mean_y) for x, y in points) / denom if denom else 0.0
    )
    return (mean_y - slope * mean_x, slope)


# ── 预算表 ──────────────────────────────────────────────────────


def _budget(cases: dict[str, CaseResult], conns: int) -> dict[str, Any]:
    """把四个 case 拼成目标档预算（µs/事件 → 核）。

    读取与 EventBus 取 `conns` 档，对象/序列化取 `emit` 的复合读数，
    出网取 `egress` 的 `coalesce=1`。`degraded` 表示目标档读取尝试全部被剔除，
    分量及合计包含末次读取的诊断估算。
    """
    read = cases["read"].by_key(f"scale:{conns}")
    eventbus = cases["eventbus"].by_key(f"text:{conns}")
    emit = cases["emit"].by_key("composite")
    egress = cases["egress"].by_key("coalesce:1")
    components = [
        ("读 + SSE 解析", read.us_per_event),
        ("EventBus 分派（1 个收件人）", eventbus.us_per_event),
        ("事件对象 + 序列化 + 构帧", emit.us_per_event),
        ("WS 出网（基线发送调度）", egress.us_per_event),
    ]
    total = sum(value for _, value in components)
    events_per_s = conns * TARGET_FPS
    return {
        "target": {
            "conns": conns,
            "fps": TARGET_FPS,
            "events_per_s": events_per_s,
        },
        "components": [
            {
                "name": name,
                "us_per_event": round(value, 2),
                "cores": round(cores(value, conns), 3),
            }
            for name, value in components
        ],
        "total": {
            "us_per_event": round(total, 2),
            "cores": round(cores(total, conns), 3),
        },
        "reads_per_event": round(read.extra.get("reads_per_event", 0.0), 4),
        "degraded": bool(read.extra.get("degraded")),
    }


# ── 执行与打印 ──────────────────────────────────────────────────


def run_sync(coro: Any) -> Any:
    """用 uvloop 跑（`uvicorn` 的 `loop="auto"` 就是它，即生产口径）。"""
    try:
        import uvloop
    except ImportError:
        return asyncio.run(coro)
    return uvloop.run(coro)


def has_uvloop() -> bool:
    try:
        import uvloop  # noqa: F401
    except ImportError:
        return False
    return True


def limit_fds() -> int:
    """抬软上限到硬上限（默认 256 开不下 1000 条连接）。返回生效的软上限。"""
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    target = FD_TARGET if hard == resource.RLIM_INFINITY else min(FD_TARGET, hard)
    if target > soft:
        try:
            resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
            soft = target
        except (ValueError, OSError):
            pass
    return int(soft)


def _print_case(result: CaseResult, conns: int) -> None:
    print(f"\n■ {result.name}")
    for reading in result.readings:
        extras = "  ".join(f"{k}={v:g}" for k, v in reading.extra.items())
        print(
            f"  {reading.label}：{reading.us_per_event:.2f} µs/事件"
            f" → {cores(reading.us_per_event, conns):.2f} 核"
            f"（{'最小' if reading.stat == 'min' else '中位'}"
            f" 样本 {[round(s, 2) for s in reading.samples]}"
            f" 极差 {_spread(reading.samples):.0%}）"
            + (f"  [{extras}]" if extras else "")
        )
    for note in result.notes:
        print(f"  · {note}")


def _print_budget(budget: dict[str, Any]) -> None:
    target = budget["target"]
    print(
        f"\n■ 目标档预算：{target['conns']} 连接 × {target['fps']} 帧/s"
        f" = {target['events_per_s']} 事件/s"
        f"（reads/event = {budget['reads_per_event']:.3f}）"
    )
    if budget["degraded"]:
        print("  ⚠ 目标档没有合格的读取样本，合计含末次读取的诊断估算。")
    for row in budget["components"]:
        print(
            f"  {row['name']}：{row['us_per_event']:.2f} µs/事件 → {row['cores']:.2f} 核"
        )
    total = budget["total"]
    print(f"  合计：{total['us_per_event']:.2f} µs/事件 → {total['cores']:.2f} 核")
    print(
        "  注：不含每轮固定成本（上下文装配 / 落盘 fsync / 审计 INSERT / 整段序列化）——"
        "那条轴随轮次频率变。"
    )


def _selftest_cpu_sampling() -> None:
    ticks = (0, 2, 2, 6, 6, 14)
    measure = Mock()
    with patch.object(time, "process_time", side_effect=ticks) as clock:
        samples = _stage(measure, 2, 2)
    assert samples == [1e6, 2e6]
    assert measure.call_count == 4 and clock.call_count == 4

    event = TextEvent(session_id="bench", content="hello")
    with (
        patch.object(time, "process_time", side_effect=ticks) as clock,
        patch.object(event_bus, "emit") as dispatch,
    ):
        samples = _emit_samples(event, 2, 2)
    assert samples == [1e6, 2e6]
    assert dispatch.call_count == 6 and clock.call_count == 4

    batches = [[base + 4, base + 1, base + 2] for base in range(0, 60, 10)]
    with patch(f"{__name__}._stage", side_effect=batches) as stage:
        result = _case_emit(1, 3)
    assert stage.call_count == 3
    assert [row.key for row in result.readings] == ["composite", "dumps", "frames"]
    for row, samples in zip(result.readings, batches[:3], strict=True):
        assert row.samples == samples
        assert row.us_per_event == statistics.median(samples)
        assert ("payload_bytes" in row.extra) == (row.key == "composite")


def _selftest_report_precision() -> None:
    samples = [0.9939, 1.0084]
    reading = Reading("composite", "", statistics.median(samples), samples)
    row = reading.as_dict(100)
    assert row["us_per_event"] == 1.001 and row["samples"] == [0.99, 1.01]
    assert abs(row["us_per_event"] - statistics.median(row["samples"])) <= 0.0055
    assert row["spread"] == round((1.0084 - 0.9939) / 1.00115, 4) == 0.0145


def _selftest_read_sampling() -> None:
    warmup = (0.0, 20, 20)
    with patch(f"{__name__}.SseFarm"):
        with patch(
            f"{__name__}._stream_once",
            side_effect=[warmup, (1e-4, 10, 10), (2e-4, 10, 9), (5e-5, 10, 4)],
        ) as stream:
            (wakeup,), notes = asyncio.run(_read_wakeup((1,), 10, 3))
        assert stream.await_count == 4
        assert wakeup.samples == [10, 20] and wakeup.us_per_event == 10
        assert wakeup.extra["reads_per_write"] == 1
        assert math.isclose(wakeup.extra["us_per_read"], (10 + 200 / 9) / 2)
        assert len(notes) == 1 and "丢弃 1" in notes[0]

        with patch(f"{__name__}._stream_once", side_effect=[warmup, (5e-5, 10, 4)]):
            try:
                asyncio.run(_read_wakeup((1,), 10, 1))
            except RuntimeError as exc:
                assert "全部样本都发生了批量读" in str(exc)
            else:
                raise AssertionError("wakeup must fail when all attempts are dropped")

        with patch(
            f"{__name__}._run_conns",
            side_effect=[
                (4, 1),
                (9, 0.81),
                (3, 0.5),
                (4, 1.1),
                (4, 0.8),
                (3, 0.5),
                (2, 0.4),
                (3, 0.5),
                (5, 0.7),
            ],
        ):
            rows, notes = asyncio.run(_read_scale((1, 10, 100), 10, 3))
        assert [row.samples for row in rows] == [[4, 9], [4, 4], [5]]
        assert [(row.us_per_event, row.extra["reads_per_event"]) for row in rows] == [
            (4, 1),
            (4, 1.1),
            (5, 0.7),
        ]
        assert len(notes) == 3 and "所有样本都发生了批量读" in notes[-1]


def _selftest_failed_connection() -> None:
    async def measure() -> None:
        await asyncio.wait_for(_run_conns("http://127.0.0.1/", 2, 30), timeout=2)

    with patch.object(
        httpx.AsyncClient, "send", side_effect=httpx.ConnectError("test disconnect")
    ):
        try:
            asyncio.run(measure())
        except RuntimeError as exc:
            assert "2 连接档读取失败：test disconnect" in str(exc)
        else:
            raise AssertionError("failed connections must abort the reading")


def _selftest_egress_timing() -> None:
    for events, coalesce, count, tail in ((8, 1, 8, 1), (500, 16, 32, 4)):
        trace: list[str] = []
        ticks = iter((1.0, 3.0))
        sent: list[str] = []
        real_build = build_frames

        def build(payload: str, kind: str) -> list[Frame]:
            trace.append("build")
            return real_build(payload, kind)

        def clock() -> float:
            trace.append("clock")
            return next(ticks)

        async def send(payload: str) -> None:
            trace.append("send")
            sent.append(payload)

        with (
            patch(f"{__name__}.build_frames", side_effect=build),
            patch.object(time, "process_time", side_effect=clock),
        ):
            batches = _egress_batches(["0"] * events, coalesce)
            elapsed = asyncio.run(_time_egress_send(send, batches))
        assert elapsed == 2.0
        assert trace == ["build"] * count + ["clock"] + ["send"] * count + ["clock"]
        assert sum(len(batch) for batch in batches) == len(sent) == count
        if coalesce > 1:
            assert sorted(len(json.loads(payload)) for payload in sent) == [tail] + [
                coalesce
            ] * (count - 1)


def _selftest_egress_receiver() -> None:
    import uvicorn

    with patch.object(
        uvicorn.Server, "serve", side_effect=OSError("test startup failure")
    ):
        try:
            run_sync(_egress_once(1, 1))
        except OSError as exc:
            assert str(exc) == "test startup failure"
        else:
            raise AssertionError("failed WebSocket startup must abort the reading")

    async def wait_to_start() -> None:
        await asyncio.Future()

    with (
        patch.object(uvicorn.Server, "serve", side_effect=wait_to_start),
        patch(f"{__name__}.WS_STARTUP_TIMEOUT_S", 0),
    ):
        try:
            run_sync(_egress_once(500, 16))
        except RuntimeError as exc:
            assert (
                str(exc)
                == "WebSocket server did not start within 0 s (events=500, coalesce=16)"
            )
        else:
            raise AssertionError("WebSocket startup timeout must abort the reading")

    real_popen = subprocess.Popen

    def launch_receiver(args: list[str], **kwargs: Any) -> subprocess.Popen[str]:
        assert args[-2:] == ["--frames", "32"]
        return real_popen(args, **kwargs)

    with patch.object(subprocess, "Popen", side_effect=launch_receiver) as launch:
        run_sync(_egress_once(500, 16))
    launch.assert_called_once()


def _selftest_report() -> None:
    async def stream(
        _client: httpx.AsyncClient, _url: str, frames: int
    ) -> tuple[float, int, int]:
        return frames * 2e-6, frames, frames

    async def scale(_url: str, conns: int, _frames: int) -> tuple[float, float]:
        return (4, target_ratio) if conns == 100 else (conns + 20, 0.81)

    async def egress(_events: int, coalesce: int) -> float:
        return 8 if coalesce == 1 else 1

    for flags, repeats, target_ratio in (
        ((), 3, 0.91),
        (("--full",), 4, 0.91),
        (("--repeats", "1"), 1, 0.79999),
        (("--repeats", "2"), 2, 0.91),
        (("--full", "--repeats", "2"), 2, 0.91),
        (("--repeats", "5"), 5, 0.91),
    ):
        full = "--full" in flags
        bus_idx, stage_idx = iter(range(1, 9)), iter(range(1, 4))

        def cpu_samples(base: int, attempts: int) -> list[float]:
            assert attempts == repeats
            return [base + 4] + [base] * (attempts - 1)

        with (
            patch(f"{__name__}.limit_fds", return_value=8192),
            patch(f"{__name__}.SseFarm"),
            patch(f"{__name__}._stream_once", side_effect=stream),
            patch(f"{__name__}._run_conns", side_effect=scale) as run_conns,
            patch(f"{__name__}.EVENTBUS_SCALE", 101),
            patch(
                f"{__name__}._emit_samples",
                side_effect=lambda _event, _n, r: cpu_samples(10 * next(bus_idx), r),
            ),
            patch(
                f"{__name__}._stage",
                side_effect=lambda _fn, _n, r: cpu_samples(100 * next(stage_idx), r),
            ),
            patch(f"{__name__}._egress_once", side_effect=egress) as send,
            redirect_stdout(StringIO()) as stdout,
        ):
            status = main(("--case", "all", "--conns", "100", "--json", *flags))
        assert status == 0
        report = json.loads(stdout.getvalue())
        assert report["meta"]["repeats"] == repeats
        assert report["meta"]["mode"] == ("full" if full else "quick")
        levels = (1, 10, 100) if full else (100,)
        assert [call.args[1] for call in run_conns.await_args_list] == [
            size for size in levels for _ in range(repeats)
        ]
        events = 20000 if full else 8000
        assert [call.args for call in send.await_args_list] == [
            args
            for coalesce in (1, 16)
            for args in [(500, coalesce)] + [(events, coalesce)] * repeats
        ]
        rows = {}
        for name, case in report["cases"].items():
            for row in case["readings"]:
                assert row["key"] not in rows
                rows[row["key"]] = row
                samples = row["samples"]
                assert len(samples) == repeats
                median = statistics.median(samples)
                cost, stat = (
                    (min(samples), "min")
                    if name in ("read", "egress")
                    else (median, "median")
                )
                assert (row["us_per_event"], row["stat"]) == (cost, stat)
                assert row["spread"] == round((max(samples) - min(samples)) / median, 4)

        sources = [
            rows[key] for key in ("scale:100", "text:100", "composite", "coalesce:1")
        ]
        offset = 4 if repeats == 1 else 2 if repeats == 2 else 0
        expected_costs = [4, 30 + offset, 100 + offset, 8]
        budget = report["budget"]
        assert budget["target"] == {"conns": 100, "fps": 50, "events_per_s": 5000}
        degraded = target_ratio < 0.8
        expected_ratio = round(target_ratio, 4)
        assert (
            budget["reads_per_event"]
            == sources[0]["extra"]["reads_per_event"]
            == expected_ratio
        )
        assert budget["degraded"] is degraded
        assert ("degraded" in sources[0]["extra"]) is degraded
        for row, part, expected in zip(
            sources, budget["components"], expected_costs, strict=True
        ):
            assert row["us_per_event"] == part["us_per_event"] == expected
            assert row["cores_at_target"] == part["cores"] == round(expected * 0.005, 3)
        total = sum(expected_costs)
        assert budget["total"] == {
            "us_per_event": total,
            "cores": round(total * 0.005, 3),
        }

    for value in ("0", "-1"):
        with (
            patch(f"{__name__}.limit_fds") as setup,
            redirect_stderr(StringIO()) as stderr,
        ):
            try:
                main(("--repeats", value))
            except SystemExit as exc:
                assert exc.code == 2
            else:
                raise AssertionError("nonpositive repeats must fail argument parsing")
        setup.assert_not_called()
        assert "--repeats must be positive" in stderr.getvalue()


def _selftest() -> None:
    _selftest_eventbus_check()
    _selftest_cpu_sampling()
    _selftest_report_precision()
    _selftest_read_sampling()
    _selftest_failed_connection()
    _selftest_egress_timing()
    _selftest_egress_receiver()
    _selftest_report()


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="capacity 的入口微基准（每事件 CPU 的数字复现路径）",
    )
    parser.add_argument(
        "--case",
        default="all",
        choices=("read", "eventbus", "emit", "egress", "all"),
        help="跑哪个 case（默认 all）",
    )
    pacing = parser.add_mutually_exclusive_group()
    pacing.add_argument(
        "--quick",
        action="store_true",
        help="短档位（默认）：30 秒内跑完，够两位有效数字",
    )
    pacing.add_argument(
        "--full",
        action="store_true",
        help="更长的驻留与更多档位（数字更稳，耗时数倍）",
    )
    parser.add_argument("--json", action="store_true", help="只打印机器可读结果")
    parser.add_argument(
        "--repeats",
        type=int,
        help="每项计时尝试次数（quick 默认 3、full 默认 4，预热另计，read 可能筛样）",
    )
    parser.add_argument(
        "--conns", type=int, default=None, help="覆盖目标档连接数（默认 1000）"
    )
    parser.add_argument(
        "--check", action="store_true", help="检查 eventbus 档位的每事件成本增幅"
    )
    parser.add_argument(
        "--selftest", action="store_true", help="验证采样、预算与规模门禁"
    )
    args = parser.parse_args(list(argv) if argv is not None else None)
    if args.repeats is not None and args.repeats < 1:
        parser.error("--repeats must be positive")
    if args.selftest:
        _selftest()
        print("Capacity microbench selftests passed")
        return 0
    if args.check and args.case != "eventbus":
        parser.error("--check requires --case eventbus")
    if args.conns is not None and args.conns < 1:
        parser.error("--conns must be positive")

    repeats = args.repeats if args.repeats is not None else (4 if args.full else 3)
    conns = args.conns or TARGET_CONNS
    full = args.full
    fd_limit = limit_fds()
    if args.case in ("read", "all") and fd_limit < conns + 64:
        print(
            f"fd 上限 {fd_limit} 开不下 {conns} 条连接；请调低 --conns 或抬高 ulimit",
            file=sys.stderr,
        )
        return 2

    started = time.monotonic()
    if not args.json:
        print(
            f"capacity microbench — python {platform.python_version()}, "
            f"loop={'uvloop' if has_uvloop() else 'asyncio'}, "
            f"mode={'full' if full else 'quick'}, fd={fd_limit}, 每项尝试 {repeats} 次, "
            f"目标档 {conns}×{TARGET_FPS} 帧/s"
        )

    cases: dict[str, CaseResult] = {}

    wanted = (
        ("read", "eventbus", "emit", "egress") if args.case == "all" else (args.case,)
    )

    if "read" in wanted:
        result = CaseResult("read")
        wakeup, wakeup_notes = run_sync(
            _read_wakeup(
                groups=(1, 4, 16) if not full else (1, 2, 4, 8, 16),
                writes=30 if not full else 80,
                repeats=repeats,
            )
        )
        result.readings += wakeup
        result.notes += wakeup_notes
        # quick 只跑目标档：单连接的「冷唤醒价」由 read 的第一档给（同一形态、口径一致），
        # 再跑一遍 1 连接会与它互相矛盾（进程已经被前面的档焐热了）。
        levels = (conns,) if not full else tuple(dict.fromkeys((1, 10, 100, conns)))
        scale, scale_notes = run_sync(
            _read_scale(levels, frames=30 if not full else 100, repeats=repeats)
        )
        result.readings += scale
        result.notes += scale_notes
        fixed, marginal = _fit_fixed_marginal(wakeup)
        target_read = result.by_key(f"scale:{conns}")
        result.notes.append(
            f"单连接最小二乘：每次唤醒固定 {fixed:.0f} µs + 每帧 {marginal:.1f} µs"
            "（各档采用合格轮次的 µs/读中位数）"
        )
        result.notes.append(
            f"{conns} 连接档实测每事件 {target_read.us_per_event:.1f} µs，"
            f"同轮 reads/event = {target_read.extra['reads_per_event']:.3f}"
        )
        result.notes.append(f"上游每帧 {len(SSE_FRAME)} B，{PACE_S * 1000:.0f} ms/帧")
        cases["read"] = result

    status = 0
    if "eventbus" in wanted:
        sizes = {1, conns}
        if full or args.case == "eventbus":
            sizes.add(EVENTBUS_SCALE)
        levels = sorted(sizes)
        eventbus = _case_eventbus(levels, 8000 if not full else 20000, repeats)
        cases["eventbus"] = eventbus
        errors = _eventbus_scale_errors(eventbus, levels)
        if args.check and errors:
            for error in errors:
                print(error, file=sys.stderr)
            status = 1

    if "emit" in wanted:
        cases["emit"] = _case_emit(50000 if not full else 200000, repeats)

    if "egress" in wanted:
        cases["egress"] = _case_egress(8000 if not full else 20000, repeats, 16)

    budget = _budget(cases, conns) if args.case == "all" else None

    if args.json:
        print(
            json.dumps(
                {
                    "meta": {
                        "python": platform.python_version(),
                        "platform": platform.platform(),
                        "loop": "uvloop" if has_uvloop() else "asyncio",
                        "mode": "full" if full else "quick",
                        "fd_limit": fd_limit,
                        "repeats": repeats,
                        "payload_hint_bytes": PAYLOAD_HINT_BYTES,
                    },
                    "cases": {
                        name: {
                            "readings": [r.as_dict(conns) for r in res.readings],
                            "notes": res.notes,
                        }
                        for name, res in cases.items()
                    },
                    "budget": budget,
                },
                ensure_ascii=False,
                indent=2,
            )
        )
        return status

    for result in cases.values():
        _print_case(result, conns)
    if budget is not None:
        _print_budget(budget)
    print(f"\n总耗时 {time.monotonic() - started:.1f} s")
    return status


if __name__ == "__main__":
    sys.exit(main())
