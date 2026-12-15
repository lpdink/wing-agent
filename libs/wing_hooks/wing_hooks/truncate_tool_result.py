"""truncate_tool_result hook — 截断过长的 tool result。

超过 MAX_TRUNCATE_LENGTH (50000) 时，前后各保留 KEEP_HEAD_LENGTH (100)
和 KEEP_TAIL_LENGTH (100) 字符，中间截断标记包含原始长度和溢写文件路径。
原始完整结果写入持久化溢写文件（落盘契约见 `wing.spill`：目录 / 命名 / 字节上限 /
失败降级），agent 可通过 Read 工具查看。

对所有 tool_name 都生效（不限于 Bash）。
"""

from wing.common.truncate import head_tail_marker
from wing.hooks import HookRegistry, hooks
from wing.spill import SpillWriter, spill_dir

MAX_TRUNCATE_LENGTH = 50000
KEEP_HEAD_LENGTH = 100
KEEP_TAIL_LENGTH = 100


@hooks.on("after_tool_call")
def truncate_tool_result(result: str | None, **ctx) -> str | None:
    """截断过长的 tool result。

    None 或空字符串 → 返回 None（不修改）
    MAX_TRUNCATE_LENGTH 字符以内 → 返回 None（不修改）
    超过阈值 → 前后各保留 KEEP_HEAD_LENGTH / KEEP_TAIL_LENGTH 字符，截断标记包含
    原始长度和溢写文件路径
    """
    if not result or len(result) <= MAX_TRUNCATE_LENGTH:
        return None

    # 落盘走 `wing.spill` 的契约（目录 / 命名 / 上限 / 失败降级都只有那一份）。
    # `get_wing_home()` 在调用时现取，所以 WING_HOME 在 import 之后再设置也照样生效。
    from wing.config import get_wing_home

    spill = SpillWriter(spill_dir(get_wing_home()))
    spill.write(result)
    spill.close()

    return head_tail_marker(
        result,
        keep_head=KEEP_HEAD_LENGTH,
        keep_tail=KEEP_TAIL_LENGTH,
        note=spill.note(),
    )


def register_truncate_tool_result(hooks: HookRegistry) -> None:
    """注册 truncate_tool_result hook 到指定 HookRegistry。"""
    hooks.on("after_tool_call")(truncate_tool_result)
