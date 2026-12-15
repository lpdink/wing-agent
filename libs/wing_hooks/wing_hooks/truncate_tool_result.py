"""truncate_tool_result hook — 截断过长的 tool result。

超过 MAX_TRUNCATE_LENGTH (50000) 时，前后各保留 KEEP_CHARS (100) 字符，中间截断标记
包含原始长度和溢写文件路径。原始完整结果写入持久化溢写文件，agent 可通过 Read 工具
查看（落盘与标记都走 `wing.spill` / `wing.common.truncate` 的同一份契约：目录 / 命名 /
字节上限 / 失败降级都不在这里另写一份）。

对所有 tool_name 都生效（不限于 Bash）。
"""

from wing.hooks import HookRegistry, hooks
from wing.spill import truncate_with_spill

MAX_TRUNCATE_LENGTH = 50000
KEEP_CHARS = 100


@hooks.on("after_tool_call")
def truncate_tool_result(result: str | None, **ctx) -> str | None:
    """截断过长的 tool result。

    None 或空字符串 → 返回 None（不修改）
    MAX_TRUNCATE_LENGTH 字符以内 → 返回 None（不修改）
    超过阈值 → 前后各保留 KEEP_CHARS 字符，截断标记包含原始长度和溢写文件路径
    （落盘失败时是「could not be saved to disk.」——截断照常生效，不跳过整个 hook）
    """
    if not result or len(result) <= MAX_TRUNCATE_LENGTH:
        return None

    # `get_wing_home()` 在调用时现取，所以 WING_HOME 在 import 之后再设置也照样生效。
    from wing.config import get_wing_home

    return truncate_with_spill(
        result,
        max_length=MAX_TRUNCATE_LENGTH,
        keep_chars=KEEP_CHARS,
        wing_home=get_wing_home(),
    )


def register_truncate_tool_result(hooks: HookRegistry) -> None:
    """注册 truncate_tool_result hook 到指定 HookRegistry。"""
    hooks.on("after_tool_call")(truncate_tool_result)
