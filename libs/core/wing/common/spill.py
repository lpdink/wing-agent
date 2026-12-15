"""tool result 溢写文件的落盘与保留期（**唯一实现**）。

截断超限的 tool result 要留一份可回读的落盘文件——上下文里那句
``full result saved to: <path>. Use Read tool to view it.`` 就是它必须持久化的理由。
于是「落到哪 / 叫什么 / 留多久」只能有一份口径：此前两个写入点（``agent/tool_executor``
与 ``libs/wing_hooks`` 的 ``truncate_tool_result``）各写各的落盘，而**谁都没写留多久**，
``$WING_HOME/tmp`` 因此从有到无界地涨（12 周 2188 个文件 / 325 MB）。

契约：

- **名字只有这一处定义**（:data:`SPILL_PREFIX` + :data:`SPILL_SUFFIX`）。将来若有第三个
  溢写点，必须复用 :func:`write_spill`——不认这个名字的文件不会被 :func:`sweep_spills`
  收走；
- **只删自己的**：``tmp`` 目录不是本模块独占的（测试、probe、别处都往里放东西），
  判据是「自己的前缀 + 自己的后缀 + ``S_ISREG``」——子目录、符号链接、别人的文件一个
  都不碰；
- **年龄优先、总量兜底**：mtime 早于 :data:`RETENTION_DAYS` 天的先删（与
  ``wing.common.logger.RETENTION_DAYS`` 同一条口径），余下仍超 :data:`MAX_BYTES` 时
  最老的先删；
- **清理从不抛**：删除失败只记 ``failures``（后台清理不能因为它自己出错把网关拖垮），
  ``FileNotFoundError`` 视为成功（两个进程并发扫时对方先删了）；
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

#: 溢写文件名（前缀 + 随机段 + 后缀）。只有这一处定义。
SPILL_PREFIX = "wing_truncated_"
SPILL_SUFFIX = ".txt"

#: 保留期（天）：与 ``wing.common.logger.RETENTION_DAYS`` 同一条口径。
RETENTION_DAYS = 7

#: 目录总量硬上限（字节）：年龄闸之后的兜底。
MAX_BYTES = 256 * 1024 * 1024

_SECONDS_PER_DAY = 86400.0


@dataclass(frozen=True)
class SweepResult:
    """一轮 sweep 的计数（日志汇总行与断言都读它，不另算第二份）。"""

    #: 认到的溢写文件数（前缀 + 后缀 + 普通文件）。
    scanned: int = 0
    #: 因超过保留期被删的文件数。
    expired: int = 0
    #: 因总量超上限被逐出（最老的先删）的文件数。
    evicted: int = 0
    #: 删掉的字节总数。
    removed_bytes: int = 0
    #: sweep 之后目录里还剩的溢写文件字节数。
    kept_bytes: int = 0
    #: 没能删掉（非 ``FileNotFoundError`` 的 ``OSError``）的路径数。
    failures: int = 0

    @property
    def removed(self) -> int:
        """删掉的文件数（过期 + 超上限逐出）。"""
        return self.expired + self.evicted


def write_spill(text: str, tmp_dir: Path) -> Path:
    """把完整结果落盘成一个溢写文件，返回它的路径。

    落地语义只有这一份：0600（``NamedTemporaryFile`` 的权限位——装的是工具原始输出，
    只本人可读）、``delete=False``（上下文里的路径提示要能回读到）、目录不存在就建
    （调用方因此不必各自 ``mkdir``）。

    Raises:
        OSError: 目录建不出来 / 写不进去。调用方负责降级成「could not be saved」提示。
    """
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


def _remove(path: Path) -> None:
    """删一个溢写文件（单独一层：异常分类与打点都在 :func:`_try_remove`）。"""
    path.unlink()


def _try_remove(path: Path) -> bool:
    """``True`` = 已经不在盘上了（删成功，或对方先删了）；``False`` = 删不掉。"""
    try:
        _remove(path)
    except FileNotFoundError:
        return True
    except OSError:
        return False
    return True


def sweep_spills(
    tmp_dir: Path,
    *,
    retention_days: float = RETENTION_DAYS,
    max_bytes: int = MAX_BYTES,
    now: float | None = None,
) -> SweepResult:
    """按保留策略清一遍 ``tmp_dir`` 里的溢写文件。

    ① mtime 早于 ``retention_days`` 天 → 删；② 剩下的总量还超 ``max_bytes`` → 最老的
    先删到回上限（先写的先没人用）；③ 只认自己的前缀 + 后缀 + 普通文件；④ ``tmp_dir``
    不存在 / 不可读 → noop，删不掉 → 只记 ``failures``。**任何 OSError 都不抛出**。

    Args:
        tmp_dir: 溢写文件所在目录（``$WING_HOME/tmp``）。不必存在。
        retention_days: 保留期（天）；``<= 0`` 表示只看总量上限。
        max_bytes: 目录里溢写文件的字节上限。
        now: 判定「过期」的基准时刻（epoch 秒）。缺省取当前时钟——给定时可做确定性
            断言，不必拿真时钟等 7 天。
    """
    cutoff = (time.time() if now is None else now) - retention_days * _SECONDS_PER_DAY
    scanned = failures = expired = evicted = removed_bytes = 0
    candidates: list[tuple[float, int, Path]] = []

    try:
        with os.scandir(tmp_dir) as entries:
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
    except OSError:
        return SweepResult(failures=failures)  # 目录不存在 / 不是目录 / 不可读：noop

    candidates.sort(key=lambda item: item[0])  # 最老的在前
    kept: list[tuple[float, int, Path]] = []
    for mtime, size, path in candidates:
        if mtime < cutoff:
            if _try_remove(path):
                expired += 1
                removed_bytes += size
                continue
            failures += 1
        kept.append((mtime, size, path))

    kept_bytes = sum(size for _, size, _ in kept)
    if kept_bytes > max_bytes:
        for _, size, path in kept:
            if kept_bytes <= max_bytes:
                break
            if not _try_remove(path):
                failures += 1
                continue  # 删不掉：它仍占着字节，后面的继续让位
            evicted += 1
            removed_bytes += size
            kept_bytes -= size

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
            f"spill file(s) (expired={expired}, over_cap={evicted}), "
            f"{removed_bytes} bytes freed, {kept_bytes} bytes kept"
        )
    if failures:
        log.warning(f"spill retention {tmp_dir}: {failures} path(s) could not be swept")
    return result
