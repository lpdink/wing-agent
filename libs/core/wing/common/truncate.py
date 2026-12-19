"""tool result 截断标记的拼装（**唯一一份**）；落盘不在这里。

两处调用点的阈值来源不同且刻意保持独立：

- ``agent/tool_executor`` 走配置 ``tool_result_truncate``（默认 100k / 200 / 200）；
- ``libs/wing_hooks`` 的 ``truncate_tool_result`` 是独立 hook，硬编码 50k / 100 / 100，
  不读配置——它可以在网关之外单独装载。

但"头 + 标记 + 尾"的拼装只有这一份：标记文案里的长度与落盘提示是模型可见输出，
散成两份必然漂移。**落盘**（目录 / 命名 / 字节上限 / 写盘失败降级）是 ``wing.spill``
的契约，这里不认识文件、不认识路径，也不认识 ``WING_HOME``。

本模块是**叶子**（R5）：只有纯字符串函数。
"""

from __future__ import annotations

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
    budget = 0
    start = 0
    found_marker = False
    while start < len(result):
        if result.startswith(MARKER_PREFIX, start):
            marker_start = start
        else:
            marker = result.find("\n" + MARKER_PREFIX, start)
            if marker < 0:
                break
            marker_start = marker + 1
        line_end = result.find("\n", marker_start)
        if line_end < 0:
            line_end = len(result)
        budget += line_end - marker_start + 2 * keep_chars + _ENVELOPE_CHARS
        found_marker = True
        start = line_end + 1
    if not found_marker:
        return False
    return len(result) <= budget + _ENVELOPE_CHARS
