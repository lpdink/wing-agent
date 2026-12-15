# wing/store/records.py
"""history 记录的规范形与标题回退——**只读 raw record** 的旁路规则。

落盘规范形（null 不写、assistant 的派生字段不写）与「会话标题回退」的取法都在
这里：调用方（fork 的原始 dict 复制、列表的标题）不经 pydantic 模型，所以这两条
规则与 ``Message`` 的模型边界同为落盘格式的守门人。
"""

from __future__ import annotations

from typing import Any, Iterator

from wing.schema import NON_USER_TEXT_SENDERS


IMAGE_ONLY_TITLE = "[image message]"
"""会话标题回退：链上只有纯图 user 消息（content 为空、内容全在 media）时的占位名。

没有它，这类会话的标题回退为空 → 上层（``SessionManager.list_sessions``）把
"无名且无标"的会话隐藏，用户刚建的贴图会话在列表里凭空消失（纯图消息是正常可达
状态，不是边角）。
"""


def title_line(content: str) -> str | None:
    """第一条用户消息 → 会话标题（**唯一实现**）：第一条非空行 → 折叠空白 → 截 100 字符。

    自动标题（``Session._check_first_message_metadata`` 写盘那一份）与列表 / 归档的
    回退（:func:`first_user_title`）共用同一条规则——它们曾经是同一规则的两份实现。

    规则顺序是契约：

    1. 取**第一条非空行**（``splitlines`` 后逐行 ``strip``；没有非空行 → ``None``）；
    2. 折叠内部空白（``" ".join(line.split())``）——标题是**一行**，多行提示词模板的
       原始切片不再把 ``wing info`` 的键值表撑开；
    3. 截 100 字符（**截断在折叠之后**：前导空白 / 连续空白不占预算）。

    ``None`` 与 ``""`` 是两回事：``None`` = 这条消息没有可用于命名的文本，调用方
    就**不赋值**（写进空串会让 ``session_name is not None`` 那道守卫永久挡住后续
    文本消息的自动标题，见 ``Session._check_first_message_metadata``）。
    """
    for raw in content.splitlines():
        line = raw.strip()
        if line:
            return " ".join(line.split())[:100]
    return None


def first_user_title(records: Iterator[dict[str, Any]]) -> str | None:
    """会话标题回退：第一条**非空文本** user 记录（截断 100 字符）；没有文本但有
    携带 media 的 user 记录时回退为 ``IMAGE_ONLY_TITLE``；两者都没有 → None。

    跳过唤醒、系统提醒、压缩节点与异源合并批。跳过空 content 的 user 记录继续往后找——"图片先行"的会话不该因为第一条
    用户消息没有文本而在列表里无名。两个后端共用本函数（同一条规则只有一份实现）；
    取法与自动标题共用 :func:`title_line`。
    """
    image_only = False
    for record in records:
        if (
            record.get("role") != "user"
            or record.get("sender") in NON_USER_TEXT_SENDERS
        ):
            continue
        text = title_line(str(record.get("content") or ""))
        if text:
            return text
        image_only = image_only or bool(record.get("media"))
    return IMAGE_ONLY_TITLE if image_only else None


#: assistant 记录的派生字段：``content_blocks`` 的派生物，落盘恒不写
#: （``Message`` 的访问器实时计算，见 :func:`canonical_record`）。
_DERIVED_FLAT_FIELDS = ("content", "reasoning_content", "tool_calls")


def canonical_record(record: dict[str, Any]) -> dict[str, Any]:
    """history 记录的**规范形**——落盘前必过（规则唯一实现，新 dict 返回）。

    两条规则，都只服务"落盘只存事实不存副本"。

    - **null 不写**：缺席即默认。``0`` / ``False`` / ``""`` 照常写（显式建模，
      见链模型改造的硬约束）。走 ``model_dump`` 的调用方已用
      ``exclude_none=True`` 处理 model 字段（含嵌套）；这里的顶层过滤**主要
      服务 fork 的原始 dict 复制**（`session.fork._remap_record_uuids`，不经
      pydantic），顺带兜住任何要落盘的 dict。
    - **assistant 的派生字段不写**：``content`` / ``reasoning_content`` /
      ``tool_calls`` 由 ``content_blocks`` 派生，块数组是唯一存储。

    自由载荷（工具参数 ``input`` / ``arguments``、``questions`` 等）里的 null
    是**数据**不是缺席，一律不动——它们不在 pydantic 模型字段上，天然不受
    ``exclude_none`` 影响；本函数只做顶层过滤，不下钻。

    **直接读 raw record 的辅助路径**（标题回退、fork 的 draft）看到的是记录，
    不是消息——assistant 的派生值要自己按 blocks 现算。
    """
    canonical = {key: value for key, value in record.items() if value is not None}
    if canonical.get("role") == "assistant":
        for key in _DERIVED_FLAT_FIELDS:
            canonical.pop(key, None)
    return canonical
