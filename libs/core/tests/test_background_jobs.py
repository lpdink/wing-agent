"""周期后台任务清单（``wing.background``）：每个任务自己声明，组合根只装配一次。

守的边界：

- **清单齐全**：五个任务（session-eviction / session-archive / session-catalog /
  db-reclaim / spill-retention）各一条声明，名称 / 周期 / 首轮延迟 / 回调绑定逐项钉住——
  周期与首轮延迟读的是传进来的那份 config，不是模块里的默认值；
- **幂等 replace**：重复装同一份清单不会留下第二个 job，回调指向**新的** runtime
  （转入失败后的重试会拿到新的 runtime，旧 job 不能留着）；
- **spill-retention**：回调真跑一轮清理，且文件 I/O 在线程里（不在事件循环里）。
"""

from __future__ import annotations

import inspect
import os
import threading
import time
from pathlib import Path

import pytest

from wing.background import (
    BackgroundScheduler,
    PeriodicJob,
    build_background_jobs,
    install_background_jobs,
)
from wing.background.db_reclaim import (
    DB_RECLAIM_INTERVAL_SECONDS,
    DB_RECLAIM_STARTUP_DELAY_SECONDS,
)
from wing.background.session_catalog import CATALOG_BACKFILL_INTERVAL_SECONDS
from wing.background.spill_retention import (
    SPILL_SWEEP_INTERVAL_SECONDS,
    SweepResult,
    spill_retention_job,
)
from wing.config import AgentConfig, Config, ProviderConfig, SessionsConfig
from wing.config.models import ArchiveConfig, EvictionConfig
from wing.spill import spill_dir

#: 一天（秒）：年龄换算不写裸数字。
DAY = 86400.0

#: 本文件钉住的全部任务声明（名字是宿主里的身份，也是 ``/api/metrics`` 的 job 标签）。
JOB_NAMES = [
    "session-eviction",
    "session-archive",
    "session-catalog",
    "db-reclaim",
    "spill-retention",
]


class _FakeRuntime:
    """只当「依赖」用：三个 job 各自要的回调入口在这里各有一个。"""

    async def reap_idle_sessions(self) -> list[str]:
        return []

    async def archive_stale_sessions(self) -> list[str]:
        return []

    async def backfill_session_catalog(self) -> int:
        return 0


def _config() -> Config:
    """一份把两个周期与首轮延迟都拨离默认值的配置（钉「读的是传入的 config」）。"""
    return Config(
        providers=[
            ProviderConfig(
                name="local",
                base_url="http://127.0.0.1:1/v1",
                api_key="k",
                models=[{"name": "m"}],
            )
        ],
        agents=[AgentConfig(name="default", model="m")],
        sessions=SessionsConfig(
            eviction=EvictionConfig(sweep_interval_seconds=12.0),
            archive=ArchiveConfig(
                sweep_interval_seconds=345.0, startup_delay_seconds=6.5
            ),
        ),
    )


def _plant(tmp_dir: Path, name: str, *, age_days: float) -> Path:
    """在 ``tmp_dir`` 里造一个文件，mtime 拨到 ``age_days`` 天前。"""
    tmp_dir.mkdir(parents=True, exist_ok=True)
    path = tmp_dir / name
    path.write_bytes(b"x" * 16)
    stamp = time.time() - age_days * DAY
    os.utime(path, (stamp, stamp))
    return path


def test_build_background_jobs_declares_every_job(tmp_path: Path) -> None:
    """每个任务各一条声明：名称 / 周期 / 首轮延迟 / 回调绑定。"""
    runtime = _FakeRuntime()
    jobs = build_background_jobs(
        config=_config(),
        runtime=runtime,  # ty: ignore[invalid-argument-type]
        wing_home=tmp_path,
    )

    assert [job.name for job in jobs] == JOB_NAMES
    by_name = {job.name: job for job in jobs}

    eviction = by_name["session-eviction"]
    assert eviction.interval_seconds == 12.0
    assert eviction.initial_delay_seconds is None  # 缺省 = 一个完整周期之后
    assert eviction.callback == runtime.reap_idle_sessions

    archive = by_name["session-archive"]
    assert archive.interval_seconds == 345.0
    assert archive.initial_delay_seconds == 6.5
    assert archive.callback == runtime.archive_stale_sessions

    catalog = by_name["session-catalog"]
    assert catalog.interval_seconds == CATALOG_BACKFILL_INTERVAL_SECONDS == 86400.0
    assert catalog.initial_delay_seconds == 0
    assert catalog.callback == runtime.backfill_session_catalog

    db_reclaim = by_name["db-reclaim"]
    assert db_reclaim.interval_seconds == DB_RECLAIM_INTERVAL_SECONDS == 86400.0
    assert db_reclaim.initial_delay_seconds == DB_RECLAIM_STARTUP_DELAY_SECONDS == 15.0

    spill = by_name["spill-retention"]
    assert spill.interval_seconds == SPILL_SWEEP_INTERVAL_SECONDS == 6 * 3600.0
    assert spill.initial_delay_seconds == 0


def test_install_background_jobs_registers_all_and_replaces_on_retry(
    tmp_path: Path,
) -> None:
    """一次装配装上全部任务；重装（转入失败后重试）只换回调，不留第二份。"""
    scheduler = BackgroundScheduler()
    config = _config()
    first, second = _FakeRuntime(), _FakeRuntime()

    install_background_jobs(
        scheduler,
        config=config,
        runtime=first,  # ty: ignore[invalid-argument-type]
        wing_home=tmp_path,
    )
    assert set(scheduler.jobs) == set(JOB_NAMES)

    install_background_jobs(
        scheduler,
        config=config,
        runtime=second,  # ty: ignore[invalid-argument-type]
        wing_home=tmp_path,
    )

    assert sorted(scheduler.jobs) == sorted(JOB_NAMES)  # 名字相同，仍各一个
    assert scheduler._jobs["session-eviction"].callback == second.reap_idle_sessions
    assert scheduler._jobs["session-archive"].callback == second.archive_stale_sessions
    assert (
        scheduler._jobs["session-catalog"].callback == second.backfill_session_catalog
    )


@pytest.mark.asyncio
async def test_replace_job_overwrites_interval_and_callback() -> None:
    """``replace_job`` 就是 remove + add：同一个名字只剩一份，参数取后装的那份。"""

    async def first() -> None:
        return None

    async def second() -> None:
        return None

    scheduler = BackgroundScheduler()
    scheduler.replace_job(PeriodicJob("example-job", 10.0, first))
    scheduler.replace_job(PeriodicJob("example-job", 20.0, second))

    assert scheduler.jobs == ["example-job"]
    installed = scheduler._jobs["example-job"]
    assert installed.interval == 20.0
    assert installed.callback is second


@pytest.mark.asyncio
async def test_spill_retention_job_sweeps_expired_spills_off_the_event_loop(
    tmp_path: Path, monkeypatch
) -> None:
    """``spill-retention`` 的回调真跑一轮清理，且文件 I/O 在线程里。"""
    from wing.background import spill_retention

    tmp_dir = spill_dir(tmp_path)
    expired = _plant(tmp_dir, "wing_truncated_old.txt", age_days=10.0)
    fresh = _plant(tmp_dir, "wing_truncated_new.txt", age_days=1.0)

    threads: list[threading.Thread] = []
    real_sweep = spill_retention.sweep_spills

    def _recorded_sweep(wing_home: Path) -> SweepResult:
        threads.append(threading.current_thread())
        return real_sweep(wing_home)

    monkeypatch.setattr(spill_retention, "sweep_spills", _recorded_sweep)

    pending = spill_retention_job(tmp_path).callback()
    assert inspect.isawaitable(pending)
    await pending

    assert not expired.exists()
    assert fresh.is_file()
    assert len(threads) == 1
    assert threads[0] is not threading.current_thread()
