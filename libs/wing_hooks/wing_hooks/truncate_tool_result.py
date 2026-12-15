"""truncate_tool_result hook — 截断过长的 tool result。

超过 MAX_TRUNCATE_LENGTH (50000) 时，前后各保留 KEEP_HEAD_LENGTH (100)
和 KEEP_TAIL_LENGTH (100) 字符，中间截断标记包含原始长度和临时文件路径。
原始完整结果写入持久化溢写文件（落盘语义与保留期见 `wing.common.spill`），
agent 可通过 Read 工具查看。

对所有 tool_name 都生效（不限于 Bash）。
"""

from pathlib import Path

from wing.common.spill import write_spill
from wing.common.truncate import head_tail_marker
from wing.hooks import HookRegistry, hooks

MAX_TRUNCATE_LENGTH = 50000
KEEP_HEAD_LENGTH = 100
KEEP_TAIL_LENGTH = 100


def _save_full_result(result: str) -> Path:
    """将完整结果写入持久化溢写文件，返回文件路径。"""
    from wing.config import get_wing_home

    return write_spill(result, get_wing_home() / "tmp")


@hooks.on("after_tool_call")
def truncate_tool_result(result: str | None, **ctx) -> str | None:
    """截断过长的 tool result。

    None 或空字符串 → 返回 None（不修改）
    MAX_TRUNCATE_LENGTH 字符以内 → 返回 None（不修改）
    超过阈值 → 前后各保留 KEEP_HEAD_LENGTH / KEEP_TAIL_LENGTH 字符，截断标记包含
    原始长度和临时文件路径
    """
    if not result or len(result) <= MAX_TRUNCATE_LENGTH:
        return None

    # 保存完整结果到持久化临时文件
    full_path = _save_full_result(result)

    return head_tail_marker(
        result,
        keep_head=KEEP_HEAD_LENGTH,
        keep_tail=KEEP_TAIL_LENGTH,
        note=f"full result saved to: {full_path}. Use Read tool to view it.",
    )


def register_truncate_tool_result(hooks: HookRegistry) -> None:
    """注册 truncate_tool_result hook 到指定 HookRegistry。"""
    hooks.on("after_tool_call")(truncate_tool_result)
