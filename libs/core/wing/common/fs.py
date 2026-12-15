"""
wing/common/fs.py — 文件系统原子写工具。

统一的 tmp + fsync + rename 原子写语义，供所有需要落盘的模块复用。
"""

from __future__ import annotations

import errno
import json
import os
import stat
import threading
from collections.abc import Callable
from pathlib import Path
from typing import Any

from wing.common.logger import log


def _tmp_path(path: Path) -> Path:
    """落盘临时文件名：pid + 线程 id 双层唯一。

    tmp 名一旦只按 pid 唯一，同进程多线程并发写同一路径就会撞名：两个线程
    打开同一个 tmp，先到者 os.replace 把它改名走，后到者 os.replace 找不到
    源文件抛 FileNotFoundError。存活的
    线程 id 互不相同，且本模块是同步函数（同线程内不存在交错），故 pid +
    tid 组合足以覆盖进程内并发；跨进程由 pid 区分。

    tmp 的**创建权限**按目标分档（见 `_write_atomically`）：覆盖既有文件时
    先按 0600 建（内容刚落盘、chmod 之前不放开给其他用户），最终落到目标的
    权限位；新建按 0666 建，受 umask 影响——与就地写（`open(path, "w")`）
    的落地权限一致。
    """
    return path.with_name(f"{path.name}.tmp.{os.getpid()}.{threading.get_ident()}")


def _target_mode(path: Path) -> int | None:
    """既有目标的权限位（stat 失败 = 新建 / 不可读，返回 None）。

    就地写保留既有 inode 的权限位，而 tmp + replace 落地的是一份新 inode：
    不显式保留的话，0755 脚本 / 0600 密钥文件会被静默改写成 umask 默认值
    （可执行位丢失、`.env` 变 0644）。
    """
    try:
        return stat.S_IMODE(path.stat().st_mode)
    except OSError:
        return None


def _discard_tmp(tmp: Path) -> None:
    """删除失败的 tmp 文件（尽力而为；删除失败不掩盖原始异常）。"""
    try:
        tmp.unlink()
    except OSError:
        pass


#: 写不进去的 errno：磁盘满（ENOSPC）/ 配额用尽（EDQUOT）。
#: 与可重试的瞬时 I/O 抖动互补——这一类**重试不会好**，所以要有自己的错误面
#: （网关边界翻成 507 + ``error="disk_full"``，调用方据此停手而不是空转重试）。
_OUT_OF_SPACE = frozenset({errno.ENOSPC, errno.EDQUOT})


def is_out_of_space(err: OSError) -> bool:
    """这次写失败是不是「写不进去」（磁盘满 / 配额用尽）。

    写路径上需要翻成 :class:`OutOfSpaceError` 的**唯一判据**（两处翻译共用）：
    errno 白名单而不是嗅探 strerror 文案。
    """
    return err.errno in _OUT_OF_SPACE


class OutOfSpaceError(OSError):
    """写不进去：磁盘满 / 配额用尽（errno 原样保留）。

    继承 ``OSError``（与 ``HistoryWriteUncertain`` 同款）：沿途所有
    ``except OSError``（归档 / sweep / best_effort sink / 工具面 ``reason_of``）
    行为逐字不变，只有走到网关边界才变成 507。

    ``filename`` 是**目标**路径，不是失败时的 tmp 名——tmp 紧接着会被
    ``_discard_tmp`` 删掉，报它等于让用户去看一个已经不存在的文件。
    """


def out_of_space_error(err: OSError, target: Path | str) -> OutOfSpaceError:
    """把一次「写不进去」的 OSError 翻成 ``OutOfSpaceError``（调用方 ``raise``）。

    ``filename`` 钉成**目标**路径（不是 tmp 名）。errno / ``strerror`` 都兜底：
    ``OSError(errno)`` 单参构造的 errno 与 ``strerror`` 都是 None
    （``OSError(28, None)`` 只有后者是 None），原样塞进 detail 会变成
    "None 写不进去" 或 "[Errno None]"。

    这里同时打一行 WARNING——`str(exc)` 的形状是
    ``[Errno 28] No space left on device: '<目标路径>'``，与事故日志同款（写满
    事故的复盘就是靠 ``grep "No space left"`` 拉出窗口的）。日志放在翻译点
    而不是网关边界：写满会从 HTTP / WS / 后台 turn / 工具面四条路炸出来，
    只在其中一个面上记录会让另外三条只剩计数器。
    """
    code = err.errno if err.errno is not None else errno.ENOSPC
    reason = err.strerror or os.strerror(code)
    error = OutOfSpaceError(code, reason, str(target))
    log.warning(f"write failed: {error}")
    return error


def _write_atomically(
    path: Path, write: Callable[[Any], None], *, binary: bool
) -> None:
    """tmp + fsync + replace 的公共骨架（文本 / 字节两个入口共用）。

    - 覆盖既有文件：tmp 先按 0600 建、写完 chmod 回目标权限位再 replace
      （窗口期与最终落地权限都跟随目标）；
    - 新建：tmp 按 0666 建，受 umask 影响——与就地写的落地权限一致；
    - 失败（写 / swap 任一步）丢弃 tmp，目标原样不动——要么整体可见、要么
      什么都没发生，不在目标目录留下 `.tmp.<pid>.<tid>` 垃圾；
    - 写不进去（ENOSPC / EDQUOT）翻成 :class:`OutOfSpaceError`（errno 保留、
      ``filename`` = **目标**路径），其余 OSError 原样抛出。
    """
    if path.parent == path:
        # 文件系统根（"/"、"."）：with_name 会抛 ValueError("empty name")——
        # 就地写是 Is a directory，保住这个分类（否则实现细节泄漏进诊断）。
        raise IsADirectoryError(errno.EISDIR, "Is a directory", str(path))

    try:
        # 父路径组件是文件（而非目录）时，mkdir 报 EEXIST——转成就地写同款
        # 的 ENOTDIR（"Not a directory"），模型看到的是能自纠的诊断。
        path.parent.mkdir(parents=True, exist_ok=True)
    except FileExistsError as exc:
        raise NotADirectoryError(errno.ENOTDIR, "Not a directory", str(path)) from exc
    except OSError as exc:
        # 建目录本身也要写盘（新会话第一次落盘先建 `<root>/<sid>/`）：满盘时
        # 这里就是 ENOSPC。同一次翻译——不翻的话它就是一条逃出网关的纯文本 500。
        if is_out_of_space(exc):
            raise out_of_space_error(exc, path) from exc
        raise

    tmp = _tmp_path(path)
    mode = _target_mode(path)
    try:
        # O_NOFOLLOW：tmp 名可预测（pid + tid），目标目录里若被预置同名符号
        # 链接，裸 open 会写穿到链接指向的文件并把链接装到目标路径上——拒绝
        # 打开（失败清理会删掉它）。陈旧普通 tmp 文件仍被 O_TRUNC 复用。
        # Windows 无该标志（getattr 兜底 0，那里也建不出符号链接的 tmp）。
        fd = os.open(
            tmp,
            os.O_CREAT | os.O_WRONLY | os.O_TRUNC | getattr(os, "O_NOFOLLOW", 0),
            0o600 if mode is not None else 0o666,
        )
        handle = os.fdopen(fd, "wb") if binary else os.fdopen(fd, "w", encoding="utf-8")
        with handle as f:
            write(f)
            f.flush()
            os.fsync(f.fileno())
        if mode is not None:
            os.chmod(tmp, mode)
        os.replace(tmp, path)
    except OSError as exc:
        # 子类显式在前（OSError 分支必须排在 `except BaseException` 前面）：
        # 失败路径的第一件事不变——tmp 一律丢弃，然后只翻「写不进去」那一类。
        _discard_tmp(tmp)
        if is_out_of_space(exc):
            # 写不进去不是抖动：重试不会让磁盘多出空间。翻成 OutOfSpaceError，
            # 网关边界据此回 507 disk_full（而不是一句无码的纯文本 500）。
            # 计数不在这里做：`common` 是叶子层，不能依赖 telemetry（R5 分层
            # 守门）——写它的调用方（如 store）在自己那一层计。
            raise out_of_space_error(exc, path) from exc
        # 其余 OSError（EACCES / EIO / ENOTDIR…）原样抛出：它们是别的问题，
        # 不该被误报成磁盘满。
        raise
    except BaseException:
        _discard_tmp(tmp)
        raise


def atomic_write_text(path: Path, text: str) -> None:
    """原子写入文本文件：tmp + fsync + replace。自动创建父目录。

    使用 os.replace 而非 os.rename：目标存在时原子替换（Windows 上
    os.rename 会因目标存在而失败，而 metadata.json 等文件会被反复覆盖）。
    覆盖既有文件时保留其权限位；失败时丢弃 tmp、目标原样不动。
    """
    _write_atomically(path, lambda f: f.write(text), binary=False)


def atomic_write_bytes(path: Path, data: bytes) -> None:
    """原子写入二进制文件：tmp + fsync + replace。自动创建父目录。

    与 atomic_write_text 同一语义，供媒体字节等二进制载荷复用（内容寻址
    写入必须要么完整可见、要么不可见，不能留下半截文件被当成有效对象）。
    """
    _write_atomically(path, lambda f: f.write(data), binary=True)


def atomic_write_json(path: Path, data: Any, *, indent: int | None = None) -> None:
    """原子写入 JSON 文件：tmp + fsync + rename。自动创建父目录。"""
    atomic_write_text(path, json.dumps(data, ensure_ascii=False, indent=indent))
