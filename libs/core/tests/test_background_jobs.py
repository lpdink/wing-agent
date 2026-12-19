"""周期后台任务清单（``wing.background``）：每个任务自己声明，组合根只装配一次。

守的边界：

- **清单齐全**：每个任务一条声明（见 ``JOB_NAMES``），名称 / 周期 / 首轮延迟 / 回调绑定
  逐项钉住——周期与首轮延迟读的是传进来的那份 config，不是模块里的默认值；
- **依赖显式**：任务要什么就在这里交什么（``config`` / ``runtime`` / ``terminals``）——
  ``terminal-reap`` 的终端服务不挂在 runtime 上，走的是和 ``config`` / ``runtime``
  同一条入参路子；
- **幂等 replace**：重复装同一份清单不会留下第二个 job，回调指向**新的**依赖
  （转入失败后的重试会拿到新的 runtime，旧 job 不能留着）。
"""

from __future__ import annotations

import pytest

from wing.background import (
    BackgroundScheduler,
    PeriodicJob,
    build_background_jobs,
    install_background_jobs,
)
from wing.background.archive_compress import (
    COMPRESS_INTERVAL_SECONDS,
    COMPRESS_STARTUP_DELAY_SECONDS,
)
from wing.background.db_reclaim import (
    DB_RECLAIM_INTERVAL_SECONDS,
    DB_RECLAIM_STARTUP_DELAY_SECONDS,
)
from wing.background.session_catalog import CATALOG_BACKFILL_INTERVAL_SECONDS
from wing.background.spill_retention import SPILL_SWEEP_INTERVAL_SECONDS
from wing.background.terminal_reap import TERMINAL_REAP_INTERVAL_SECONDS
from wing.background.usage_rollup import (
    USAGE_ROLLUP_INTERVAL_SECONDS,
    USAGE_ROLLUP_STARTUP_DELAY_SECONDS,
)
from wing.config import AgentConfig, Config, ProviderConfig, SessionsConfig
from wing.config.models import ArchiveConfig, EvictionConfig
from wing.gateway.terminal.service import TERMINAL_IDLE_TTL_SECONDS

#: 本文件钉住的全部任务声明（名字是宿主里的身份，也是 ``/api/metrics`` 的 job 标签）。
JOB_NAMES = [
    "session-eviction",
    "session-archive",
    "session-catalog",
    "archive-compress",
    "db-reclaim",
    "spill-retention",
    "usage-rollup",
    "terminal-reap",
]


class _FakeRuntime:
    """只当「依赖」用：三个 job 各自要的回调入口在这里各有一个。"""

    trace = None

    async def reap_idle_sessions(self) -> list[str]:
        return []

    async def archive_stale_sessions(self) -> list[str]:
        return []

    async def backfill_session_catalog(self) -> int:
        return 0

    async def compress_archived_sessions(self) -> int:
        return 0

    async def ensure_usage_rollup(self) -> bool:
        return True


class _FakeTerminals:
    """``terminal-reap`` 的依赖：只记下 job 传了什么，不碰真的 PTY。"""

    def __init__(self) -> None:
        self.reaped: list[float] = []

    async def reap(self, *, idle_seconds: float) -> list[str]:
        self.reaped.append(idle_seconds)
        return ["t-reaped"]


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


def test_build_background_jobs_declares_every_job() -> None:
    """每个任务一条声明：名称 / 周期 / 首轮延迟 / 回调绑定。"""
    runtime = _FakeRuntime()
    jobs = build_background_jobs(
        config=_config(),
        runtime=runtime,  # ty: ignore[invalid-argument-type]
        terminals=_FakeTerminals(),  # ty: ignore[invalid-argument-type]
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

    compress = by_name["archive-compress"]
    assert compress.interval_seconds == COMPRESS_INTERVAL_SECONDS == 60.0
    assert compress.initial_delay_seconds == COMPRESS_STARTUP_DELAY_SECONDS == 30.0
    assert compress.callback == runtime.compress_archived_sessions

    db_reclaim = by_name["db-reclaim"]
    assert db_reclaim.interval_seconds == DB_RECLAIM_INTERVAL_SECONDS == 86400.0
    assert db_reclaim.initial_delay_seconds == DB_RECLAIM_STARTUP_DELAY_SECONDS == 15.0

    spill = by_name["spill-retention"]
    assert spill.interval_seconds == SPILL_SWEEP_INTERVAL_SECONDS == 6 * 3600.0
    assert spill.initial_delay_seconds == 0

    rollup = by_name["usage-rollup"]
    assert rollup.interval_seconds == USAGE_ROLLUP_INTERVAL_SECONDS == 86400.0
    assert rollup.initial_delay_seconds == USAGE_ROLLUP_STARTUP_DELAY_SECONDS == 15.0
    assert rollup.callback == runtime.ensure_usage_rollup

    reap = by_name["terminal-reap"]
    assert reap.interval_seconds == TERMINAL_REAP_INTERVAL_SECONDS == 60.0
    # 首轮延迟与周期同一个数字：启动后 60 s 才第一次扫（不是启动即扫）。
    assert reap.initial_delay_seconds == TERMINAL_REAP_INTERVAL_SECONDS


@pytest.mark.asyncio
async def test_terminal_reap_job_reaps_with_the_service_idle_ttl() -> None:
    """``terminal-reap`` 的载荷就是 ``TerminalService.reap(idle_seconds=TTL)``。

    TTL 的口径只有一份（``wing.gateway.terminal.service``）：job 不自己抄一遍数字。
    """
    terminals = _FakeTerminals()
    jobs = build_background_jobs(
        config=_config(),
        runtime=_FakeRuntime(),  # ty: ignore[invalid-argument-type]
        terminals=terminals,  # ty: ignore[invalid-argument-type]
    )
    by_name = {job.name: job for job in jobs}

    assert await by_name["terminal-reap"].callback() == ["t-reaped"]
    assert terminals.reaped == [TERMINAL_IDLE_TTL_SECONDS]


@pytest.mark.asyncio
async def test_install_background_jobs_registers_all_and_replaces_on_retry() -> None:
    """一次装配装上全部任务；重装（转入失败后重试）只换回调，不留第二份。"""
    scheduler = BackgroundScheduler()
    config = _config()
    first, second = _FakeRuntime(), _FakeRuntime()
    first_terminals, second_terminals = _FakeTerminals(), _FakeTerminals()

    install_background_jobs(
        scheduler,
        config=config,
        runtime=first,  # ty: ignore[invalid-argument-type]
        terminals=first_terminals,  # ty: ignore[invalid-argument-type]
    )
    assert set(scheduler.jobs) == set(JOB_NAMES)

    install_background_jobs(
        scheduler,
        config=config,
        runtime=second,  # ty: ignore[invalid-argument-type]
        terminals=second_terminals,  # ty: ignore[invalid-argument-type]
    )

    assert sorted(scheduler.jobs) == sorted(JOB_NAMES)  # 名字相同，仍各一个
    assert scheduler._jobs["session-eviction"].callback == second.reap_idle_sessions
    assert scheduler._jobs["session-archive"].callback == second.archive_stale_sessions
    assert (
        scheduler._jobs["session-catalog"].callback == second.backfill_session_catalog
    )
    assert (
        scheduler._jobs["archive-compress"].callback
        == second.compress_archived_sessions
    )
    assert scheduler._jobs["usage-rollup"].callback == second.ensure_usage_rollup
    # ``terminal-reap`` 的回调是闭包（要带 TTL），只能靠"跑一遍看它打谁"来钉 replace：
    # 它必须落在**新的**终端服务上，旧的收不到任何东西。
    assert await scheduler._jobs["terminal-reap"].callback() == ["t-reaped"]
    assert first_terminals.reaped == []
    assert second_terminals.reaped == [TERMINAL_IDLE_TTL_SECONDS]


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
