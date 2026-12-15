"""溢写文件的保留策略（**唯一实现**）与它的后台清扫任务。

「落到哪 / 叫什么 / 怎么写」是 ``wing.spill`` 的落盘契约（写入侧只依赖它）；这里只管
「留多久 / 怎么清」。在此之前 ``$WING_HOME/core/tmp`` 没有任何一条删除路径——溢写文件
只增不减。本模块补上那条路径，并把它声明成一个周期后台任务（名字 ``spill-retention``，
见 :func:`spill_retention_job`）。

契约：

- **只删自己的**：``tmp`` 目录不是本模块独占的（测试、probe、别处都往里放东西），
  判据是「``wing.spill`` 的前缀 + 后缀 + ``S_ISREG``」——子目录、符号链接、别人的文件一个
  都不碰（``tmp`` 本身若是符号链接会跟进去，那是用户自己的选择）；
- **年龄优先、总量兜底，且上限是硬限**：mtime 早于 :data:`RETENTION_DAYS` 天的先删（与
  ``wing.common.logger.RETENTION_DAYS`` 同一个数字），余下仍超 :data:`MAX_BYTES` 时
  最老的先删。**上限赢过年龄**——被撑爆时删的是「最老的」，它可能只有几小时龄，所以
  **「7 天」是常态保留期而不是承诺**（有界性是这条策略的首要目标：宁可让一次 `Read`
  404，也不让目录无界增长）。删不掉的路径仍占字节，上限照样要回，所以此时还会继续让位
  直到回上限或没有可删的文件；
- **清理从不抛**：删除失败只记 ``failures`` 并留一条 warning（带几条样例
  ``路径: errno``），``FileNotFoundError`` 视为成功（两个进程并发扫时对方先删了）；
- **部分失败在指标上看得见**：有路径删不掉时 job 回调抛
  :class:`SpillSweepIncomplete`，调度器把它记进
  ``wing_background_job_failures_total{job="spill-retention"}`` 并跳过 ``last_success``
  的刷新——持续故障不能只藏在日志里（见 :func:`_sweep`）；
- **常量、不是配置项**：与 ``wing.common.logger.RETENTION_DAYS``、cache ledger 的
  ``MAX_CALLS`` 同一个先例——只观察不干预的保留策略不开配置面。要调参就改这里；
- **周期也是常量**：每 6 小时一轮、首轮在启动后第一个 tick 立即跑（上一个进程留下的
  存量在那里被收掉），文件 I/O 在 ``to_thread`` 里做，不占事件循环。
"""

from __future__ import annotations

import asyncio
import os
import stat
import time
from dataclasses import dataclass
from pathlib import Path

from wing.background.job import PeriodicJob
from wing.common.logger import log
from wing.config import get_wing_home
from wing.spill import SPILL_PREFIX, SPILL_SUFFIX, spill_dir

#: 保留期（天）：与 ``wing.common.logger.RETENTION_DAYS`` 同一个数字。
RETENTION_DAYS = 7

#: 溢写文件总量上限（字节）：年龄闸之后的硬限。只统计本模块自己的溢写文件——外人文件、
#: 子目录、别的后缀一律不计入，所以它是「溢写文件有界」而不是「整个 tmp 目录有界」。
MAX_BYTES = 256 * 1024 * 1024

#: 巡检周期（秒）：每 6 小时一轮，两次之间最多再攒 6 小时的写入量。
SPILL_SWEEP_INTERVAL_SECONDS = 6 * 3600.0

#: job 名称（宿主里的身份；重装靠它 replace）。
JOB_NAME = "spill-retention"

_SECONDS_PER_DAY = 86400.0

#: warning 里最多列几条删不掉的路径（再多只是噪声）。
_PROBLEM_SAMPLES = 3


@dataclass(frozen=True)
class SweepResult:
    """一轮 sweep 的计数（日志汇总行与断言都读它，不另算第二份）。"""

    #: 认到的溢写文件数（前缀 + 后缀 + 普通文件）。
    scanned: int = 0
    #: 因超过保留期被删的文件数。
    expired: int = 0
    #: 因总量超上限被逐出（最老的先删）的文件数——上限赢过年龄，详见 :func:`sweep_spills`。
    evicted: int = 0
    #: 不再占盘的字节总数（本进程删掉的 + 并发方已经删掉的）。
    removed_bytes: int = 0
    #: sweep 之后目录里还剩的溢写文件字节数。
    kept_bytes: int = 0
    #: 没能删掉（非 ``FileNotFoundError`` 的 ``OSError``）的路径数（按路径去重）。
    failures: int = 0

    @property
    def removed(self) -> int:
        """删掉的文件数（过期 + 超上限逐出）。"""
        return self.expired + self.evicted


def _is_spill_name(name: str) -> bool:
    """文件名是不是溢写文件（只看名字，不看内容 / 类型）。"""
    return name.startswith(SPILL_PREFIX) and name.endswith(SPILL_SUFFIX)


def _try_remove(path: Path) -> OSError | None:
    """``None`` = 已经不在盘上了（删成功，或对方先删了）；否则是删不掉的原因。"""
    try:
        path.unlink()
    except FileNotFoundError:
        return None
    except OSError as exc:
        return exc
    return None


def sweep_spills(
    wing_home: Path,
    *,
    retention_days: float = RETENTION_DAYS,
    max_bytes: int = MAX_BYTES,
    now: float | None = None,
) -> SweepResult:
    """按保留策略清一遍 :func:`wing.spill.spill_dir` 里的溢写文件。

    ① mtime 早于 ``retention_days`` 天 → 删；② 剩下的总量还超 ``max_bytes`` → 按 mtime
    升序（= 落盘先后）删到回上限；③ 只认自己的前缀 + 后缀 + 普通文件；④ 目录不存在 /
    不是目录 → noop，删不掉 / 读不出 → 记 ``failures`` + warning。**任何 OSError 都不抛出**。

    **上限赢过年龄**：② 不看被删文件的年龄，所以被撑爆时它会把只有几小时龄的溢写文件
    也删掉（「7 天」是常态保留期，不是承诺）；删不掉的路径仍占字节，于是 ② 会继续让位
    直到回上限或没有可删的文件。

    Args:
        wing_home: ``get_wing_home()`` 的返回值；清理的是它下面的溢写目录。
        retention_days: 保留期（天）；``<= 0`` 关闭年龄闸，只看总量上限。
        max_bytes: 目录里溢写文件的字节上限（只算溢写文件）。
        now: 判定「过期」的基准时刻（epoch 秒）。缺省取当前时钟——给定时可做确定性
            断言，不必拿真时钟等 7 天。
    """
    tmp_dir = spill_dir(wing_home)
    cutoff = (
        None
        if retention_days <= 0
        else (time.time() if now is None else now) - retention_days * _SECONDS_PER_DAY
    )
    scanned = expired = evicted = removed_bytes = 0
    problems: list[str] = []  # 每个删不掉 / stat 不了的路径一条；条数就是 failures

    try:
        with os.scandir(tmp_dir) as listing:
            entries = list(listing)
    except (FileNotFoundError, NotADirectoryError):
        return SweepResult()  # 目录还没建 / 被一个普通文件占住：没有可清的东西
    except OSError as exc:
        # 不可读 / I/O 错：不能静默——每 6 小时重试一次而无信号就是死路。
        log.warning(f"spill retention {tmp_dir}: cannot list the directory: {exc}")
        return SweepResult(failures=1)

    candidates: list[tuple[float, int, Path]] = []
    for entry in entries:
        if not _is_spill_name(entry.name):
            continue
        try:
            st = entry.stat(follow_symlinks=False)
        except FileNotFoundError:
            continue  # 扫描期间消失：没删成也不算失败
        except OSError as exc:
            problems.append(f"{entry.path}: {exc}")
            continue
        if not stat.S_ISREG(st.st_mode):
            continue  # 子目录 / 符号链接 / 设备：不是溢写文件
        scanned += 1
        candidates.append((st.st_mtime, st.st_size, Path(entry.path)))

    candidates.sort(key=lambda item: item[0])  # 最老的在前
    kept: list[tuple[float, int, Path]] = []
    failed: dict[Path, OSError] = {}
    for mtime, size, path in candidates:
        if cutoff is not None and mtime < cutoff:
            exc = _try_remove(path)
            if exc is None:
                expired += 1
                removed_bytes += size
                continue
            failed[path] = exc
        kept.append((mtime, size, path))

    kept_bytes = sum(size for _, size, _ in kept)
    if kept_bytes > max_bytes:
        for _, size, path in kept:
            if kept_bytes <= max_bytes:
                break
            if path in failed:
                continue  # 上面已经试过并记过失败，不重试也不重记
            exc = _try_remove(path)
            if exc is not None:
                failed[path] = exc
                continue  # 删不掉：它仍占着字节，后面的继续让位
            evicted += 1
            removed_bytes += size
            kept_bytes -= size

    problems.extend(f"{path}: {exc}" for path, exc in failed.items())
    failures = len(problems)
    result = SweepResult(
        scanned=scanned,
        expired=expired,
        evicted=evicted,
        removed_bytes=removed_bytes,
        kept_bytes=kept_bytes,
        failures=failures,
    )
    if result.removed:
        log.info(
            f"spill retention {tmp_dir}: removed {result.removed} of {scanned} "
            f"spill file(s) (expired={expired}, evicted={evicted}), "
            f"{removed_bytes} bytes no longer on disk, {kept_bytes} bytes kept"
        )
    if failures:
        sample = "; ".join(problems[:_PROBLEM_SAMPLES])
        log.warning(
            f"spill retention {tmp_dir}: {failures} path(s) could not be swept: {sample}"
        )
    return result


class SpillSweepIncomplete(RuntimeError):
    """一轮清扫里有路径没能删掉（``SweepResult.failures > 0``）。

    由 :func:`_sweep` 抛给调度器——否则一轮又一轮的失败只剩日志里一行 warning，而
    ``/api/metrics`` 反而报健康。
    """


async def _sweep() -> None:
    """跑一轮清理（文件 I/O 在 ``to_thread`` 里，不占事件循环）。

    目标目录**每轮现取**（``get_wing_home()``）：与三个写入点同一个口径，不在装配期
    快照。``sweep_spills`` 自己吞掉所有 ``OSError``（只记计数与 warning），所以这个 job
    不会因为清理出错把后台循环拖垮；但有路径删不掉时这里要抛
    :class:`SpillSweepIncomplete`——调度器把它记进
    ``wing_background_job_failures_total{job="spill-retention"}`` 且不再刷新
    ``last_success``，持续故障因此留在指标上。
    """
    wing_home = get_wing_home()
    result = await asyncio.to_thread(sweep_spills, wing_home)
    if result.failures:
        raise SpillSweepIncomplete(
            f"spill retention {spill_dir(wing_home)}: "
            f"{result.failures} path(s) could not be swept"
        )


def spill_retention_job() -> PeriodicJob:
    """溢写文件保留期的周期任务（没有入参依赖：目标目录每轮取当前 ``get_wing_home()``）。

    首轮在启动后第一个 tick 跑（``initial_delay_seconds=0``，不阻塞启动）：上一个进程
    留下的存量在那里被收掉，此后每 6 小时一轮。没有它，``$WING_HOME/core/tmp`` 里的
    溢写文件就**永远不会被删**。
    """
    return PeriodicJob(
        name=JOB_NAME,
        interval_seconds=SPILL_SWEEP_INTERVAL_SECONDS,
        callback=_sweep,
        initial_delay_seconds=0,
    )
