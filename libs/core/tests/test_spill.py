"""溢写文件（``$WING_HOME/tmp/wing_truncated_*.txt``）的落盘与保留期。

两个写入点（``agent/tool_executor`` 与 ``wing_hooks/truncate_tool_result``）共用
``wing/common/spill.py`` 的同一份落盘；保留策略此前**不存在**——那个目录没有任何一条
删除路径，12 周攒到 2188 个文件 / 325 MB。

这里守的边界：

- **只删自己的**：前缀 + 后缀 + ``S_ISREG``（外人文件、别的后缀、子目录、符号链接全不动）；
- **年龄优先、总量兜底**：过期先删；余下仍超上限时最老的先删到回上限；
- **清理从不抛**：删不掉只记 ``failures``；并发消失算成功；目录不存在 / 不是目录是 noop；
- **落地语义**：0600、内容往返、目录自动建、名字由 ``SPILL_PREFIX`` / ``SPILL_SUFFIX`` 决定；
- **接线**：真 ``GatewayServer`` 注册了 ``spill-retention`` job 且第一个 tick 就扫掉过期文件
  ——没有这个 job，这个目录永远不会被任何代码碰过。
"""

from __future__ import annotations

import os
import stat
import time
from pathlib import Path
from unittest.mock import patch

import pytest

from wing.common import spill
from wing.common.spill import (
    MAX_BYTES,
    RETENTION_DAYS,
    SPILL_PREFIX,
    SPILL_SUFFIX,
    SweepResult,
    sweep_spills,
    write_spill,
)

#: 一天（秒）：年龄断言一律用它换算，不写裸数字。
DAY = 86400.0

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


def _spill_file(
    tmp_dir: Path, name: str, *, age_days: float = 0.0, size: int = 10
) -> Path:
    """在 ``tmp_dir`` 里造一个溢写文件，mtime 拨到 ``age_days`` 天前。"""
    tmp_dir.mkdir(parents=True, exist_ok=True)
    path = tmp_dir / name
    path.write_bytes(b"x" * size)
    stamp = time.time() - age_days * DAY
    os.utime(path, (stamp, stamp))
    return path


# ── 年龄：过期的删、窗内的留 ──────────────────────────────────


def test_sweep_removes_only_expired_spills(tmp_path: Path) -> None:
    """mtime 超过保留期的删掉；窗内的原样留着（字节不变）。"""
    tmp_dir = tmp_path / "tmp"
    expired = _spill_file(tmp_dir, "wing_truncated_old.txt", age_days=8, size=100)
    fresh = _spill_file(tmp_dir, "wing_truncated_new.txt", age_days=1, size=30)

    result = sweep_spills(tmp_dir)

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
    tmp_dir = tmp_path / "tmp"
    now = time.time()
    stale = _spill_file(tmp_dir, "wing_truncated_stale.txt", age_days=7.01)
    just_fresh = _spill_file(tmp_dir, "wing_truncated_fresh.txt", age_days=6.99)

    result = sweep_spills(tmp_dir, retention_days=RETENTION_DAYS, now=now)

    assert not stale.exists()
    assert just_fresh.is_file()
    assert (result.expired, result.kept_bytes > 0) == (1, True)


# ── 只删自己的：前缀 / 后缀 / 普通文件 ────────────────────────


def test_sweep_ignores_foreign_files_in_the_shared_tmp_dir(tmp_path: Path) -> None:
    """``tmp`` 目录不是本模块独占的：别人的名字一个都不碰。"""
    tmp_dir = tmp_path / "tmp"
    others = [
        _spill_file(tmp_dir, "notes.txt", age_days=30),
        _spill_file(tmp_dir, "wing_truncated_but.json", age_days=30),
        _spill_file(tmp_dir, "prefix_wing_truncated_x.txt", age_days=30),
    ]
    own = _spill_file(tmp_dir, "wing_truncated_own.txt", age_days=30)

    result = sweep_spills(tmp_dir)

    assert [path.is_file() for path in others] == [True, True, True]
    assert not own.exists()
    assert result == SweepResult(
        scanned=1, expired=1, removed_bytes=10, failures=0, kept_bytes=0
    )


def test_sweep_ignores_directories_and_symlinks(tmp_path: Path) -> None:
    """同名子目录与符号链接都不是溢写文件（不递归、不跟链接、不删）。"""
    tmp_dir = tmp_path / "tmp"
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

    result = sweep_spills(tmp_dir)

    assert subdir.is_dir() and (subdir / "wing_truncated_inner.txt").is_file()
    assert link.is_symlink() and target.is_file()
    assert result == SweepResult()


# ── 总量上限：最老的先删 ──────────────────────────────────────


def test_sweep_evicts_oldest_spills_until_under_the_cap(tmp_path: Path) -> None:
    """年龄闸全放行时，超上限的部分按「最老的先删」逐出。"""
    tmp_dir = tmp_path / "tmp"
    paths = [
        _spill_file(tmp_dir, f"wing_truncated_{age}.txt", age_days=age, size=100)
        for age in (4, 3, 2, 1)
    ]

    result = sweep_spills(tmp_dir, max_bytes=250)

    assert [path.exists() for path in paths] == [False, False, True, True]
    assert result == SweepResult(
        scanned=4,
        expired=0,
        evicted=2,
        removed_bytes=200,
        kept_bytes=200,
        failures=0,
    )


def test_sweep_leaves_the_dir_alone_when_exactly_at_the_cap(tmp_path: Path) -> None:
    """上限是「不超」，不是「小于」：恰好等于上限时一个都不删。"""
    tmp_dir = tmp_path / "tmp"
    paths = [
        _spill_file(tmp_dir, f"wing_truncated_{age}.txt", age_days=age, size=100)
        for age in (2, 1)
    ]

    result = sweep_spills(tmp_dir, max_bytes=200)

    assert all(path.is_file() for path in paths)
    assert result.removed == 0 and result.kept_bytes == 200


def test_expired_bytes_are_freed_before_the_cap_is_measured(tmp_path: Path) -> None:
    """两个闸是先后关系：过期那批删掉之后，余下的才拿去和上限比。"""
    tmp_dir = tmp_path / "tmp"
    old = _spill_file(tmp_dir, "wing_truncated_old.txt", age_days=30, size=500)
    fresh = _spill_file(tmp_dir, "wing_truncated_fresh.txt", age_days=1, size=100)

    result = sweep_spills(tmp_dir, max_bytes=100)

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


# ── 清理从不抛 ────────────────────────────────────────────────


def test_sweep_missing_dir_is_a_noop(tmp_path: Path) -> None:
    """目录不存在（还没写过溢写文件 / 被别处清掉）→ 空结果，不抛。"""
    assert sweep_spills(tmp_path / "no-such-tmp") == SweepResult()


def test_sweep_on_a_path_that_is_not_a_directory_is_a_noop(tmp_path: Path) -> None:
    """``tmp`` 被一个普通文件占住（落盘会失败）→ 同样只是 noop。"""
    occupied = tmp_path / "tmp"
    occupied.write_text("not a directory", encoding="utf-8")

    assert sweep_spills(occupied) == SweepResult()
    assert occupied.is_file()


def test_unremovable_spills_are_counted_not_raised(tmp_path: Path) -> None:
    """删不掉 → 记 ``failures``（后台 job 不能因为自己出错把网关拖垮）。"""
    tmp_dir = tmp_path / "tmp"
    stuck = _spill_file(tmp_dir, "wing_truncated_stuck.txt", age_days=30, size=100)

    def _denied(path: Path) -> None:
        raise PermissionError("read-only file system")

    with patch.object(spill, "_remove", _denied):
        result = sweep_spills(tmp_dir)

    assert stuck.is_file()
    assert (result.expired, result.failures, result.kept_bytes) == (0, 1, 100)


def test_unlisted_spills_are_counted_as_failures(tmp_path: Path) -> None:
    """扫到了但 ``stat`` 不过（权限等）→ 记 ``failures``，不拖垮整轮。"""

    class _BrokenEntry:
        name = "wing_truncated_broken.txt"
        path = str(tmp_path / "wing_truncated_broken.txt")

        def stat(self, *, follow_symlinks: bool = True) -> os.stat_result:
            raise PermissionError(f"denied (follow_symlinks={follow_symlinks})")

    class _Scan:
        def __enter__(self) -> list[_BrokenEntry]:
            return [_BrokenEntry()]

        def __exit__(self, *exc: object) -> bool:
            return False

    with patch.object(spill.os, "scandir", lambda _dir: _Scan()):
        result = sweep_spills(tmp_path)

    assert result == SweepResult(failures=1)


def test_concurrently_removed_spills_count_as_success(tmp_path: Path) -> None:
    """两个进程并发扫：对方先删掉的那个算成功（``FileNotFoundError`` 不是失败）。"""
    tmp_dir = tmp_path / "tmp"
    _spill_file(tmp_dir, "wing_truncated_gone.txt", age_days=30, size=40)

    def _already_gone(path: Path) -> None:
        raise FileNotFoundError(path)

    with patch.object(spill, "_remove", _already_gone):
        result = sweep_spills(tmp_dir)

    assert result == SweepResult(
        scanned=1, expired=1, removed_bytes=40, kept_bytes=0, failures=0
    )


# ── 保留策略是常量（不是配置项） ──────────────────────────────


def test_policy_constants_match_the_log_retention_precedent() -> None:
    """保留期与日志同口径；上限是 256 MiB；名字只有这一处定义。"""
    from wing.common.logger import RETENTION_DAYS as LOG_RETENTION_DAYS

    assert RETENTION_DAYS == LOG_RETENTION_DAYS == 7
    assert MAX_BYTES == 256 * 1024 * 1024
    assert (SPILL_PREFIX, SPILL_SUFFIX) == ("wing_truncated_", ".txt")


def test_sweep_interval_is_six_hours() -> None:
    """后台 job 的周期（常量；首轮 `initial_delay_seconds=0` 由装配处给）。"""
    from wing.gateway.server import SPILL_SWEEP_INTERVAL_SECONDS

    assert SPILL_SWEEP_INTERVAL_SECONDS == 6 * 3600.0


# ── 落盘：唯一语义 ────────────────────────────────────────────


def test_write_spill_round_trips_with_private_permissions(tmp_path: Path) -> None:
    """落盘：名字由前缀 / 后缀决定、内容逐字往返、权限 0600（只本人可读）。"""
    tmp_dir = tmp_path / "tmp"

    path = write_spill("hello 溢写", tmp_dir)

    assert path.parent == tmp_dir
    assert path.name.startswith(SPILL_PREFIX) and path.name.endswith(SPILL_SUFFIX)
    assert path.read_text(encoding="utf-8") == "hello 溢写"
    assert stat.S_IMODE(path.stat().st_mode) == 0o600


def test_write_spill_creates_the_missing_tmp_dir(tmp_path: Path) -> None:
    """目录不存在就建——两个调用点因此不必各自 ``mkdir``。"""
    tmp_dir = tmp_path / "core" / "tmp"

    path = write_spill("x", tmp_dir)

    assert path.parent == tmp_dir and path.is_file()


def test_write_spill_raises_when_the_tmp_dir_is_occupied(tmp_path: Path) -> None:
    """落盘失败照常抛 ``OSError``（调用点据此降级成「could not be saved」）。"""
    occupied = tmp_path / "tmp"
    occupied.write_text("not a directory", encoding="utf-8")

    with pytest.raises(OSError):
        write_spill("x", occupied)


# ── 接线：真网关的 job ────────────────────────────────────────


def test_gateway_registers_spill_job_and_sweeps_on_the_first_tick(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """真 ``GatewayServer`` + 真 lifespan：第一个 tick 就把过期文件扫掉。

    断言的是**磁盘上的结果**（过期文件在 deadline 内消失、窗内的仍在），不是「某个
    函数被调用过」——没有这个 job，``$WING_HOME/tmp`` 不会被任何代码碰过。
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

    tmp_dir = tmp_path / "core" / "tmp"
    expired = _spill_file(tmp_dir, "wing_truncated_old.txt", age_days=10, size=64)
    fresh = _spill_file(tmp_dir, "wing_truncated_new.txt", age_days=1, size=32)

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
