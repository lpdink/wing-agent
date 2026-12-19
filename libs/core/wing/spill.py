"""tool result 溢写文件的落盘契约（**唯一实现**）。

截断超限的 tool result 要留一份可回读的落盘文件——上下文里那句
``full result saved to: <path>. Use Read tool to view it.`` 就是它必须持久化的理由。
于是「落到哪 / 叫什么 / 怎么写 / 写多大」只能有一份口径：三个写入点
（``agent/tool_executor`` 的一次性截断、``tools/builtin/bash`` 的边收流边落盘、
``libs/wing_hooks`` 的 ``truncate_tool_result``）全部经本模块，不各自拼字面量。

本模块只管**写入侧的契约**，不含保留期（「留多久 / 怎么清」是清理方的策略，见
``wing.background.spill_retention``——写入侧不依赖它）：

- **目录与名字只有这一处定义**（:func:`spill_dir` + :data:`SPILL_PREFIX` /
  :data:`SPILL_SUFFIX`）：一次性写结果用 :func:`truncate_with_spill`（给 ``wing_home``），
  自己编排字节流的用 :class:`SpillWriter`（给 ``spill_dir(get_wing_home())``）——将来若
  有第四个溢写点，必须复用其中之一，不认这个名字的文件不会被清理方收走；
- **字节上限**：:data:`SPILL_CAP_BYTES`——越过之后只计数不写盘（调用方照常拿到结果，
  标记里说明已经封顶），所以单个溢写文件不会把磁盘写爆；
- **落盘语义**：0600（``NamedTemporaryFile`` 的权限位——装的是工具原始输出，只本人可读）、
  ``delete=False``（上下文里的路径提示要能回读到）、目录不存在就建（调用方因此不必各自
  ``mkdir``）；
- **写盘失败只降级不抛**：磁盘满 / 只读时半截文件删掉、留一条 warning，``note()`` 改成
  「存不下来」——调用方可能在排空管道的中途，不能被磁盘问题打断。

「头 + 标记 + 尾」的拼装不在这里（:mod:`wing.common.truncate`），本模块只把它们和落盘
结果拼成一句模型可见的提示（:func:`truncate_with_spill`）。
"""

from __future__ import annotations

import tempfile
from pathlib import Path
from typing import IO

from wing.common.logger import log
from wing.common.truncate import already_truncated, head_tail_marker

#: 溢写文件所在子目录（相对 ``wing_home`` = ``get_wing_home()`` 的返回值）。
SPILL_SUBDIR = "tmp"

#: 溢写文件名（前缀 + 随机段 + 后缀）。只有这一处定义。
SPILL_PREFIX = "wing_truncated_"
SPILL_SUFFIX = ".txt"

#: 落盘文件的字节上限：越过就停止写盘（调用方继续排空，只计数不写）。
#: 取值只是「远大于 100k 阈值、又不至于撑爆盘」——64 MiB ≈ 650 倍阈值。
SPILL_CAP_BYTES = 64 * 1024 * 1024
#: 写盘分块（字符）：切片与编码的分配上界，不影响落盘结果。
_WRITE_CHUNK_CHARS = 64 * 1024


def spill_dir(wing_home: Path) -> Path:
    """溢写文件目录：``<wing_home>/tmp``。

    ``wing_home`` 是 ``get_wing_home()`` 的返回值（默认 ``~/.wing/core``），因此落点是
    ``$WING_HOME/core/tmp``。写入方与清理方都从这里取，不各自拼字面量。
    """
    return wing_home / SPILL_SUBDIR


class SpillWriter:
    """把大结果写进 ``<tmp_dir>/wing_truncated_<rand>.txt``，带字节上限。

    ``write`` 收字符、按 UTF-8 落盘并计数；到达 ``cap_bytes`` 后停止写盘
    （调用方照常排空，不会被反压）。写盘失败（磁盘满 / 只读）**只降级不抛**：半截文件
    删掉，``note()`` 改成「存不下来」——调用方在排空管道的中途，不能被磁盘问题打断。

    ``note()`` 给出标记括号里那段话——落盘失败 / 到了上限 / 正常，三种归宿各有各的说法。
    """

    def __init__(self, tmp_dir: Path, cap_bytes: int | None = None) -> None:
        self._cap = SPILL_CAP_BYTES if cap_bytes is None else cap_bytes
        self._written = 0
        self._capped = False
        self._file: IO[bytes] | None = None
        self.path: Path | None = None
        try:
            tmp_dir.mkdir(parents=True, exist_ok=True)
            self._file = tempfile.NamedTemporaryFile(
                mode="wb",
                suffix=SPILL_SUFFIX,
                prefix=SPILL_PREFIX,
                dir=str(tmp_dir),
                delete=False,
            )
            self.path = Path(self._file.name)
        except OSError:
            log.warning("Failed to save truncated tool result to a spill file")

    def write(self, text: str) -> None:
        if self._file is None or self._capped or not text:
            return
        for start in range(0, len(text), _WRITE_CHUNK_CHARS):
            if not self._write_chunk(text[start : start + _WRITE_CHUNK_CHARS]):
                return

    def _write_chunk(self, text: str) -> bool:
        """Write one chunk and return whether another chunk may be consumed."""
        handle = self._file
        if handle is None:
            return False
        data = text.encode("utf-8", errors="replace")
        room = self._cap - self._written
        if len(data) > room:
            # 截到上限，且不切断多字节字符（落盘文件是给 Read 工具读的纯文本）。
            data = data[:room].decode("utf-8", errors="ignore").encode("utf-8")
            self._capped = True
        try:
            handle.write(data)
        except OSError:
            log.warning("Failed to save truncated tool result to a spill file")
            self._discard()
            return False
        self._written += len(data)
        return not self._capped

    def note(self) -> str:
        """标记括号里那段话。"""
        if self.path is None:
            return "full result could not be saved to disk."
        if self._capped:
            return (
                f"full result saved to: {self.path} but capped at the "
                f"{self._cap} bytes spill cap. Use Read tool to view it."
            )
        return f"full result saved to: {self.path}. Use Read tool to view it."

    def close(self) -> None:
        handle, self._file = self._file, None
        if handle is None:
            return
        try:
            handle.close()
        except OSError:
            log.warning("Failed to save truncated tool result to a spill file")
            self._discard()

    def discard(self) -> None:
        """关掉并删掉已经写下的内容——路径不会交给任何人时用（被打断的那次调用）。"""
        self._discard()

    def _discard(self) -> None:
        """关掉并删掉半截文件；``note()`` 从此只说「存不下来」。"""
        handle, self._file = self._file, None
        path, self.path = self.path, None
        if handle is not None:
            try:
                handle.close()
            except OSError:
                pass
        if path is not None:
            try:
                path.unlink(missing_ok=True)
            except OSError:
                pass


def truncate_with_spill(
    result: str, *, max_length: int, keep_chars: int, wing_home: Path
) -> str:
    """``result`` 超过 ``max_length`` 就落盘 + 只留头尾。

    ``tool_executor._maybe_truncate`` 的本体：阈值、头尾长度、落盘位置（:func:`spill_dir`）、
    标记文案与抽出来之前逐字一致（落盘多了一个 :data:`SPILL_CAP_BYTES` 上限，到顶时标记
    里说明）。已经带着截断标记的结果原样放行（见 :func:`wing.common.truncate.already_truncated`）。
    """
    if len(result) <= max_length or already_truncated(result, keep_chars=keep_chars):
        return result
    keep = min(keep_chars, len(result) // 2)
    spill = SpillWriter(spill_dir(wing_home))
    spill.write(result)
    spill.close()
    return head_tail_marker(result, keep_head=keep, keep_tail=keep, note=spill.note())
