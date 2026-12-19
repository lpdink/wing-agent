# wing/event/react.py — Agent 产出事件（react loop 期间）

"""
Agent react loop 期间产生的事件：文本、推理、工具调用、指标、交互、完成。
"""

from __future__ import annotations

import uuid as _uuid
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, ClassVar, Literal, Self

from pydantic import (
    BaseModel,
    ConfigDict,
    Field,
    SerializerFunctionWrapHandler,
    model_serializer,
)

from wing.schema import MediaRef, MessageSender, usage_wire

from .base import EventTarget, WingEvent

if TYPE_CHECKING:
    from wing.schema import Message, ToolCall


class TextEvent(WingEvent):
    type: Literal["text"] = "text"
    persist: ClassVar[bool] = False
    content: str


class ReasoningEvent(WingEvent):
    type: Literal["reasoning"] = "reasoning"
    persist: ClassVar[bool] = False
    content: str


class ToolCallEvent(WingEvent):
    type: Literal["tool_call"] = "tool_call"
    persist: ClassVar[bool] = False
    tool_name: str
    tool_args: dict[str, Any]
    tool_call_id: str

    @classmethod
    def from_tool_call(cls, tc: ToolCall, session_id: str) -> Self:
        return cls(
            session_id=session_id,
            tool_name=tc.name,
            tool_args=tc.arguments,
            tool_call_id=tc.id,
        )


class ToolExecutionTiming(BaseModel):
    elapsed_ms: int
    running: bool
    timeout_secs: float | None = None


class ToolExecutionTimingEvent(WingEvent):
    type: Literal["tool_execution_timing"] = "tool_execution_timing"
    persist: ClassVar[bool] = False
    tool_call_id: str
    timing: ToolExecutionTiming


class ToolExecutionStartedEvent(WingEvent):
    """Durable admission fact for a tool call.

    This internal event deliberately carries no arguments or workspace data. It is
    a history fact, not an LLM or client-facing representation of the call.
    """

    type: Literal["tool_execution_started"] = "tool_execution_started"
    persist: ClassVar[bool] = True
    model_config = ConfigDict(extra="forbid")
    ts: str | None = Field(default=None, exclude=True)
    tool_call_id: str
    tool_name: str


class ToolExecutionFinishedEvent(WingEvent):
    """Durable commit fact written after the assistant/tool message batch."""

    type: Literal["tool_execution_finished"] = "tool_execution_finished"
    persist: ClassVar[bool] = True
    model_config = ConfigDict(extra="forbid")
    ts: str | None = Field(default=None, exclude=True)
    tool_call_id: str
    outcome: Literal["success", "error", "interrupted", "not_executed"]
    duration_ms: int | None = None


class ToolCallStreamEvent(WingEvent):
    """Streaming tool call args fragment — emitted during LLM generation.

    Carries the incremental raw args text accumulated since the last event
    for this call (the first event carries the full prefix so far). Clients
    accumulate fragments and partial-parse locally for real-time rendering;
    the runtime forwards provider text as-is and never parses partial args.
    Coexists with ToolCallEvent: this fires during arg generation,
    ToolCallEvent fires when execution begins (authoritative parsed args).
    """

    type: Literal["tool_call_stream"] = "tool_call_stream"
    persist: ClassVar[bool] = False
    tool_call_id: str
    tool_name: str
    args_fragment: str = ""
    is_final: bool = False


class ToolCallResultEvent(WingEvent):
    type: Literal["tool_call_result"] = "tool_call_result"
    # tool Message 的孪生：`tool_result` 是工具**返回的原样**结果。入链 Message 是它经 `tool_result_truncate`
    # 截断后的版本，两者只在「工具自己没截、结果又超限」时才分叉（Bash 边收流边截，事件里已是截断版；
    # 其余工具在全量）。不落盘、没有代码从磁盘读回，事件本身保留给审计与 TUI 直播路径。
    persist: ClassVar[bool] = False
    tool_name: str
    tool_args: dict[str, Any]
    tool_call_id: str
    tool_result: str
    tool_success: bool
    model: str = ""
    tool_media: list[dict]
    """工具结果携带的图片引用（MediaRef.model_dump() 列表）。

    服务直播/前端渲染与 probe 断言；字节不进事件（在 SessionStore）。"""
    duration_ms: int | None = None
    """本次工具执行的时长（毫秒；工具执行器测量）。

    None = 未真实执行——中断时合成的结果（``interrupted``）也走这个事件，
    但它不是一次执行：会话用量账本据此不计数、不计时。"""

    @classmethod
    def from_execution(
        cls,
        tc: ToolCall,
        result: str,
        success: bool,
        model: str,
        session_id: str,
        media: list[MediaRef] | None = None,
        duration_ms: int | None = None,
    ) -> Self:
        return cls(
            session_id=session_id,
            tool_name=tc.name,
            tool_args=tc.arguments,
            tool_call_id=tc.id,
            tool_result=result,
            tool_success=success,
            model=model,
            tool_media=[m.model_dump() for m in (media or [])],
            duration_ms=duration_ms,
        )


class LLMCallMetricsEvent(WingEvent):
    type: Literal["llm_call_metrics"] = "llm_call_metrics"
    # token / 性能字段与 Message.usage 逐字段等价；stop_reason 取带内 usage 帧的已知值（权威值在
    # Message.stop_reason——截断审计的落盘位置）。不落盘；事件本身给 audit_llm_call 表与直播路径的用量提示。
    persist: ClassVar[bool] = False
    model: str = ""
    provider: str = ""
    """本次调用实际使用的 provider 名（池条目的 name）。空串 = 构造方未填。"""
    prompt_tokens: int
    completion_tokens: int
    cached_tokens: int
    first_chunk_rt_ms: float
    tokens_per_sec: float
    stop_reason: str | None = None
    """终止原因（协议原值：end_turn / max_tokens / tool_use / stop / length）。

    仅用于直播路径的用量与截断提示——不落盘（截断审计由 Message.stop_reason
    + Message.usage 唯一承载）。"""
    duration_ms: int = 0
    """本次 LLM 调用从发起到 usage 帧的时长（毫秒；0 = 未测量）。

    ReAct 层测量（含上游流式等待），服务会话用量账本与直播路径——不落盘。"""
    cache_expected_tokens: int | None = None
    """理论可命中的 prompt token 数（缓存账本，缓存账本口径）。

    参照调用存在且前缀延续时的水位；`None` = 无参照（cold / 前缀破碎 / 探针关闭）。
    """
    cache_verdict: str = ""
    """缓存判定（hit / block_granularity / provider_underdelivered /
    prefix_broken / cold / cold_expired）。空串 = 未计算（降级路径 / 探针关闭）。"""
    cache_diverged: str = ""
    """分叉处的段 label（如 `skills:pdf-tools`）。空串 = 本次没有分叉。"""


class LLMCallFinishedEvent(WingEvent):
    """Process-local stop reason from a completed attempt that reported usage."""

    type: Literal["llm_call_finished"] = "llm_call_finished"
    persist: ClassVar[bool] = False
    target: EventTarget = Field(default_factory=lambda: EventTarget(scope="client"))
    stop_reason: str | None = None


#: 用户在提问面板选 Cancel 时前端回写的哨兵内容（提问协议的一部分，不是展示文案）。
#: 各工具自己决定归宿：AskUserQuestion 翻译成取消说明，Bash 确认按「拒绝执行」收场。
#: 哨兵原文不会透传给模型。
ASK_CANCEL_TOKEN = "__wing_ask_cancelled__"

#: 面板对「本题未答」的回写占位（与 Rust 侧 `shared::panels::ask::UNANSWERED_PLACEHOLDER`
#: 同一字面量）：跳过本题 / ACP 回退卡片被取消都落到它。AskUserQuestion 原样透传，
#: Bash 确认把它当拒绝——安全确认只有明确的 `y` 才执行，把「未答」判成答错会重问同一张卡。
UNANSWERED_ANSWER = "(user did not answer)"


class AskOption(BaseModel):
    """提问的一个可选项：label（回写值）+ 可选的长描述。"""

    label: str
    description: str = ""


class AskQuestion(BaseModel):
    """一条提问的形状声明——两个产出方（AskUserQuestion 工具与 Bash 确认）共用。

    ``AskEvent.questions`` 的元素是它的 :meth:`to_wire`：``multiSelect`` 的
    camelCase 是 wire 键。事件字段本身保持 ``list[dict]``（wire 直通，不二次编码）。
    编码选项（``by_alias`` / ``exclude_none``）只此一份——产出方与契约 fixture
    生成共用，改 dump 选项即改真实 wire，门禁随之红。
    """

    model_config = ConfigDict(populate_by_name=True)

    id: str
    header: str = ""
    question: str
    multi_select: bool = Field(default=False, alias="multiSelect")
    options: list[AskOption] = Field(default_factory=list)

    def to_wire(self) -> dict:
        """提问 → ``AskEvent.questions`` 的元素（wire 键，剥 None）。"""
        return self.model_dump(by_alias=True, exclude_none=True)


class AskEvent(WingEvent):
    """一次提问（Bash 危险命令确认与 AskUserQuestion 工具共用同一形状）。

    每条 question 由 :class:`AskQuestion` 声明（id / header（tab 短标签）/
    question / multiSelect / options[{label, description}]）。前端渲染为可交互
    面板，回复文本为 `header: answer` 逐行（多选 = 逗号连接的选项 label 原文；
    确认页 Cancel 发 ``ASK_CANCEL_TOKEN`` 哨兵）。

    **一次 ask 轮次落两条记录**：本类（"当时确实提问了"，waiter 挂着）+
    :class:`AskSettledEvent`（"这次 ask 怎么收场的"，带权威答案）。两者同
    ``tool_call_id``；结算不再往本类上加字段——新字段只出现在新类型上，旧记录
    的形状与含义因此保持不变。
    """

    type: Literal["ask"] = "ask"
    # 关联的工具调用 id。客户端回复时经 post(tool_call_id=...) 定向 resolve
    # 对应的 feedback waiter（并发 ask 场景下区分回复归属）。
    tool_call_id: str = ""
    questions: list[dict]


#: 一次 ask 轮次的**收场方式**（结算态）。刻意不含 `pending`：还没收场的那条就是 :class:`AskEvent` 本身。
#: answered = 用户答了（含 Bash 确认选项不认识）；cancelled = 用户取消（``ASK_CANCEL_TOKEN`` 哨兵）；
#: expired = 等到 ``FEEDBACK_TIMEOUT``；interrupted = 轮次被打断 / waiter 被丢弃。
AskEndState = Literal["answered", "cancelled", "expired", "interrupted"]


class AskSettledEvent(WingEvent):
    """一次 ask 轮次的结算记录（与 :class:`AskEvent` 成对）。

    刻意再带一份 ``questions``：结算记录必须**自包含**——前端只凭这一条就能渲染
    出问题与答案，不必回头找 ``ask`` 记录配对（那等于把耦合换个地方）。
    ``ask`` 记录不被改写（append-only：它是"当时确实提问了"的事实）。
    """

    type: Literal["ask_settled"] = "ask_settled"
    tool_call_id: str = ""
    questions: list[dict]
    # 收场方式（必填；没有 pending，pending 就是 AskEvent）。
    state: AskEndState
    # 用户答复原文（仅 answered 时非 None；逐字，可能含 `header: ` 前缀）。
    # cancelled 的哨兵不外泄，expired / interrupted 没有答复。
    answer: str | None = None


@dataclass(frozen=True)
class TurnCompletion:
    subtype: str
    rounds: int
    input_committed_at: float | None = (
        None  # Monotonic clock after the first input commits.
    )
    duration_seconds: float | None = None


class DoneEvent(WingEvent):
    type: Literal["done"] = "done"
    turn: TurnCompletion | None = Field(default=None, exclude=True)
    """In-process outcome. Worker recovery can emit done without a completed turn."""


class TurnStartedEvent(WingEvent):
    """Agent turn 开始处理。在 ReActLoop.run_turn 入口 emit。

    与 DeliveredEvent 的区别：Delivered 是 transport ack（消息到达后端），
    TurnStarted 是语义信号（agent 开始处理该消息）。
    """

    type: Literal["turn_started"] = "turn_started"


class PendingUserMessage(BaseModel):
    """Projection of one input awaiting commit, shared by live enqueue and sync."""

    origin_request_id: str
    content: str
    media: list[MediaRef]
    sender: MessageSender | None = None
    origin_session_id: str | None = None
    """发送方会话 id（谁发的；None = 本会话自己 / 未知）。只作展示标注，正文没动过。

    嵌套在 `sync_session` 的列表里，`wire_dump` 的**顶层** null 剥除够不到它，所以快照里
    可能是显式 `null`（与 `ToolExecutionTiming` 同口径）；读侧一律按缺席处理。
    """

    # Pydantic uses the model's field schema when the serializer has no return annotation.
    @model_serializer(mode="wrap")
    def _serialize_pending(self, handler: SerializerFunctionWrapHandler):  # noqa: ANN202
        data = handler(self)
        if self.sender is None:
            data.pop("sender", None)
        return data


class UserMessageQueuedEvent(WingEvent, PendingUserMessage):
    type: Literal["user_message_queued"] = "user_message_queued"
    persist: ClassVar[bool] = False


class UserMessageCommittedEvent(WingEvent):
    type: Literal["user_message_committed"] = "user_message_committed"
    persist: ClassVar[bool] = False
    message_uuid: str
    ts: str | None = None
    origin_request_ids: list[str]
    content: str
    media: list[MediaRef]
    sender: MessageSender | None = None
    origin_session_id: str | None = None
    """发送方会话 id（合并批次里来源不一致时为 None，见 ``_commit_user_batch``）。"""


class UserMessagesDroppedEvent(WingEvent):
    type: Literal["user_messages_dropped"] = "user_messages_dropped"
    persist: ClassVar[bool] = False
    origin_request_ids: list[str]


class UserMessageAcceptedEvent(WingEvent):
    """Per-input accounting event after its batch commits."""

    type: Literal["user_message_accepted"] = "user_message_accepted"
    content: str
    origin_request_id: str = ""
    sender: MessageSender | None = None
    origin_session_id: str | None = None
    """发送方会话 id（谁发的；None = 未声明 / 未知）。审计流水保留它；流量聚合按 sender_kind。"""


class DiffContentEvent(WingEvent):
    """工具产生的 diff 内容，前端据此渲染 DiffView。

    tool_call_id 关联产生此 diff 的工具调用（Write/Edit）。
    并发工具调用场景下事件乱序到达，前端据此把 diff 锚定到对应
    ToolCall cell 之后，而非追加到聊天尾部。取自
    agent/tool_executor.current_tool_call_id()（ToolExecutor.execute() 为
    每个 gather task 设置）。

    **载荷是窗口**：Edit 的 old_text/new_text 只携带变更区域
    ± 上下文行（``tools/internal/diff_window.py`` 的 ``DIFF_CONTEXT_LINES``），
    而非整份文件；``replace_all`` 每个匹配位置一条事件（同一 tool_call_id）。
    old_start_line / new_start_line 是窗口首行在各自修订版中的 1 起**绝对行号**
    ——前端据此渲染 gutter 行号与 ``@@`` 头。

    Write / 新建文件保持全量：``old_text=None`` 表示新文件（全绿），此时
    old 侧无行号，old_start_line 无意义（留 1）。
    """

    type: Literal["diff_content"] = "diff_content"
    path: str
    old_text: str | None = None  # None 表示新文件（全绿）
    new_text: str
    old_start_line: int  # 窗口首行在旧修订版中的 1 起绝对行号
    new_start_line: int  # 窗口首行在新修订版中的 1 起绝对行号
    tool_call_id: str


# ── Turn-level events (for stdio / SDK consumers) ──────────────────────
# These coexist with the streaming events above. TUI ignores them;
# stdio frontends consume them to produce Claude-compatible NDJSON output.


#: Message.stop_reason（协议原值）→ Claude 兼容词汇（stdio 帧的契约）。OpenAI 兼容侧的值（stop / length /
#: tool_calls / function_call / content_filter）在这里翻译，Anthropic 原值原样通过；认不出的值交给
#: ``_claude_stop_reason`` 兜底合成，绝不把协议外的词透传给消费者。
_CLAUDE_STOP_REASON: dict[str, str] = {
    # OpenAI 兼容 → Claude 词表
    "stop": "end_turn",
    "length": "max_tokens",
    "tool_calls": "tool_use",
    "function_call": "tool_use",  # 旧版 function calling 的 finish_reason
    "content_filter": "refusal",
    # Anthropic 原值（原样通过）
    "end_turn": "end_turn",
    "max_tokens": "max_tokens",
    "tool_use": "tool_use",
    "stop_sequence": "stop_sequence",
    "pause_turn": "pause_turn",
    "refusal": "refusal",
}


def _claude_stop_reason(msg: Message) -> str:
    """stdio / ACP 消费的终止原因：优先真实值（含 max_tokens 截断），否则合成。

    带 tool_use 块的消息按协议报 ``tool_use``（有工具要执行；旧的合成口径），
    唯一例外是截断——``max_tokens`` + tool_use 块在 Anthropic 侧合法，且编排器
    需要它判断是否续跑。合成（按有无 tool_calls 报 tool_use/end_turn）只作
    兜底：真实值为空或认不出时用——截断被报成 end_turn 会让编排器区分不了。
    """
    mapped = _CLAUDE_STOP_REASON.get(msg.stop_reason or "")
    if msg.tool_calls:
        return "max_tokens" if mapped == "max_tokens" else "tool_use"
    return mapped if mapped is not None else "end_turn"


class AssistantTurnEvent(WingEvent):
    """Turn 级别的 assistant 完整消息（对应 Claude SDKAssistantMessage）。

    在 _call_llm() 返回完整 assistant 消息后、ToolExecutor.execute() 之前 emit。
    content_blocks 格式:
      [{"type": "text", "text": "..."},
       {"type": "tool_use", "id": "call_xxx", "name": "Bash", "input": {...}},
       {"type": "thinking", "thinking": "..."}]
    """

    type: Literal["assistant_turn"] = "assistant_turn"
    persist: ClassVar[bool] = False
    uuid: str = Field(default_factory=lambda: _uuid.uuid4().hex)
    content_blocks: list[dict]
    ts: str | None = None
    model: str = ""
    stop_reason: str | None = None
    usage: dict | None = None

    @classmethod
    def from_message(cls, msg: Message, model: str, session_id: str) -> Self:
        """从完整 assistant Message 构造。"""
        content_blocks: list[dict] = []
        if msg.reasoning_content:
            content_blocks.append(
                {"type": "thinking", "thinking": msg.reasoning_content}
            )
        if msg.content:
            content_blocks.append({"type": "text", "text": msg.content})
        for tc in msg.tool_calls or []:
            content_blocks.append(
                {
                    "type": "tool_use",
                    "id": tc.id,
                    "name": tc.name,
                    "input": tc.arguments,
                }
            )

        return cls(
            session_id=session_id,
            content_blocks=content_blocks,
            ts=msg.ts,
            model=model,
            stop_reason=_claude_stop_reason(msg),
            usage=usage_wire(msg.usage),
        )


class ToolResultTurnEvent(WingEvent):
    """Turn 级别的 tool result（对应 Claude SDKUserMessage tool_result block）。

    在每个工具执行完成后 emit，伴随现有的 ToolCallResultEvent。
    """

    type: Literal["tool_result_turn"] = "tool_result_turn"
    persist: ClassVar[bool] = False
    uuid: str = Field(default_factory=lambda: _uuid.uuid4().hex)
    tool_use_id: str
    tool_name: str
    content: str
    is_error: bool = False
    interrupted: bool | None = None
    """True for a result synthesized to settle a tool call during interruption."""

    @classmethod
    def from_execution(
        cls,
        tc: ToolCall,
        result: str,
        success: bool,
        session_id: str,
        *,
        interrupted: bool = False,
    ) -> Self:
        return cls(
            session_id=session_id,
            tool_use_id=tc.id,
            tool_name=tc.name,
            content=result,
            is_error=not success,
            interrupted=True if interrupted else None,
        )


class TurnResultEvent(WingEvent):
    """整个 agent loop 的最终结果（对应 Claude SDKResultMessage）。

    在整个 agent loop 结束时 emit，位于 DoneEvent 之前。
    subtype: "success" | "error_during_execution" | "error_max_turns"

    保留落盘（duration_ms / num_turns / usage / errors 别处没有，是审计
    字段），但 `result` 字段排除出落盘记录——它是最终 assistant 文本的孪生
    （已由 assistant Message 记录承载）。wire 帧与直播仍携带 result（stdio
    前端消费），仅磁盘记录剥离（disk_exclude）。
    """

    type: Literal["turn_result"] = "turn_result"
    disk_exclude: ClassVar[frozenset[str]] = frozenset({"result"})
    uuid: str = Field(default_factory=lambda: _uuid.uuid4().hex)
    subtype: str = "success"
    is_error: bool = False
    result: str | None = None
    num_turns: int = 0
    duration_ms: int = 0
    usage: dict | None = None
    errors: list[str] = Field(default_factory=list)
