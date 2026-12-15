"""磁盘水位心跳场景：真网关里 ``disk-watermark`` 那颗 job 真的注册并在跑。

被守的语义（``gateway.disk_watermark`` + 网关的 ``disk-watermark`` 后台 job）：

- **job 注册并在跑**：``/metrics`` 里有
  ``wing_background_job_last_success_timestamp_seconds{job="disk-watermark"}``
  ——这个 gauge 只在 ``BackgroundScheduler._run_due_jobs`` 的**成功分支**才 set，
  所以它出现 = job 装上了、被调度到了、payload 跑完了（首轮 ``initial_delay_seconds=0``，
  网关起来后的第一个 tick 就跑）；
- **不需要把盘写满**：阈值（5 GiB / 总量 2% 取大者）是常量，场景只证心跳活着——
  翻转那一条由 ``libs/core/tests/test_disk_watermark.py`` 的注入读数钉住。
"""

from __future__ import annotations

import asyncio
import time

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import Probe, Turn

MODEL = "probe/disk-watermark"

#: job 的周期是 60 s，首轮 immediate：给首轮留足余量（网关已起 + 第一个 tick）。
BEAT_WITHIN_SECONDS = 30.0


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_disk_watermark_job_reports_a_successful_round(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="ok"))
    session = await probe.session(model=MODEL)
    result = await session.chat("hi")
    assert result.data["subtype"] == "success", result.data
    http = probe.driver_required.http

    deadline = time.monotonic() + BEAT_WITHIN_SECONDS
    success_series = (
        "wing_background_job_last_success_timestamp_seconds",
        (("job", "disk-watermark"),),
    )
    while True:
        scrape = await scrape_metrics(http)
        if success_series in scrape.samples:
            break
        assert time.monotonic() < deadline, (
            "disk-watermark job 30 s 内没有跑成功过一轮；"
            f"已见序列：{sorted(name for name, _ in scrape.samples)}"
        )
        await asyncio.sleep(0.5)

    assert scrape.samples[success_series].value > 0
    # 每 60 s 一轮的失败计数不该被这次采样碰到（series 只在失败过之后才存在）
    failures = scrape.samples.get(
        ("wing_background_job_failures_total", (("job", "disk-watermark"),))
    )
    assert failures is None or failures.value == 0, failures
