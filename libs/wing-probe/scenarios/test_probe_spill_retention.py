"""溢写文件（``$WING_HOME/core/tmp/wing_truncated_*.txt``）的保留期：真网关进程里的三条边界。

| 场景 | 契约 |
|---|---|
| `test_spill_retention_sweeps_expired_and_leaves_the_rest` | 网关启动后第一个 tick 跑一轮 `spill-retention`：mtime 超过 7 天的溢写文件被删；窗内的溢写文件与同目录的外人文件**必须还在**（字节不变） |

WHEN 在 ``$WING_HOME/core/tmp`` 里播三个文件（过期溢写 / 窗内溢写 / 同目录的外人文件）
→ ``restart_gateway()``（重启 = 新的第一个 tick）
THEN 过期那个在 10 s 内消失；另两个仍在、字节不变。

破坏态是**结构性**的：没有那个后台 job，这个目录不会被任何代码碰过——不是「慢一点」，
是**永远不会删**（``$WING_HOME/core/tmp`` 曾经无界增长就是这么来的）。所以判据是磁盘上
的结果，不是时间比值。

不经 HTTP / WS 断言：保留策略没有任何观测端点（``/api/metrics`` 只有 job 的成败与耗时，
不报「删了几个」），磁盘上的文件才是它唯一的对外形状。
"""

from __future__ import annotations

import asyncio
import os
import time
from pathlib import Path

import pytest

from wing_probe import Probe

#: 播下去的年龄（天）：保留期是 7 天（`wing.background.spill_retention.RETENTION_DAYS`，与应用日志同口径）。
EXPIRED_DAYS = 8.0
FRESH_DAYS = 1.0

#: 等第一个 tick 的窗口：`initial_delay_seconds=0` 让它在启动后立刻跑（实测 ~1 s）。
#: 10 s 是这个断言的窗口上界——现状（没有任何清理路径）等满也不会有任何变化。
SWEEP_DEADLINE = 10.0
POLL_INTERVAL = 0.1

#: 溢写文件名的前缀（`wing.spill.SPILL_PREFIX` 的对外契约）。
SPILL_PREFIX = "wing_truncated_"

#: 过期溢写文件的字节（非空即可：断言的是「整份消失」）。
EXPIRED_PAYLOAD = b"expired full result\n" * 4
FRESH_PAYLOAD = b"fresh full result\n" * 2
FOREIGN_PAYLOAD = b"not a spill file\n"


def _plant(tmp_dir: Path, name: str, payload: bytes, *, age_days: float) -> Path:
    """在 ``tmp_dir`` 里播一个文件，mtime 拨到 ``age_days`` 天前。"""
    tmp_dir.mkdir(parents=True, exist_ok=True)
    path = tmp_dir / name
    path.write_bytes(payload)
    stamp = time.time() - age_days * 86400.0
    os.utime(path, (stamp, stamp))
    return path


@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_spill_retention_sweeps_expired_and_leaves_the_rest(probe: Probe) -> None:
    # 落盘目录是 `get_wing_home()/tmp` = `$WING_HOME/core/tmp`（配置 / 存储同根）。
    tmp_dir = probe.env.wing_home / "core" / "tmp"
    expired = _plant(
        tmp_dir, f"{SPILL_PREFIX}expired.txt", EXPIRED_PAYLOAD, age_days=EXPIRED_DAYS
    )
    fresh = _plant(
        tmp_dir, f"{SPILL_PREFIX}fresh.txt", FRESH_PAYLOAD, age_days=FRESH_DAYS
    )
    # 同目录的外人文件：`tmp` 不是溢写模块独占的，它一个字节都不能被动。
    foreign = _plant(tmp_dir, "other.txt", FOREIGN_PAYLOAD, age_days=EXPIRED_DAYS)

    # 播完先确认三个都还在：probe fixture 起的那个网关进程也有 `spill-retention` 的
    # 第一个 tick，它若抢在播文件之前扫完，下面「过期那个消失了」就不再是重启后的功劳。
    assert expired.exists(), "首轮 sweep 抢在播文件之前跑完了（场景竞争）"

    # 重启 → 新进程的第一个 tick 跑一轮 `spill-retention`。
    await probe.restart_gateway()

    deadline = time.monotonic() + SWEEP_DEADLINE
    while expired.exists() and time.monotonic() < deadline:
        await asyncio.sleep(POLL_INTERVAL)

    assert not expired.exists(), (
        f"过期的溢写文件没有被清理：后台 job spill-retention 没跑起来（等满 "
        f"{SWEEP_DEADLINE:.0f}s，{expired} 仍在）"
    )
    assert fresh.read_bytes() == FRESH_PAYLOAD, "窗内的溢写文件被误删了"
    assert foreign.read_bytes() == FOREIGN_PAYLOAD, "同目录的外人文件被误删了"
