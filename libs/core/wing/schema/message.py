# wing/schema/message.py
from __future__ import annotations

import json
from datetime import datetime
from typing import (
    Annotated,
    Any,
    Callable,
    Literal,
    NotRequired,
    TypedDict,
    Union,
    get_args,
)

from pydantic import (
    BaseModel,
    ConfigDict,
    Field,
    PrivateAttr,
    field_validator,
    model_serializer,
    model_validator,
)

from wing.common.utils import InvalidInputError


class TextBlock(BaseModel):
    """assistant content block：普通文本。"""

    type: Literal["text"] = "text"
    text: str


class ThinkingBlock(BaseModel):
    """assistant content block：thinking（extended thinking）。

    signature 是 per-block 的（每个 thinking 块自带），绝不存在"全局一个
    signature"。redacted_thinking 复用本块：redacted=True 时 signature 存放
    加密 payload，作为不透明黑盒原样回放，永不解析。
    """

    type: Literal["thinking"] = "thinking"
    thinking: str = ""
    signature: str | None = None
    """per-block 签名。None/空串表示该块产生于不下发签名的推理 provider
    ——回放时原样发空签名（AnthropicProvider 回放契约）。"""
    redacted: bool = False


class ToolUseBlock(BaseModel):
    """assistant content block：工具调用。"""

    type: Literal["tool_use"] = "tool_use"
    id: str
    name: str
    input: dict = Field(default_factory=dict)
    input_error: str | None = None
    """参数 JSON 解析失败的现场记录（与 ToolCall.arguments_error 对应）。
    出错时 input 为 {}，本字段承载错误详情 + 原始参数文本。"""


ContentBlock = Annotated[
    Union[TextBlock, ThinkingBlock, ToolUseBlock],
    Field(discriminator="type"),
]
"""assistant 消息的有序 content block（真相源）。顺序即数组下标。"""


class ChainNode(BaseModel):
    """链节点基类，TrackedList 依赖的三个字段。"""

    uuid: str | None = None
    parent_uuid: str | None = None
    unzip_last_uuid: str | None = None


#: 媒体展示名（``MediaRef.name``）的长度上限（**字符**数）。name 是客户端可控的展示字符串，只喂界面与提示、
#: 不参与寻址（寻址键是内容 sha256），但会进响应、进 history.jsonl：给一个与"文件名 basename"用途匹配的上限
#: （POSIX NAME_MAX = 255 字节），防止无界字符串被夹带进来。写入侧（``upload_image_ref``）按同一常量拒绝超限值。
MEDIA_NAME_MAX_LENGTH = 255


class MediaRef(BaseModel):
    """图片媒体引用（内容寻址，仅元数据不含字节）。

    字节由 SessionStore 以 id 为键**随会话**托管（file 后端
    `<sessions-root>/<sid>/media/<id>`，memory 后端进程内 per-session 桶）——
    session 目录自包含，拷贝换机后引用照常可兑现。history.jsonl 只落本引用
    ——绝不落 base64。

    注：id 的格式校验（64 位小写 hex，防路径穿越）在**存储层**，模型层保持
    宽松——一条损坏的历史记录不至于让整条 Message 加载失败（加载路径对未知/
    非法值应有容忍面，字节读取失败由消费方降级）。
    """

    id: str
    """sha256 hex（64 字符），即存储文件名。"""
    mime: str
    """image/png | image/jpeg | image/webp | image/gif"""
    bytes: int
    """原始字节数。"""
    width: int
    height: int
    name: str | None = Field(default=None, max_length=MEDIA_NAME_MAX_LENGTH)
    """展示名（basename，不含路径）。长度上限见 :data:`~wing.schema.MEDIA_NAME_MAX_LENGTH`
    ——客户端可控字符串，进响应、进 history、进界面，不能无界。"""


MessageSender = Literal["user", "agent", "wake", "system", "compaction", "mixed"]
_MESSAGE_SENDERS = get_args(MessageSender)
NON_USER_TEXT_SENDERS: tuple[MessageSender, ...] = (
    "wake",
    "system",
    "compaction",
    "mixed",
)
"""发送方种类中，正文不作为标题或压缩槽的用户原话。

mixed 是异源合并批——可能混有 wake/system 的机器文本，整批排除，
否则「机器文本不入槽、不做标题」在合并场景下不成立。
"""


def resolve_message_sender(
    sender: MessageSender | None, origin_session_id: str | None
) -> MessageSender:
    """投递时优先使用内部盖章，否则按来源会话推导发送方。"""
    if sender is not None:
        return sender
    return "agent" if origin_session_id else "user"


def validate_message_sender(sender: MessageSender | None) -> None:
    """Validate an internal post override before any delivery side effects."""
    if sender is None:
        return
    if not isinstance(sender, str) or sender not in _MESSAGE_SENDERS:
        raise ValueError(f"invalid message sender: {sender!r}")


def require_deliverable(content: str, media: list[MediaRef] | None) -> None:
    """user 消息必须有正文或媒体 —— 空输入不可投递。

    判据只有这一份：``SessionManager._post``（送达 ack 之前的入口闸门）与
    ``Inbox.post``（兜底：绕过 ``_post`` 的投递方仍受保护）都调它 —— 两处各写
    一遍就是下一次「ack 已发但输入被拒」的漂移入口。只对 user 正文生效：定向答复
    （``tool_call_id``）与非 user 角色的豁免由调用方按自己的形状判断。

    判的是**非空**（真值）而不是**非空白**：``"   "`` / ``"\\n"`` 这类纯空白正文
    照样放行（既有行为）。

    Raises:
        InvalidInputError: 正文为空且无媒体（文案是协议面：客户端与既有断言按
            字面量匹配它）
    """
    if not (content or media):
        raise InvalidInputError("message content or media is required")


class HistoryToolCall(TypedDict):
    """历史条目里 tool_calls 的元素（assistant 派生值的出网子集）。"""

    id: str
    name: str
    arguments: dict


class HistoryTurnResult(TypedDict):
    """历史条目附加的轮次收口摘要（serialize_messages 挂在段末消息上）。"""

    is_error: bool
    duration_ms: int


class HistoryMessage(TypedDict):
    """前端重放的历史条目——``serialize_message`` 的输出形状，HTTP 历史与 WS
    快照共用，生成 schema 由它声明（含 sender 值域与可缺席性）。

    与存储模型 ``Message`` 分开：这是出网投影——content 恒为字符串、assistant
    的派生值已展开、缺席键不写。入站请求体没有 sender（发送方由后端推导/盖章）。
    """

    role: Literal["system", "user", "assistant", "tool"]
    content: str
    uuid: NotRequired[str | None]
    ts: NotRequired[str]
    reasoning_content: NotRequired[str]
    tool_calls: NotRequired[list[HistoryToolCall]]
    tool_call_id: NotRequired[str]
    tool_success: NotRequired[bool]
    structured_content: NotRequired[dict[str, Any]]
    media: NotRequired[list[MediaRef]]
    origin_session_id: NotRequired[str]
    sender: NotRequired[MessageSender]
    turn_result: NotRequired[HistoryTurnResult]


class Message(ChainNode):
    role: Literal["system", "user", "assistant", "tool"]
    ts: str | None = None
    """消息的历史时间戳。缺席即未知（不落盘）。"""
    content_blocks: list[ContentBlock] | None = None
    """assistant 消息的有序 content block 数组——assistant 的唯一存储。
    顺序即数组下标。非 assistant 消息不携带。"""
    media: list[MediaRef] | None = None
    """消息携带的图片引用（仅引用，字节在 SessionStore）。

    当前两条链路使用：**user**（用户贴图，WS/HTTP 消息的 media 列表）与
    **tool**（ReadImage 读图结果）；assistant / system 不携带。None = 无媒体——
    落盘时 None 被自然剥除，无媒体消息的 history 记录与引入 media 之前完全一致。"""
    sender: MessageSender | None = None
    """user 消息的发送方种类，与来源会话独立。旧记录缺席时读作 ``None``。

    随消息落盘、随会话投影出网。模型请求序列化不读取此字段。
    """
    origin_session_id: str | None = None
    """user 消息的来源会话 id，由跨会话调用方自述或由唤醒服务提供。

    模型请求序列化时据此前置一行 ``[wing] comes from wing session: <sid>``
    （见 :mod:`wing.attribution`）。None 表示没有可归于整条消息的来源会话。
    """
    tool_call_id: str | None = None
    tool_success: bool | None = None
    """tool 消息的成功位：``True`` 正常返回；``False`` 失败或未执行（工具抛错 /
    参数非法 / 未知工具 / 中断合成结果，以及执行器把结果落盘之前发生的任何故障）；
    ``None`` 未知（该键缺席的旧记录）。

    审计元数据——不进入 LLM 请求体（to_openai 不导出，两条协议的序列化逐字段
    读取）。落盘时不写 null：旧记录因此自然读回 ``None``，不做迁移。"""
    structured_content: dict[str, Any] | None = None
    """tool 消息的 JSON object 结果。缺省表示该次调用没有可用的结构化结果。"""
    usage: "LLMUsage | None" = (
        None  # assistant 消息的 token 审计信息，持久化后重放可恢复
    )
    model_name: str | None = None
    """存储归因。仅在 assistant 缺少 usage.model 时写入调用名。"""
    workspace: str | None = None
    """存储归因。user 和 assistant 当时的会话 Bash 默认目录。"""
    stop_reason: str | None = None
    """assistant 消息的终止原因（正常 stop / max_tokens 截断 / interrupted 补提交）。

    审计元数据——不进入 LLM 请求体（to_openai 不导出）。"""
    usage_boundary_uuid: str | None = None
    """服务端 usage 的边界（链拓扑字段）：**此后**落链的 usage 才度量在
    当前窗口上。

    值 = 该边界认定"信任从这里恢复"的那个节点的 uuid。三个写入点：自动压缩换入
    （值 = 换入时刻的链尖：保留区末条，没有保留区时是压缩节点自己——保留区虽然
    在链序上位于压缩节点之后，其 usage 却产生于换入之前）、手动压缩（值 = 节点
    自己）、rewind 回退行（值 = 回退行自己）。

    不进入 LLM 请求体。读取侧取所有可解析边界里最靠后的起点；链上没有边界（从未
    压缩 / rewind 的会话）→ 全链可采信；**最后一条**边界不可解析（被 rewind
    剪断 / 日志损坏）→ 一条都不采信。见 ``ContextManager._usage_trust_start``。"""

    # 扁平存储：仅非 assistant 消息（user/tool/system）使用。assistant 的
    # content / reasoning_content / tool_calls 全部从 content_blocks 实时派生，
    # 不存在第二份存储。
    _content: str | None = PrivateAttr(default=None)
    _tool_calls: list[ToolCall] | None = PrivateAttr(default=None)

    model_config = ConfigDict(extra="ignore", populate_by_name=True)

    @field_validator("ts", mode="before")
    @classmethod
    def _read_timestamp(cls, value: Any) -> str | None:
        return value if isinstance(value, str) and value.strip() else None

    def stamp(self) -> None:
        if self.ts is None:
            self.ts = datetime.now().isoformat()

    @field_validator("media", mode="before")
    @classmethod
    def _empty_media_normalized_to_none(cls, v: Any) -> Any:
        """空列表归一为 None："无媒体"在内存与落盘只有一种表示。

        否则显式传入的空列表会以 ``"media": []`` 落进 history.jsonl——
        无信息的新键，还会让"无媒体记录与引入 media 前完全一致"不再成立。
        """
        if isinstance(v, (list, tuple)) and len(v) == 0:
            return None
        return v

    def __init__(
        self,
        *,
        role: Literal["system", "user", "assistant", "tool"],
        content: str | None = None,
        reasoning_content: str | None = None,
        content_blocks: list[ContentBlock] | None = None,
        media: list[MediaRef] | None = None,
        origin_session_id: str | None = None,
        sender: MessageSender | None = None,
        tool_calls: list[ToolCall] | None = None,
        tool_call_id: str | None = None,
        tool_success: bool | None = None,
        structured_content: dict[str, Any] | None = None,
        usage: LLMUsage | None = None,
        model_name: str | None = None,
        workspace: str | None = None,
        stop_reason: str | None = None,
        uuid: str | None = None,
        ts: str | None = None,
        parent_uuid: str | None = None,
        unzip_last_uuid: str | None = None,
        usage_boundary_uuid: str | None = None,
        **extra: Any,
    ) -> None:
        """显式签名供类型检查器识别扁平入参；路由逻辑在 `_route_flat`
        wrap validator（构造与 model_validate 加载共用）。assistant 的
        content / reasoning_content / tool_calls 一律不接受（块数组是唯一
        存储）。**extra 透传未知键，由 extra="ignore" 丢弃。"""
        # 只在给了值时才进 dict：缺席即"没传"，`_route_flat` 据此区分「显式传了
        # 空值」与「没传」（assistant 三份扁平字段一律拒绝）。
        data: dict[str, Any] = {
            key: value
            for key, value in (
                ("role", role),
                ("content", content),
                ("reasoning_content", reasoning_content),
                ("content_blocks", content_blocks),
                ("media", media),
                ("origin_session_id", origin_session_id),
                ("sender", sender),
                ("tool_calls", tool_calls),
                ("tool_call_id", tool_call_id),
                ("tool_success", tool_success),
                ("structured_content", structured_content),
                ("usage", usage),
                ("model_name", model_name),
                ("workspace", workspace),
                ("stop_reason", stop_reason),
                ("uuid", uuid),
                ("ts", ts),
                ("parent_uuid", parent_uuid),
                ("unzip_last_uuid", unzip_last_uuid),
                ("usage_boundary_uuid", usage_boundary_uuid),
            )
            if value is not None
        }
        data.update(extra)
        super().__init__(**data)

    @model_validator(mode="wrap")
    @classmethod
    def _route_flat(cls, data: Any, handler: Callable[[Any], "Message"]) -> "Message":
        """单一存储路由：扁平入参（content / reasoning_content / tool_calls）
        不进字段，按 role 分流——

        - assistant：块数组是唯一存储，携带扁平内容即 raise（构造传 ``None``
          等于没传，记录里**显式出现**该键——含 ``null``——都算携带；records
          读回时由 ``TrackedList.load`` 的逐条容错跳过）。
        - 非 assistant：块数组不是存储形态，携带（非 null）即 raise——否则块进
          字段、``content`` 仍为空，正文在请求里凭空消失。写入私有存储，
          property 直通。

        构造（__init__）与加载（model_validate）共用此路径，业务代码无
        「哪种格式」特判。
        """
        if not isinstance(data, dict):
            return handler(data)
        data = dict(data)
        flat_given = [
            k for k in ("content", "reasoning_content", "tool_calls") if k in data
        ]
        content = data.pop("content", None)
        data.pop("reasoning_content", None)
        tool_calls = data.pop("tool_calls", None)

        role = data.get("role")
        if role != "user" and data.get("sender") is not None:
            raise ValueError("only user messages carry sender")
        if role == "assistant":
            # 判据是「有没有给」（不是真值）：`content=""` / `tool_calls=[]`
            # 同样是旧形态的入参，不能被静默吞掉。
            if flat_given:
                raise ValueError(
                    "assistant messages store content_blocks only; "
                    "content / reasoning_content / tool_calls are derived from it"
                )
            return handler(data)

        if data.get("content_blocks") is not None:
            raise ValueError(
                f"only assistant messages store content_blocks; role={role!r} "
                "stores flat content instead — put the text in content, not in a "
                "block array (it would not reach the model)"
            )

        msg = handler(data)
        msg._content = content
        if tool_calls:
            msg._tool_calls = [
                tc if isinstance(tc, ToolCall) else ToolCall.model_validate(tc)
                for tc in tool_calls
            ]
        return msg

    def dump_for_history(self) -> dict[str, Any]:
        return self.model_dump(mode="json", exclude_none=True)

    @model_serializer(mode="wrap")
    def _serialize_flat(self, handler: Callable[[Any], dict]) -> dict:
        """非 assistant 的扁平字段是存储值，导出时注入；assistant 只导出块数组。

        内层 handler 返回后注入，需在此过滤 null。
        """
        data = handler(self)
        if self.role == "assistant":
            return data
        if self.content is not None:
            data["content"] = self.content
        if self.reasoning_content is not None:
            data["reasoning_content"] = self.reasoning_content
        if self.tool_calls:
            data["tool_calls"] = [
                tc.model_dump(exclude_none=True) for tc in self.tool_calls
            ]
        return data

    @property
    def content(self) -> str | None:
        """assistant：拼接 TextBlock（实时派生）；非 assistant：存储值。"""
        if self.role == "assistant":
            if not self.content_blocks:
                return None
            parts = [b.text for b in self.content_blocks if isinstance(b, TextBlock)]
            return "".join(parts) or None
        return self._content

    @content.setter
    def content(self, value: str | None) -> None:
        if self.role == "assistant":
            raise AttributeError(
                "assistant message content is derived from content_blocks; "
                "mutate the blocks instead"
            )
        self._content = value

    @property
    def reasoning_content(self) -> str | None:
        """拼接非 redacted ThinkingBlock 的 thinking 文本（实时派生）。"""
        if not self.content_blocks:
            return None
        parts = [
            b.thinking
            for b in self.content_blocks
            if isinstance(b, ThinkingBlock) and not b.redacted and b.thinking
        ]
        return "".join(parts) or None

    @property
    def tool_calls(self) -> list[ToolCall] | None:
        """assistant：抽取 ToolUseBlock（实时派生）；非 assistant：存储值。"""
        if self.role == "assistant":
            if not self.content_blocks:
                return None
            calls = [
                ToolCall(
                    id=b.id,
                    name=b.name,
                    arguments=b.input,
                    arguments_error=b.input_error,
                )
                for b in self.content_blocks
                if isinstance(b, ToolUseBlock)
            ]
            return calls or None
        return self._tool_calls

    @tool_calls.setter
    def tool_calls(self, value: list[ToolCall] | None) -> None:
        if self.role == "assistant":
            raise AttributeError(
                "assistant message tool_calls is derived from content_blocks; "
                "mutate the blocks instead"
            )
        self._tool_calls = value

    def to_openai(self) -> dict:
        result: dict[str, Any] = {"role": self.role}
        # wire 契约：content 恒为非 null 字符串。assistant 在 thinking-only 轮派生 content 为 None，严格 OpenAI 兼容
        # 网关（阿里云 MaaS 等）对「无 tool_calls 且 content 为 null」直接 400。内部 / 磁盘 / 前端保留 None 语义，
        # 仅此处（唯一 wire 投影出口）兜底为空串。
        result["content"] = self.content if self.content is not None else ""

        # reasoning content可能为""，此时要回传给llm
        if self.reasoning_content is not None:
            result["reasoning_content"] = self.reasoning_content

        if self.tool_calls:
            result["tool_calls"] = [tc.to_openai() for tc in self.tool_calls]

        if self.tool_call_id:
            result["tool_call_id"] = self.tool_call_id

        return result

    def __repr__(self) -> str:
        parts: list[str] = [self.role]
        if self.tool_call_id:
            parts.append(f"tool_call_id={self.tool_call_id}")
        if reasoning := self.reasoning_content:
            parts.append(f"reasoning={reasoning!r}")
        if content := self.content:
            parts.append(f"content={content!r}")
        if tool_calls := self.tool_calls:
            tc_strs = []
            for tc in tool_calls:
                args = json.dumps(tc.arguments, ensure_ascii=False)
                tc_strs.append(f"{tc.name}({args})")
            parts.append(f"tool_calls=[{', '.join(tc_strs)}]")
        return f"Message({' '.join(parts)})"

    def text_estimate_key(self, min_chars: int) -> tuple[str, str] | None:
        """Return the complete scoring inputs for eligible plain-text messages.

        Keep this in sync with ``__repr__`` and ``TokenCounter.estimate_message``.
        Read the current content on every lookup so block edits and replacements
        pick up the new value. The normal estimator handles all other messages.
        """
        if type(self) is not Message:
            return None
        role = self.role
        if type(role) is not str:
            return None
        blocks = self.content_blocks
        if role == "assistant":
            if not blocks or len(blocks) != 1 or type(blocks[0]) is not TextBlock:
                return None
            content = blocks[0].text
        else:
            if blocks:
                return None
            content = self._content
        if type(content) is not str or len(content) < min_chars:
            return None
        if (
            self.media
            or self.tool_call_id
            or (role != "assistant" and self._tool_calls)
        ):
            return None
        return role, content

    def estimate_tokens(self) -> int:
        """Estimate token count from string representation.

        Uses TokenCounter as fallback——prefer server-side usage.prompt_tokens
        when available (see ContextManager._last_prompt_tokens).
        """
        from wing.common.token_counter import TokenCounter

        return TokenCounter.estimate_message(self)


# message ↔ llm 的类型环解环（详见 ``wing/schema/__init__`` 的说明）：两侧都把对方
# 的导入放在文件底部——类定义先完成、类型只在 pydantic 构建时求值——导入后 rebuild。
# llm.py 底部有对称的延迟导入，包内导入顺序不敏感。
from .llm import LLMUsage, ToolCall  # noqa: E402

Message.model_rebuild()
