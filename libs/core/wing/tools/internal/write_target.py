# wing/tools/internal/write_target.py
"""写入目标分类：把「就地写」（``open(path, "w")``）的可见行为对齐到原子替换之上。

原子替换（同目录 tmp + ``os.replace``）与就地写在几类目标上行为不同——本模块是
文件工具（Write / Edit）共用的**唯一**判定点：两工具用同一份政策，不再各写一半。
"""

from __future__ import annotations

import errno
import os
from pathlib import Path


def resolve_write_target(path: str) -> tuple[Path, bool]:
    """把调用方给的路径解析成 ``(写入目标, 是否就地写)``。

    - **末端符号链接**：跟随链接写入真实目标，保留链接本身。只有 ``stat``
      抛出 ``FileNotFoundError`` 时才逐跳检查父目录，允许创建缺失的末端文件。
      父目录缺失即报 ENOENT，不能用后续的 ``..`` 跳过。链接环（ELOOP）、
      ENOTDIR、EACCES 等其他解析错误原样上抛，在替换前终止写入。
    - **FIFO / 设备节点等非常规文件**：就地写——rename 会把节点本身换掉，
      消费者（如 FIFO 读端）永远收不到字节。
    - **既有但不可写的常规文件**：``PermissionError``——rename 只需要目录写
      权限，目标自身的只读位拦不住替换；就地写时代的拒绝语义要显式补回。

    返回 ``in_place=True`` 时调用方应直接用 ``open(target, "w")`` 写（这些
    目标上原子替换会改变节点语义）；其余情况交给 ``atomic_write_text``。
    """
    target = Path(path)
    while target.is_symlink():
        try:
            target.stat()  # 先让内核跟随原链接，保留 ELOOP。
        except FileNotFoundError:
            # 只有末端可以缺失。逐跳检查原始父路径，避免 realpath 折叠 missing/.. 后写错文件。
            parent, name = os.path.split(os.readlink(target))
            target = (target.parent / parent).resolve(strict=True) / name
        else:
            target = Path(os.path.realpath(target))
            break

    if target.exists() and not target.is_file() and not target.is_dir():
        return target, True

    if target.is_file() and not os.access(target, os.W_OK):
        raise PermissionError(errno.EACCES, "Permission denied", str(path))

    return target, False
