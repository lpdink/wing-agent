# wing/tools/internal/feedback.py
"""等人回答的共享口径：最长等待 + 取消哨兵（Bash 危险命令确认与 Ask 提问共用）。"""

#: ``ctx.ask_feedback`` 的超时（秒）。两处提问路径必须同源——改一处会让
#: 「危险命令确认」与「Ask 提问」的等待时长悄悄分叉。
FEEDBACK_TIMEOUT = 6000

#: 用户在提问面板选 Cancel 时前端回写的哨兵内容（提问协议的一部分，不是展示文案）。
#: 各工具自己决定归宿：AskUserQuestion 翻译成取消说明，Bash 确认按「拒绝执行」收场。
#: 哨兵原文不会透传给模型。
ASK_CANCEL_TOKEN = "__wing_ask_cancelled__"

__all__ = ["FEEDBACK_TIMEOUT", "ASK_CANCEL_TOKEN"]
