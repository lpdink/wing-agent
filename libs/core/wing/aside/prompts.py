# wing/aside/prompts.py
"""各 purpose 的尾消息构造（当前只有 `/btw` 一份）。

尾消息是旁路与主调用的**唯一**差异，因此：

- **不新增 system 消息**（那会碎缓存）：旁路语义全部写在尾部这一条里；
- **不剥离媒体**：媒体序列化必须与主调用一致（剥离会让前缀不同）；
- **不转义用户文本**：不是安全边界（用户问自己的会话），模型看到的最后一段 recency 最高。
"""

from __future__ import annotations

from wing.common.utils import InvalidInputError, require_utf8
from wing.schema import Message

from .spec import PURPOSE_BTW, AsideSpec

_BTW_TEMPLATE = """## This is a side question. It is NOT part of the main task and must not change it.
## Answer directly from the conversation above. Do NOT call any tools.
## The tool definitions in this request are visible only because the request shares
## the main conversation's prompt prefix (prompt cache); they are disabled.
## Any tool call you emit is ignored.

<aside-question>
{question}
</aside-question>"""


def btw_spec(question: str) -> AsideSpec:
    """`/btw <问题>` → 一次旁路调用的输入（尾消息 = 一条 user 消息）。

    问题先 `strip`（空 → :class:`InvalidInputError`，网关映射 400），再过 UTF-8 闸门
    （孤立代理字符无法编码，落盘 / 出网时必炸）。
    """
    text = question.strip()
    if not text:
        raise InvalidInputError("aside question must not be empty")
    return AsideSpec(
        purpose=PURPOSE_BTW,
        tail=Message(
            role="user",
            content=_BTW_TEMPLATE.format(
                question=require_utf8(text, field="aside question")
            ),
        ),
    )


__all__ = ["btw_spec"]
