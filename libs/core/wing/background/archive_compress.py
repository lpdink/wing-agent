"""archive-compress —— 归档区 ``history.jsonl`` 压缩。

``archive()`` 本身是纯 rename；把冷存储压小是这个 job 的事，入口是
``WingRuntime.compress_archived_sessions``（``to_thread`` 里跑 store 的压缩）。
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from wing.background.job import PeriodicJob

if TYPE_CHECKING:
    from wing.runtime import WingRuntime

#: job 名称（宿主里的身份；重装靠它 replace）。
JOB_NAME = "archive-compress"

#: 归档区历史压缩的周期与首轮延迟（秒）：每轮 ≤256 文件 / ≤256 MB（store 的
#: 预算），存量 1,397 个文件约 6 轮 ≈5–6 分钟收完；收完之后每轮只是每个归档
#: 目录的几次 stat（1,400 个目录约几毫秒，跑在 ``to_thread`` 里）。
COMPRESS_INTERVAL_SECONDS = 60.0
COMPRESS_STARTUP_DELAY_SECONDS = 30.0


def archive_compress_job(runtime: WingRuntime) -> PeriodicJob:
    """把归档区里仍是纯文本的 history 压成 ``.gz``（依赖：runtime）。

    每轮 ≤256 文件 / ≤256 MB（先到先停），首轮启动后 30 s、之后每 60 s 一轮；
    载荷 ``runtime.compress_archived_sessions`` 在 ``to_thread`` 里做文件 I/O，
    不占事件循环。

    不加配置开关：归档就是冷存储，压缩是它的默认形态（可逆、无损——读路径
    透明认两种形态，``unarchive`` 解压回原样）。
    """
    return PeriodicJob(
        name=JOB_NAME,
        interval_seconds=COMPRESS_INTERVAL_SECONDS,
        callback=runtime.compress_archived_sessions,
        initial_delay_seconds=COMPRESS_STARTUP_DELAY_SECONDS,
    )
