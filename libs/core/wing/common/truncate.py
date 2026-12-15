"""tool result 截断的唯一算法。

两处调用点的阈值来源不同且刻意保持独立：

- ``agent/tool_executor`` 走配置 ``tool_result_truncate``（默认 100k / 200 / 200）；
- ``libs/wing_hooks`` 的 ``truncate_tool_result`` 是独立 hook，硬编码 50k / 100 / 100，
  不读配置——它可以在网关之外单独装载。

但"头 + 标记 + 尾"的拼装只有这一份：标记文案里的长度与落盘提示是模型可见输出，
散成两份必然漂移。

落盘（``$WING_HOME/tmp/wing_truncated_<rand>.txt``）同理：Bash 一边排空管道一边写
（``tools/builtin/bash`` 的 ``_Capture``），别的工具是拿到已经成型的巨量结果后一次写
（``truncate_with_spill``）——同一个目录、同一个前缀、同一句提示。**这些文件没有保留期
清扫**（仓库里没有清扫 ``$WING_HOME/tmp`` 的代码），只能靠运维或后续补一个 sweep。

本模块是**叶子**（R5）：目录由调用方给（``$WING_HOME/tmp``），这里不认识配置也不认识
``WING_HOME``。
"""

from __future__ import annotations

import tempfile
from pathlib import Path
from typing import IO

from wing.common.logger import log

#: 落盘文件的字节上限：越过就停止写盘（调用方继续排空，只计数不写）。
#: 取值只是「远大于 100k 阈值、又不至于撑爆盘」——64 MiB ≈ 650 倍阈值。
SPILL_CAP_BYTES = 64 * 1024 * 1024

#: 截断标记的开头。``already_truncated`` 用它认出「这条字符串已经是我们拆过的」。
MARKER_PREFIX = "... [truncated, original length: "

#: 一条标记之外的信封余量：``[exit code: N | Ts]`` 首行、``[stderr] `` 前缀、
#: 另一条流自己的标记与换行。``already_truncated`` 的容差按每条标记分一份。
_ENVELOPE_CHARS = 64


def marker(original_length: int, note: str) -> str:
    """截断标记本体（模型可见文案，散成两份必然漂移）。"""
    return f"{MARKER_PREFIX}{original_length} chars, {note}]"


def head_tail_marker(result: str, *, keep_head: int, keep_tail: int, note: str) -> str:
    """截断成 ``head + marker + tail``。

    ``note`` 是标记括号里的最后一段（落盘路径提示或失败说明）；``keep_head`` /
    ``keep_tail`` 为 0 时对应一侧为空。返回的字节由入参唯一决定。
    """
    head = result[:keep_head] if keep_head > 0 else ""
    tail = result[-keep_tail:] if keep_tail > 0 else ""
    return head_tail_marker_parts(head, tail, original_length=len(result), note=note)


def head_tail_marker_parts(
    head: str, tail: str, *, original_length: int, note: str
) -> str:
    """已经切好头尾的版本：流式收集器用（原文从没整份在内存里待过）。"""
    return f"{head}\n{marker(original_length, note)}\n{tail}"


def already_truncated(result: str, *, keep_chars: int) -> bool:
    """``result`` 是不是已经带着我们产出的截断标记？（拆过的结果不该再拆一次）

    二次截断（标记套标记）在合法配置下真的可达：Bash 收流时已经截过一刀，信封
    （``[exit code: …]`` 首行、``[stderr] `` 前缀、另一条流的标记）又把它顶回阈值之上，
    ``_maybe_truncate`` 于是再截一次——模型看到两个 ``original length``、两个落盘文件。

    判据是**长度**而不是「出现过这串字」：我们只会拼出「头 + 标记 + 尾」，整条字符串的
    长度被标记本身与头尾钉死；打印源码时恰好含这串字样的输出要长得多，照常截断。
    """
    lines = [line for line in result.split("\n") if line.startswith(MARKER_PREFIX)]
    if not lines:
        return False
    budget = sum(len(line) + 2 * keep_chars + _ENVELOPE_CHARS for line in lines)
    return len(result) <= budget + _ENVELOPE_CHARS


class SpillWriter:
    """把大结果写进 ``<tmp_dir>/wing_truncated_<rand>.txt``，带字节上限。

    ``write`` 收字符、按 UTF-8 落盘并计数；越过 ``cap_bytes`` 之后只计数不写盘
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
                suffix=".txt",
                prefix="wing_truncated_",
                dir=str(tmp_dir),
                delete=False,
            )
            self.path = Path(self._file.name)
        except OSError:
            log.warning("Failed to save truncated tool result to temp file")

    def write(self, text: str) -> None:
        if self._file is None or self._capped or not text:
            return
        data = text.encode("utf-8", errors="replace")
        room = self._cap - self._written
        if len(data) > room:
            # 截到上限，且不切断多字节字符（落盘文件是给 Read 工具读的纯文本）。
            data = data[:room].decode("utf-8", errors="ignore").encode("utf-8")
            self._capped = True
        try:
            self._file.write(data)
        except OSError:
            log.warning("Failed to save truncated tool result to temp file")
            self._discard()
            return
        self._written += len(data)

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
            log.warning("Failed to save truncated tool result to temp file")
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
    result: str, *, max_length: int, keep_chars: int, tmp_dir: Path
) -> str:
    """``result`` 超过 ``max_length`` 就落盘 + 只留头尾。

    ``tool_executor._maybe_truncate`` 的本体：阈值、头尾长度、文件位置、标记文案与
    抽出来之前逐字一致（落盘多了一个 ``SPILL_CAP_BYTES`` 上限，到顶时标记里说明）。
    已经带着截断标记的结果原样放行（见 ``already_truncated``）。
    """
    if len(result) <= max_length or already_truncated(result, keep_chars=keep_chars):
        return result
    keep = min(keep_chars, len(result) // 2)
    spill = SpillWriter(tmp_dir)
    spill.write(result)
    spill.close()
    return head_tail_marker(result, keep_head=keep, keep_tail=keep, note=spill.note())
