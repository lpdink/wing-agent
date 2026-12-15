"""溢写文件的保留策略（``wing.background.spill_retention``）与它的后台清扫任务。

为什么需要它：``$WING_HOME/core/tmp`` 此前没有任何一条删除路径（12 周攒到 2188 个文件
/ 325 MB）；落盘契约（目录 / 命名 / 上限 / 写盘）在 ``wing.spill``，见
``tests/test_spill.py``。

这里守的边界：

- **只删自己的**：前缀 + 后缀 + ``S_ISREG``（外人文件、别的后缀、子目录、符号链接全不动）；
- **年龄优先、总量兜底**：过期先删；余下仍超上限时最老的先删到回上限；``retention_days<=0``
  关掉年龄闸（与 ``sessions.archive.idle_days`` 同款语义）；
- **清理从不抛**：删不掉 / stat 不出来 / 目录不可读都只记 ``failures`` 并留 warning；
  并发消失算成功；目录不存在 / 不是目录是 noop；
- **部分失败进指标**：有路径删不掉时 job 回调抛 ``SpillSweepIncomplete``（调度器据此记
  ``wing_background_job_failures_total``，不再刷新 ``last_success``）；
- **接线**：真 ``GatewayServer`` 注册了 ``spill-retention`` job 且第一个 tick 就扫掉过期
  文件——没有这个 job，这个目录永远不会被任何代码碰过。
"""

from __future__ import annotations

import os
import threading
import time
from pathlib import Path

import pytest
from _support import spill_file

from wing.background.spill_retention import (
    MAX_BYTES,
    RETENTION_DAYS,
    SpillSweepIncomplete,
    SweepResult,
    spill_retention_job,
    sweep_spills,
)
from wing.spill import spill_dir

#: 一天（秒）：年龄断言一律用它换算，不写裸数字。
DAY = 86400.0

#: root 会绕过目录权限位（下面对权限的断言在 root 下不成立）。
ROOT = hasattr(os, "geteuid") and os.geteuid() == 0

#: 真网关注入的最小合法配置（lifespan 需要一份能进正常模式的配置）。
VALID_YAML = """\
providers:
  - name: local
    base_url: http://127.0.0.1:1/v1
    api_key: k
    models: [{name: m}]
agents:
  - name: default
    model: m
"""


# ── 年龄：过期的删、窗内的留 ──────────────────────────────────


def test_sweep_removes_only_expired_spills(tmp_path: Path) -> None:
    """mtime 超过保留期的删掉；窗内的原样留着（字节不变）。"""
    expired = spill_file(tmp_path, "wing_truncated_old.txt", age_days=8, size=100)
    fresh = spill_file(tmp_path, "wing_truncated_new.txt", age_days=1, size=30)

    result = sweep_spills(tmp_path)

    assert not expired.exists()
    assert fresh.is_file() and fresh.read_bytes() == b"x" * 30
    assert result == SweepResult(
        scanned=2,
        expired=1,
        evicted=0,
        removed_bytes=100,
        kept_bytes=30,
        failures=0,
    )
    assert result.removed == 1


def test_retention_cutoff_is_measured_in_days(tmp_path: Path) -> None:
    """判据是 mtime 与 ``retention_days`` 天前那一刻的大小关系（``now`` 可注入）。"""
    now = time.time()
    stale = spill_file(tmp_path, "wing_truncated_stale.txt", age_days=7.01)
    just_fresh = spill_file(tmp_path, "wing_truncated_fresh.txt", age_days=6.99)

    result = sweep_spills(tmp_path, retention_days=RETENTION_DAYS, now=now)

    assert not stale.exists()
    assert just_fresh.is_file()
    assert (result.expired, result.kept_bytes) == (1, 10)


def test_a_spill_exactly_at_the_cutoff_is_kept(tmp_path: Path) -> None:
    """「早于 N 天」不含等号：恰好 N 天的留、再早一秒的删。"""
    now = time.time()
    at_cutoff = spill_file(tmp_path, "wing_truncated_exact.txt", age_days=7)
    os.utime(at_cutoff, (now - 7 * DAY, now - 7 * DAY))
    one_second_past = spill_file(tmp_path, "wing_truncated_past.txt", age_days=7)
    stamp = now - 7 * DAY - 1.0
    os.utime(one_second_past, (stamp, stamp))

    result = sweep_spills(tmp_path, now=now)

    assert at_cutoff.is_file()
    assert not one_second_past.exists()
    assert result.expired == 1


def test_retention_days_zero_turns_off_the_age_gate(tmp_path: Path) -> None:
    """``retention_days <= 0`` = 没有年龄闸（与 ``sessions.archive.idle_days`` 同款语义）。"""
    old = spill_file(tmp_path, "wing_truncated_old.txt", age_days=30, size=100)
    fresh = spill_file(tmp_path, "wing_truncated_fresh.txt", age_days=0, size=20)

    result = sweep_spills(tmp_path, retention_days=0)

    assert old.is_file() and fresh.is_file()
    assert result == SweepResult(scanned=2, kept_bytes=120)


# ── 只删自己的：前缀 / 后缀 / 普通文件 ────────────────────────


def test_sweep_ignores_foreign_files_in_the_shared_tmp_dir(tmp_path: Path) -> None:
    """``tmp`` 目录不是本模块独占的：别人的名字一个都不碰。"""
    others = [
        spill_file(tmp_path, "notes.txt", age_days=30),
        spill_file(tmp_path, "wing_truncated_but.json", age_days=30),
        spill_file(tmp_path, "prefix_wing_truncated_x.txt", age_days=30),
    ]
    own = spill_file(tmp_path, "wing_truncated_own.txt", age_days=30)

    result = sweep_spills(tmp_path)

    assert [path.is_file() for path in others] == [True, True, True]
    assert not own.exists()
    assert result == SweepResult(
        scanned=1, expired=1, removed_bytes=10, failures=0, kept_bytes=0
    )


def test_sweep_ignores_directories_and_symlinks(tmp_path: Path) -> None:
    """同名子目录与符号链接都不是溢写文件（不递归、不跟链接、不删）。"""
    tmp_dir = spill_dir(tmp_path)
    subdir = tmp_dir / "wing_truncated_dir.txt"
    subdir.mkdir(parents=True)
    (subdir / "wing_truncated_inner.txt").write_bytes(b"x" * 10)
    target = tmp_path / "outside.txt"
    target.write_bytes(b"x" * 10)
    link = tmp_dir / "wing_truncated_link.txt"
    link.symlink_to(target)
    for path in (subdir, link, target):
        stamp = time.time() - 30 * DAY
        os.utime(path, (stamp, stamp), follow_symlinks=False)

    result = sweep_spills(tmp_path)

    assert subdir.is_dir() and (subdir / "wing_truncated_inner.txt").is_file()
    assert link.is_symlink() and target.is_file()
    assert result == SweepResult()


# ── 总量上限：最老的先删 ──────────────────────────────────────


def test_sweep_evicts_oldest_spills_until_under_the_cap(tmp_path: Path) -> None:
    """年龄闸全放行时，超上限的部分按「最老的先删」逐出。"""
    paths = [
        spill_file(tmp_path, f"wing_truncated_{age}.txt", age_days=age, size=100)
        for age in (4, 3, 2, 1)
    ]

    result = sweep_spills(tmp_path, max_bytes=250)

    assert [path.exists() for path in paths] == [False, False, True, True]
    assert result == SweepResult(
        scanned=4,
        expired=0,
        evicted=2,
        removed_bytes=200,
        kept_bytes=200,
        failures=0,
    )


def test_cap_pressure_evicts_even_a_fresh_spill(tmp_path: Path) -> None:
    """上限赢过年龄：被撑爆时「最老的先删」不看年龄，几小时龄的也会被逐出。

    这是有界的代价：``RETENTION_DAYS`` 是常态保留期、不是承诺（见 `sweep_spills`
    的契约）——上限是硬限，超了就得让位，哪怕文件才写了 2 小时。
    """
    paths = [
        spill_file(tmp_path, f"wing_truncated_{name}.txt", age_days=age, size=100)
        for name, age in (("2h", 2 / 24), ("1h", 1 / 24), ("5m", 5 / 1440))
    ]

    result = sweep_spills(tmp_path, max_bytes=250)

    assert [path.exists() for path in paths] == [False, True, True]
    assert (result.expired, result.evicted, result.kept_bytes) == (0, 1, 200)


def test_sweep_leaves_the_dir_alone_when_exactly_at_the_cap(tmp_path: Path) -> None:
    """上限是「不超」，不是「小于」：恰好等于上限时一个都不删。"""
    paths = [
        spill_file(tmp_path, f"wing_truncated_{age}.txt", age_days=age, size=100)
        for age in (2, 1)
    ]

    result = sweep_spills(tmp_path, max_bytes=200)

    assert all(path.is_file() for path in paths)
    assert result.removed == 0 and result.kept_bytes == 200


def test_expired_bytes_are_freed_before_the_cap_is_measured(tmp_path: Path) -> None:
    """两个闸是先后关系：过期那批删掉之后，余下的才拿去和上限比。"""
    old = spill_file(tmp_path, "wing_truncated_old.txt", age_days=30, size=500)
    fresh = spill_file(tmp_path, "wing_truncated_fresh.txt", age_days=1, size=100)

    result = sweep_spills(tmp_path, max_bytes=100)

    assert not old.exists()
    assert fresh.is_file()
    assert result == SweepResult(
        scanned=2,
        expired=1,
        evicted=0,
        removed_bytes=500,
        kept_bytes=100,
        failures=0,
    )


# ── 清理从不抛，但也不静默 ────────────────────────────────────


def test_sweep_missing_dir_is_a_noop(tmp_path: Path) -> None:
    """目录不存在（还没写过溢写文件 / 被别处清掉）→ 空结果，不抛。"""
    assert sweep_spills(tmp_path / "no-such-wing-home") == SweepResult()


def test_sweep_on_a_path_that_is_not_a_directory_is_a_noop(tmp_path: Path) -> None:
    """``tmp`` 被一个普通文件占住（落盘会失败）→ 同样只是 noop。"""
    occupied = spill_dir(tmp_path)
    occupied.parent.mkdir(parents=True, exist_ok=True)
    occupied.write_text("not a directory", encoding="utf-8")

    assert sweep_spills(tmp_path) == SweepResult()
    assert occupied.is_file()


@pytest.mark.skipif(ROOT, reason="root bypasses directory permission bits")
def test_unremovable_spills_are_counted_not_raised(
    tmp_path: Path, wing_warnings: list[str]
) -> None:
    """删不掉 → 记 ``failures`` + 一条带样例路径的 warning（后台 job 不能被拖垮）。"""
    stuck = spill_file(tmp_path, "wing_truncated_stuck.txt", age_days=30, size=100)
    tmp_dir = spill_dir(tmp_path)
    tmp_dir.chmod(0o500)  # 读 + 进入：列得出、stat 得到，删不掉
    try:
        result = sweep_spills(tmp_path)
    finally:
        tmp_dir.chmod(0o700)

    assert stuck.is_file()
    assert (result.expired, result.failures, result.kept_bytes) == (0, 1, 100)
    warning = next(m for m in wing_warnings if "could not be swept" in m)
    assert str(stuck) in warning  # 有路径可查，不是只有一个数字


def test_a_single_stuck_spill_is_not_retried_in_the_cap_pass(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """只有那个删不掉的路径失败：上限闸跳过它（不重试），后面的照常让位。"""
    stuck = spill_file(tmp_path, "wing_truncated_stuck.txt", age_days=30, size=100)
    fresh = spill_file(tmp_path, "wing_truncated_fresh.txt", age_days=1, size=100)
    real_unlink = Path.unlink
    attempts: list[Path] = []

    def _unlink(self: Path, *, missing_ok: bool = False) -> None:
        attempts.append(self)
        if self == stuck:
            raise PermissionError(f"{self}: permission denied")
        real_unlink(self, missing_ok=missing_ok)

    monkeypatch.setattr(Path, "unlink", _unlink)

    result = sweep_spills(tmp_path, max_bytes=100)

    assert stuck.is_file() and not fresh.exists()
    assert (result.expired, result.evicted, result.failures) == (0, 1, 1)
    assert result.kept_bytes == 100  # 删不掉的那个仍占着字节
    assert attempts.count(stuck) == 1  # 过期闸试过一次，上限闸不再重试


@pytest.mark.skipif(ROOT, reason="root bypasses directory permission bits")
def test_a_stuck_spill_is_counted_once_and_still_lets_newer_ones_go(
    tmp_path: Path,
) -> None:
    """删不掉的过期文件不进超量闸重试：``failures`` 按路径去重，字节照它的实际占用算。"""
    stuck = spill_file(tmp_path, "wing_truncated_stuck.txt", age_days=30, size=100)
    fresh = spill_file(tmp_path, "wing_truncated_fresh.txt", age_days=1, size=100)
    tmp_dir = spill_dir(tmp_path)
    tmp_dir.chmod(0o500)
    try:
        result = sweep_spills(tmp_path, max_bytes=150)
    finally:
        tmp_dir.chmod(0o700)

    assert stuck.is_file() and fresh.is_file()  # 两个都删不掉，但都只记一次
    assert (result.failures, result.kept_bytes) == (2, 200)


@pytest.mark.skipif(ROOT, reason="root bypasses directory permission bits")
def test_unreadable_tmp_dir_is_reported_not_swallowed(
    tmp_path: Path, wing_warnings: list[str]
) -> None:
    """目录不可读 → ``failures=1`` + warning：每 6 小时重试却毫无信号就是死路。"""
    spill_file(tmp_path, "wing_truncated_a.txt", age_days=30)
    tmp_dir = spill_dir(tmp_path)
    tmp_dir.chmod(0o000)
    try:
        result = sweep_spills(tmp_path)
    finally:
        tmp_dir.chmod(0o700)

    assert result == SweepResult(failures=1)
    assert any("cannot list the directory" in message for message in wing_warnings)


@pytest.mark.skipif(ROOT, reason="root bypasses directory permission bits")
def test_unstattable_spills_are_counted_as_failures(tmp_path: Path) -> None:
    """列得出名字但 stat 不了（目录没有 search 位）→ 记 ``failures``，不拖垮整轮。"""
    path = spill_file(tmp_path, "wing_truncated_locked.txt", age_days=30)
    tmp_dir = spill_dir(tmp_path)
    tmp_dir.chmod(0o400)  # 只有读权限：readdir 能给名字，lstat 一律 EACCES
    try:
        result = sweep_spills(tmp_path)
    finally:
        tmp_dir.chmod(0o700)

    assert path.is_file()
    assert result == SweepResult(failures=1)


def test_concurrently_removed_spills_count_as_success(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """两个进程并发扫：对方先删掉的那个算成功（``FileNotFoundError`` 不是失败）。"""
    spill_file(tmp_path, "wing_truncated_gone.txt", age_days=30, size=40)

    def _already_gone(self: Path, *, missing_ok: bool = False) -> None:
        raise FileNotFoundError(f"{self} (missing_ok={missing_ok})")

    monkeypatch.setattr(Path, "unlink", _already_gone)

    result = sweep_spills(tmp_path)

    assert result == SweepResult(
        scanned=1, expired=1, removed_bytes=40, kept_bytes=0, failures=0
    )


def test_concurrent_sweeps_converge_without_errors(tmp_path: Path) -> None:
    """多个 sweep 同时跑同一目录：零异常，终态满足策略（过期清空、窗内保量）。"""
    expired = [
        spill_file(tmp_path, f"wing_truncated_old_{i}.txt", age_days=30, size=100)
        for i in range(10)
    ]
    fresh = [
        spill_file(tmp_path, f"wing_truncated_new_{i}.txt", age_days=1, size=100)
        for i in range(10)
    ]
    errors: list[BaseException] = []

    def _sweep() -> None:
        try:
            sweep_spills(tmp_path, max_bytes=500)
        except BaseException as exc:  # noqa: BLE001 — 线程里的异常要带回主线程
            errors.append(exc)

    threads = [threading.Thread(target=_sweep) for _ in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()

    assert errors == []
    assert [path.is_file() for path in expired] == [False] * 10
    remaining = [path for path in fresh if path.is_file()]
    assert remaining, "窗内的文件被连环清空了"
    assert sum(path.stat().st_size for path in remaining) <= 500


# ── 保留策略是常量（不是配置项） ──────────────────────────────


def test_policy_constants_match_the_log_retention_precedent() -> None:
    """保留期与日志同一个数字；上限是 256 MiB；周期是 6 小时（都是常量，不是配置项）。"""
    from wing.background.spill_retention import SPILL_SWEEP_INTERVAL_SECONDS
    from wing.common.logger import RETENTION_DAYS as LOG_RETENTION_DAYS

    assert RETENTION_DAYS == LOG_RETENTION_DAYS == 7
    assert MAX_BYTES == 256 * 1024 * 1024
    assert SPILL_SWEEP_INTERVAL_SECONDS == 6 * 3600.0


# ── 清扫任务的接线 ────────────────────────────────────────────


@pytest.mark.asyncio
async def test_sweep_job_runs_the_sweep_off_the_event_loop(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """``spill-retention`` 的回调真跑一轮清理，且文件 I/O 在线程里（目标目录现取）。"""
    from wing.background import spill_retention
    from wing.config import get_wing_home

    monkeypatch.setenv("WING_HOME", str(tmp_path))
    expired = spill_file(get_wing_home(), "wing_truncated_old.txt", age_days=10.0)
    fresh = spill_file(get_wing_home(), "wing_truncated_new.txt", age_days=1.0)

    threads: list[threading.Thread] = []
    real_sweep = spill_retention.sweep_spills

    def _recorded_sweep(wing_home: Path) -> SweepResult:
        threads.append(threading.current_thread())
        return real_sweep(wing_home)

    monkeypatch.setattr(spill_retention, "sweep_spills", _recorded_sweep)

    await spill_retention_job().callback()

    assert not expired.exists()
    assert fresh.is_file()
    assert len(threads) == 1
    assert threads[0] is not threading.current_thread()


@pytest.mark.asyncio
@pytest.mark.skipif(ROOT, reason="root bypasses directory permission bits")
async def test_sweep_job_flags_partial_failures(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """有路径删不掉 → 回调抛错：调度器记 ``failures_total`` 且不刷新 ``last_success``。"""
    from wing.config import get_wing_home

    monkeypatch.setenv("WING_HOME", str(tmp_path))
    stuck = spill_file(get_wing_home(), "wing_truncated_stuck.txt", age_days=30)
    tmp_dir = spill_dir(get_wing_home())
    tmp_dir.chmod(0o500)  # 读 + 进入：列得出、stat 得到，删不掉
    try:
        with pytest.raises(SpillSweepIncomplete):
            await spill_retention_job().callback()
    finally:
        tmp_dir.chmod(0o700)

    assert stuck.is_file()


# ── 接线：真网关的 job ────────────────────────────────────────


def test_gateway_registers_spill_job_and_sweeps_on_the_first_tick(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """真 ``GatewayServer`` + 真 lifespan：第一个 tick 就把过期文件扫掉。

    断言的是**磁盘上的结果**（过期文件在 deadline 内消失、窗内的仍在），不是「某个
    函数被调用过」——没有这个 job，``$WING_HOME/core/tmp`` 不会被任何代码碰过。
    """
    from fastapi.testclient import TestClient

    from wing.config import reset_config
    from wing.gateway.server import GatewayServer

    monkeypatch.setenv("WING_HOME", str(tmp_path))
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    reset_config()
    config_path = tmp_path / "core" / "config.yaml"
    config_path.parent.mkdir(parents=True, exist_ok=True)
    config_path.write_text(VALID_YAML, encoding="utf-8")

    # `WING_HOME` = tmp_path ⇒ `get_wing_home()` = tmp_path/core ⇒ 溢写目录是 core/tmp。
    core_home = tmp_path / "core"
    expired = spill_file(core_home, "wing_truncated_old.txt", age_days=10, size=64)
    fresh = spill_file(core_home, "wing_truncated_new.txt", age_days=1, size=32)

    server = GatewayServer()
    with TestClient(server._app):
        assert "spill-retention" in server._background.jobs
        deadline = time.monotonic() + 10.0
        while expired.exists() and time.monotonic() < deadline:
            time.sleep(0.05)

    assert not expired.exists(), (
        "过期的溢写文件没有被清理：后台 job spill-retention 没跑起来"
    )
    assert fresh.is_file() and fresh.read_bytes() == b"x" * 32
