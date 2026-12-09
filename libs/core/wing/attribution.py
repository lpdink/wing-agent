# wing/attribution.py
"""发送方归属（origin）：跨会话消息「谁发的」这个事实的唯一字面量与闸门。

``wing run`` 在 agent 的 shell 里（``WING_SESSION_ID`` 有值）把调用者会话 id 作为
``origin_session_id`` 放进发送请求。会话型 wake 投递也携带触发源会话 id。归属行只看
来源会话，独立于 ``Message.sender`` 记录的发送方种类：

- 事实随消息落盘（``Message.origin_session_id``，见 ``history.jsonl``）；
- 表征只有一个地方——**模型请求序列化**（``provider/{openai,anthropic}/serialize.py``）：
  投影 user 消息时前置一行 ``[wing] comes from wing session: <sid>`` + 空行。落盘的正文
  因此永远是干净的（标题推导 / prompt 命令展开 / ``wing tail`` 都不需要认出它）；
- 收件方前端经 ``serialize_message``（resume）与 ``user_message_*`` 事件（live）看到同一个
  字段，自己决定怎么画（TUI：user 气泡里的第一行 dim 标注）。

**提示，不是凭据**：客户端可以自述任意**合法形态**的 session id。据此
路由前应自行核对血缘（``wing ps --parent <sid>`` / ``wing info <sid>``）。与
``parent_session_id``、唤醒一样，它是软机制——唯一的硬约束是格式卫生
（:func:`validate_origin_session_id`），因为它会进模型请求正文。
"""

from __future__ import annotations

import unicodedata

from wing.common.utils import (
    SESSION_ID_MAX_BYTES,
    InvalidInputError,
    is_valid_session_id,
)

ATTRIBUTION_PREFIX = "[wing] comes from wing session: "
"""模型请求里的归属行首（CLI 侧不再拼这个字面量，它只报告 origin）。"""

_LINE_BREAKING_CATEGORIES = frozenset({"Cc", "Cf", "Zl", "Zp"})
"""会把归属行**折成第二行**的 Unicode 类别：`Cc`（ASCII 控制字符与 C1）、`Cf`（格式字符，
含双向覆盖）、`Zl` / `Zp`（U+2028 行分隔、U+2029 段分隔）。

会话 id 可含其中部分字符。客户端自述的 origin 拒绝这些字符，wake 触发源保留原值、
在生成归属行时转义。
"""


def _is_line_breaking(char: str) -> bool:
    return unicodedata.category(char) in _LINE_BREAKING_CATEGORIES


def attribution_prefix(session_id: str) -> str:
    """模型请求里的归属前缀：头行 + 一个空行，拼在该 user 消息的正文之前。

    纯媒体消息（正文为空）把它作为**前导** text 块发射——多模态顺序（文本在前、
    图片在后）与有正文时一致。
    """
    rendered_id = "".join(
        ascii(char)[1:-1] if _is_line_breaking(char) else char for char in session_id
    )
    return f"{ATTRIBUTION_PREFIX}{rendered_id}\n\n"


def validate_origin_session_id(value: str | None) -> str | None:
    """校验调用方自述的来源会话 id，原样返回；不合规 raise ``InvalidInputError``。

    判据 = session id 的卫生闸门（:func:`wing.common.utils.is_valid_session_id`）**加上**
    「不折行」（见 :data:`_LINE_BREAKING_CATEGORIES`）。非法声明在 HTTP 和 WS 中
    均返回 400。
    """
    if value is None:
        return None
    if not is_valid_session_id(value):
        raise InvalidInputError(
            f"invalid origin session id: {value!r} (expect non-empty UTF-8 encodable id, "
            f"≤ {SESSION_ID_MAX_BYTES} bytes, no path separator / '..' / control char / "
            "leading '.')"
        )
    if any(_is_line_breaking(char) for char in value):
        raise InvalidInputError(
            f"invalid origin session id: {value!r} (must stay on one line: "
            "no Unicode line/paragraph separator or format character)"
        )
    return value
