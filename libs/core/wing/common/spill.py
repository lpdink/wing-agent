"""tool result 溢写文件的落盘与保留期（**唯一实现**）。

截断超限的 tool result 要留一份可回读的落盘文件——上下文里那句
``full result saved to: <path>. Use Read tool to view it.`` 就是它必须持久化的理由。
于是「落到哪 / 叫什么 / 留多久」只能有一份口径：此前两个写入点（``agent/tool_executor``
与 ``libs/wing_hooks`` 的 ``truncate_tool_result``）各写各的落盘，而**谁都没写留多久**，
``$WING_HOME/core/tmp`` 因此从有到无界地涨（12 周攒到 2188 个文件 / 325 MB）。

契约：

- **目录与名字只有这一处定义**（:func:`spill_dir` + :data:`SPILL_PREFIX` /
  :data:`SPILL_SUFFIX`）。调用方只交出 ``get_wing_home()``；将来若有第三个溢写点，必须
  复用 :func:`write_spill`——不认这个名字的文件不会被 :func:`sweep_spills` 收走；
- **只删自己的**：``tmp`` 目录不是本模块独占的（测试、probe、别处都往里放东西），
  判据是「自己的前缀 + 自己的后缀 + ``S_ISREG``」——子目录、符号链接、别人的文件一个
  都不碰（``tmp`` 本身若是符号链接会跟进去，那是用户自己的选择）；
- **年龄优先、总量兜底，且上限是硬限**：mtime 早于 :data:`RETENTION_DAYS` 天的先删（与
  ``wing.common.logger.RETENTION_DAYS`` 同一个数字），余下仍超 :data:`MAX_BYTES` 时
  最老的先删。**上限赢过年龄**——被撑爆时删的是「最老的」，它可能只有几小时龄，所以
  **「7 天」是常态保留期而不是承诺**（有界性是这条策略的首要目标：宁可让一次 `Read`
  404，也不让目录无界增长）。删不掉的路径仍占字节，上限照样要回，所以此时还会继续让位
  直到回上限或没有可删的文件；
- **清理从不抛**：删除失败只记 ``failures`` 并留一条 warning（后台清理不能因为它自己
  出错把网关拖垮，也不能失败得无声无息），``FileNotFoundError`` 视为成功（两个进程
  并发扫时对方先删了）；
- **常量、不是配置项**：与 ``wing.common.logger.RETENTION_DAYS``、cache ledger 的
  ``MAX_CALLS`` 同一个先例——只观察不干预的保留策略不开配置面。要调参就改这里。
"""

from __future__ import annotations

import os
import stat
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

from wing.common.logger import log

#: 溢写文件所在子目录（相对 ``wing_home`` = ``get_wing_home()`` 的返回值）。
SPILL_SUBDIR = "tmp"

#: 溢写文件名（前缀 + 随机段 + 后缀）。只有这一处定义。
SPILL_PREFIX = "wing_truncated_"
SPILL_SUFFIX = ".txt"

#: 保留期（天）：与 ``wing.common.logger.RETENTION_DAYS`` 同一个数字。
RETENTION_DAYS = 7

#: 溢写文件总量上限（字节）：年龄闸之后的硬限。只统计本模块自己的溢写文件——外人文件、
#: 子目录、别的后缀一律不计入，所以它是「溢写文件有界」而不是「整个 tmp 目录有界」。
MAX_BYTES = 256 * 1024 * 1024

_SECONDS_PER_DAY = 86400.0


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


def spill_dir(wing_home: Path) -> Path:
    """溢写文件目录：``<wing_home>/tmp``。

    ``wing_home`` 是 ``get_wing_home()`` 的返回值（默认 ``~/.wing/core``），因此落点是
    ``$WING_HOME/core/tmp``。写入方与清理方都从这里取，不各自拼字面量。
    """
    return wing_home / SPILL_SUBDIR


def write_spill(text: str, wing_home: Path) -> Path:
    """把完整结果落盘成一个溢写文件，返回它的路径。

    落地语义只有这一份：0600（``NamedTemporaryFile`` 的权限位——装的是工具原始输出，
    只本人可读）、``delete=False``（上下文里的路径提示要能回读到）、目录不存在就建
    （调用方因此不必各自 ``mkdir``）。

    Raises:
        OSError: 目录建不出来 / 写不进去。调用方负责降级成「could not be saved」提示。
    """
    tmp_dir = spill_dir(wing_home)
    tmp_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(
        mode="w",
        suffix=SPILL_SUFFIX,
        prefix=SPILL_PREFIX,
        dir=str(tmp_dir),
        delete=False,
        encoding="utf-8",
    ) as f:
        f.write(text)
        return Path(f.name)


def _is_spill_name(name: str) -> bool:
    """文件名是不是本模块的溢写文件（只看名字，不看内容 / 类型）。"""
    return name.startswith(SPILL_PREFIX) and name.endswith(SPILL_SUFFIX)


def _try_remove(path: Path) -> bool:
    """``True`` = 已经不在盘上了（删成功，或对方先删了）；``False`` = 删不掉。"""
    try:
        path.unlink()
    except FileNotFoundError:
        return True
    except OSError:
        return False
    return True


def sweep_spills(
    wing_home: Path,
    *,
    retention_days: float = RETENTION_DAYS,
    max_bytes: int = MAX_BYTES,
    now: float | None = None,
) -> SweepResult:
    """按保留策略清一遍 :func:`spill_dir` 里的溢写文件。

    ① mtime 早于 ``retention_days`` 天 → 删；② 剩下的总量还超 ``max_bytes`` → 最老的
    先删到回上限（先写的先没人用）；③ 只认自己的前缀 + 后缀 + 普通文件；④ 目录不存在 /
    不是目录 → noop，删不掉读不出 → 记 ``failures`` + warning。**任何 OSError 都不抛出**。

    **上限赢过年龄**：② 不看被删文件的年龄，所以被撑爆时它会把只有几小时龄的溢写文件
    也删掉（「7 天」是常态保留期，不是承诺）；删不掉的路径仍占字节，于是 ② 会继续让位
    直到回上限或没有可删的文件。

    Args:
        wing_home: ``get_wing_home()`` 的返回值；清理的是它下面的 :func:`spill_dir`。
        retention_days: 保留期（天）；``<= 0`` 关闭年龄闸，只看总量上限。
        max_bytes: 目录里溢写文件的字节上限（只算本模块自己的溢写文件）。
        now: 判定「过期」的基准时刻（epoch 秒）。缺省取当前时钟——给定时可做确定性
            断言，不必拿真时钟等 7 天。
    """
    tmp_dir = spill_dir(wing_home)
    cutoff = (
        None
        if retention_days <= 0
        else (time.time() if now is None else now) - retention_days * _SECONDS_PER_DAY
    )
    scanned = failures = expired = evicted = removed_bytes = 0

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
        except OSError:
            failures += 1
            continue
        if not stat.S_ISREG(st.st_mode):
            continue  # 子目录 / 符号链接 / 设备：不是溢写文件
        scanned += 1
        candidates.append((st.st_mtime, st.st_size, Path(entry.path)))

    candidates.sort(key=lambda item: item[0])  # 最老的在前
    kept: list[tuple[float, int, Path]] = []
    failed: set[Path] = set()
    for mtime, size, path in candidates:
        if cutoff is not None and mtime < cutoff:
            if _try_remove(path):
                expired += 1
                removed_bytes += size
                continue
            failed.add(path)
        kept.append((mtime, size, path))

    kept_bytes = sum(size for _, size, _ in kept)
    if kept_bytes > max_bytes:
        for _, size, path in kept:
            if kept_bytes <= max_bytes:
                break
            if path in failed:
                continue  # 上面已经试过并记过失败，不重试也不重记
            if not _try_remove(path):
                failed.add(path)
                continue  # 删不掉：它仍占着字节，后面的继续让位
            evicted += 1
            removed_bytes += size
            kept_bytes -= size

    failures += len(failed)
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
        log.warning(f"spill retention {tmp_dir}: {failures} path(s) could not be swept")
    return result
