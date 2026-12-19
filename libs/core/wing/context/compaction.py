# wing/context/compaction.py
"""Compactor — 上下文压缩引擎。

负责判断压缩阈值、计算切割点、执行 LLM 压缩调用，以及压缩节点的正文——由槽位模板
渲染而来（摘要 / 最后一条用户原话 / 读过与改过的文件）。
不管理消息链状态——那是 ContextManager 的职责。
"""

import re
from collections.abc import Callable
from dataclasses import dataclass, field
from datetime import datetime
from enum import StrEnum
from sys import getsizeof
from typing import TYPE_CHECKING, Literal
from uuid import NAMESPACE_OID, uuid5

from wing.common.logger import log
from wing.provider.base import ModelProvider
from wing.schema import (
    NON_USER_TEXT_SENDERS,
    LLMResponse,
    LLMUsage,
    Message,
    Tool,
    ToolCall,
)

if TYPE_CHECKING:
    from wing.provider.base import RequestOptions
    from wing.schema import CachePart


@dataclass
class LLMMessagesResult:
    """get_messages_for_llm() 的结构化返回值。

    tools: 本次 LLM 调用应使用的工具列表（声明集快照）。
    Agent 直接将此传给 provider.generate(tools=...)。

    cache_parts: system 侧的分段（缓存账本探针的输入，契约）。由 CM 产出、经
    ``RequestOptions.cache_parts`` 交给 provider 与 wire 侧分段合并成完整段列表。
    无探针时为空元组（不产生任何额外计算）。
    """

    messages: list[Message]
    tools: list[Tool]
    cache_parts: tuple["CachePart", ...] = ()


@dataclass
class PendingCompact:
    """预计算的压缩结果，等待 apply 到消息链。

    start_uuid / end_uuid 用于 UUID 自校验：apply 时在当前活跃链中查找，
    找不到则说明链已被修改（rewind / 手动 compact），自动丢弃。
    """

    compact_content: str
    start_uuid: str
    end_uuid: str
    usage: LLMUsage | None = None
    timestamp: str = field(default_factory=lambda: datetime.now().isoformat())

    @property
    def node_uuid(self) -> str:
        """Stable across hydration even when the applied candidate's aux survives."""
        return str(
            uuid5(
                NAMESPACE_OID,
                f"wing.compact/{self.start_uuid}/{self.end_uuid}/{self.timestamp}",
            )
        )


class CompactionAborted(RuntimeError):
    """手动压缩无法继续，消息链未变，调用方可以重试。网关映射为 409。"""


class CompactionGenerationError(RuntimeError):
    def __init__(self, outcome: Literal["no_response", "missing_tags"]) -> None:
        super().__init__("can't extract summary")
        self.outcome = outcome


class CompactOutputFormat(StrEnum):
    MISSING_TAGS = "missing_tags"
    EMPTY_SUMMARY = "empty_summary"
    TOOL_ATTEMPTED = "tool_attempted"
    NONCANONICAL = "noncanonical"
    VALID = "valid"


COMPACT_IMAGE_MARKER = "[image message]"
"""纯图消息（content 为空、媒体被剥离）在**压缩请求**里的替代文本。

压缩请求剥离媒体引用（摘要目标是文本），但不能因此出现空 content 的 user 消息
——部分 OpenAI 兼容网关对空 content 直接 400，压缩整轮失败（长会话里图片一多
就再也压不动）。短标记保留"该位置有一条只有图片的用户消息"这一事实，原链消息
零改动。
"""


def _for_summary(message: Message) -> Message:
    """把一条消息投影进压缩请求：剥离媒体引用；纯图消息换成短标记。

    无媒体的消息原样返回（同一个对象——请求路径只读）；有媒体的浅拷贝，
    原链消息（含 uuid / media）零改动。``content`` 为空且有 media 的消息
    （user 贴图；正常链路 tool 消息恒有文本）重建为等价消息：正文换成短标记、
    保留 role、tool_call_id 与发送方元数据。
    """
    if not message.media:
        return message
    if message.content:
        return message.model_copy(update={"media": None})
    return Message(
        role=message.role,
        content=COMPACT_IMAGE_MARKER,
        tool_call_id=message.tool_call_id,
        origin_session_id=message.origin_session_id,
        sender=message.sender,
    )


COMPACT_PREFIX = "[Compact]"
"""压缩节点正文的固定渲染前缀。"""

SYSTEM_REMINDER_PREFIX = "[System Reminder]"
"""运行期注入的 user 消息前缀（工具热切换，见 `ContextManager.on_tools_changed`）。

它 `role="user"` 地进链，但正文是工具 schema 一类的机器文本，不是用户原话。
"""

_COMPACT_SUMMARY_TAG = "summary"
_COMPACT_LAST_USER_TAG = "last-user-message"
_COMPACT_READ_FILES_TAG = "read-files"
_COMPACT_MODIFIED_FILES_TAG = "modified-files"

_COMPACT_TAGS = (
    _COMPACT_SUMMARY_TAG,
    _COMPACT_LAST_USER_TAG,
    _COMPACT_READ_FILES_TAG,
    _COMPACT_MODIFIED_FILES_TAG,
)
"""摘要嵌入前剥掉的标签：`<summary>`（输出契约）与本模板的三个块。"""

_COMPACT_TAG_PATTERN = re.compile(rf"</?(?:{'|'.join(_COMPACT_TAGS)})(?:\s[^<>]*)?/?>")

_FILE_OP_TOOLS = frozenset({"Read", "Write", "Edit"})
"""计入文件清单的工具。ReadImage / Glob / Grep / Bash 不算——它们不表示"动过这个文件"。"""

_MODIFYING_TOOLS = frozenset({"Write", "Edit"})
"""改动文件的工具（其余都是只读）——读改互斥里 modified 优先的依据。"""


@dataclass(frozen=True)
class FileOps:
    """压缩区间内的文件事实（模板的两个文件槽位，按"最近触碰在前"排好）。"""

    read: tuple[str, ...] = ()
    modified: tuple[str, ...] = ()


def is_compact_node(message: Message) -> bool:
    """按发送方种类识别压缩节点。"""
    return message.sender == "compaction"


def parse_last_user_slot(content: str) -> str | None:
    """解析压缩节点正文的 ``<last-user-message>`` 块（继承的唯一来源）。

    定界符包含模板自己补的那对换行（见 `_compact_block`），块内字节**原样**返回——首尾空白
    与缩进都是原话的一部分，跨轮继承因此与首次写入逐字节一致。

    其余块一律不解析：文件清单随本轮区间替换、不继承。
    块缺失 / 内容为空 → ``None``。

    止于**最后一个**闭合标签（贪婪）：原话里行首出现 ``</last-user-message>`` 时，
    非贪婪首次匹配会在那里截断，而截断值会被后续每一轮继续继承（永久扩散）。
    """
    match = re.search(
        rf"<{_COMPACT_LAST_USER_TAG}>\n(.*)\n</{_COMPACT_LAST_USER_TAG}>",
        content,
        re.DOTALL,
    )
    if match is None:
        return None
    return match.group(1) or None


def strip_compact_tags(text: str) -> str:
    """剥掉标签（摘要先过这里再嵌入：模型复述标签会污染下一轮的解析与前端渲染）。"""
    for tag in _COMPACT_TAGS:
        text = text.replace(f"<{tag}>", "").replace(f"</{tag}>", "")
    return text


def collect_file_ops(messages: list[Message]) -> FileOps:
    """从压缩区间里抽"读过 / 改过哪些文件"。

    来源只有 ``tool_success is True`` 的 tool 消息（失败与未执行的调用不算：它们没有
    让那个文件发生任何事）；工具名与 ``path`` 按 ``tool_call_id`` 回查 assistant 的
    ``tool_calls``。``path`` 原样保留（不绝对化、不归一）——它是模型写下的事实，
    换 workspace 之后仍然可读。

    读改互斥：同一路径被 ``Write`` / ``Edit`` 过就只进 modified（之后的 ``Read``
    不降级）。两个列表各自去重，都按**最后一次触碰**倒序（最近在前）。
    """
    calls: dict[str, ToolCall] = {}
    for message in messages:
        if message.role == "assistant":
            for call in message.tool_calls or ():
                calls[call.id] = call

    # path → "read" / "modified"，插入序即"最后触碰序"（重新触碰时先 pop 再插）。
    kinds: dict[str, str] = {}
    for message in messages:
        if message.role != "tool" or message.tool_success is not True:
            continue
        call = calls.get(message.tool_call_id or "")
        if call is None or call.name not in _FILE_OP_TOOLS:
            continue
        path = call.arguments.get("path")
        if not isinstance(path, str) or not path.strip():
            continue
        previous = kinds.pop(path, "read")
        kinds[path] = "modified" if call.name in _MODIFYING_TOOLS else previous

    recent = tuple(reversed(kinds))
    return FileOps(
        read=tuple(path for path in recent if kinds[path] == "read"),
        modified=tuple(path for path in recent if kinds[path] == "modified"),
    )


def render_compact_node(summary: str, last_user: str | None, files: FileOps) -> str:
    """模板渲染：``[Compact]`` 摘要 + 三个可选块（**空槽整块省略**，不是空标签）。

    块顺序固定：last-user → read-files → modified-files，块之间一个空行。
    """
    blocks = [f"{COMPACT_PREFIX} {summary}"]
    if last_user:
        blocks.append(_compact_block(_COMPACT_LAST_USER_TAG, last_user))
    if files.read:
        blocks.append(_compact_block(_COMPACT_READ_FILES_TAG, "\n".join(files.read)))
    if files.modified:
        blocks.append(
            _compact_block(_COMPACT_MODIFIED_FILES_TAG, "\n".join(files.modified))
        )
    return "\n\n".join(blocks)


def _compact_block(tag: str, body: str) -> str:
    return f"<{tag}>\n{body}\n</{tag}>"


def _last_user_text(interval: list[Message]) -> str | None:
    """区间内最后一条可入槽的原话，按发送方及正文是否有文本筛选。

    user、agent 与缺失 sender 的旧记录可入槽。跳过唤醒、系统提醒、压缩节点
    与异源合并批（mixed 可能混有机器文本）。
    """
    for message in reversed(interval):
        if message.role != "user" or message.sender in NON_USER_TEXT_SENDERS:
            continue
        content = message.content or ""
        if content.strip():
            return content
    return None


def build_compact_node(interval: list[Message], summary: str) -> str:
    """压缩节点的完整正文（压缩区间 + 本轮摘要）。

    ``interval`` 是压缩区间**不含 system** 的消息序列（`do_compact` 负责过滤）：槽位只看
    区间里发生过什么。last-user 槽的继承只可能来自区间**第一条**——压缩节点恒为链根，
    换入 / 手动压缩 / fork / 冷加载都让它成为根。区间里有原话时替换、没有时沿用同名块。
    """
    previous = interval[0] if interval and is_compact_node(interval[0]) else None
    inherited = (
        parse_last_user_slot(previous.content or "") if previous is not None else None
    )
    return render_compact_node(
        summary,
        _last_user_text(interval) or inherited,
        collect_file_ops(interval),
    )


def pick_cut(messages: list[Message], *, measured_end: int | None) -> int:
    """自动压缩的切点（保留区起点下标；0 = 无可压）。

    ``measured_end`` 是触发所用的服务端口径覆盖到的消息条数——也就是携带那条
    ``prompt_tokens`` 的 assistant 的窗口下标。它的度量只覆盖**它之前**的窗口：不含它
    自己的 reasoning / content / tool_calls，也不含其后的工具结果与本轮输入。压缩区间
    严格取它之前，多压一条就超出了这次测量的边界——压缩请求会比"被上游接受过的那份
    前缀"更大，换入后的保留区也随之被那段吃掉。

    ``measured_end is None``：一条可信 usage 都没有（阈值按本地估算）——估算覆盖整个
    窗口，切点取整窗末端；末尾那条 user 消息除外（本轮输入，原话留在链上，节点正文的
    last-user 槽取的是区间内最后一条原话，不覆盖它）。
    """
    if measured_end is not None:
        return measured_end
    head = messages[:-1] if messages and messages[-1].role == "user" else messages
    return len(head)


def resolve_context_tokens(
    messages: list[Message], server_tokens: int | None = None
) -> int:
    """当前上下文的 token 数：服务端回传的 prompt_tokens（非零）优先，否则本地估算。

    这是**唯一**口径：early 触发（`need_early_trigger`）与 `context_stats` 的显示数字
    共用它，否则会出现"面板显示没超、却触发了压缩"。换入判定另取
    `max(服务端口径, 本地估算(prospective))`——服务端口径量不到这一轮新增的输入 /
    工具结果，见 `ContextManager._try_apply_pending_compact`。
    """
    return _resolve_context_tokens(messages, server_tokens, _estimate_window)


def _estimate_window(messages: list[Message]) -> int:
    return sum(m.estimate_tokens() for m in messages)


def _resolve_context_tokens(
    messages: list[Message],
    server_tokens: int | None,
    estimate_window: Callable[[list[Message]], int],
) -> int:
    if server_tokens is not None and server_tokens > 0:
        return server_tokens
    return estimate_window(messages)


_TEXT_ESTIMATE_MIN_CHARS = 256
_TEXT_ESTIMATE_MAX_ENTRIES = 128
_TEXT_ESTIMATE_MAX_BYTES = 512 * 1024


class Compactor:
    """上下文压缩引擎。

    双阈值模型：
      - compact_window_tokens = context_window_tokens - keep_recent_tokens
      - Early trigger: tokens >= compact_window_tokens → 后台异步压缩
      - Apply:         tokens >= context_window_tokens → 换入预计算结果

    阈值判断的 `tokens` 走 `context_tokens`（服务端 usage 优先）；Apply 的**决策**在
    `ContextManager._try_apply_pending_compact` 里另取 `max(服务端口径, 本地估算
    (prospective))`——服务端口径量不到这一轮新增的输入 / 工具结果。

    换入只能替换被摘要过的区间：切点由模块级 `pick_cut` 给出（触发那次测量覆盖的前缀），
    换入时保留区 = 触发之后新增的那段。
    """

    # 本 PROMPT 取自 https://github.com/browser-use/agent-sdk（五段式续作摘要模板）。
    _COMPACT_PROMPT_BODY = """You have been working on the task described above but have not yet completed it. Write a continuation summary that will allow you (or another instance of yourself) to resume work efficiently in a future context window where the conversation history will be replaced with this summary. Your summary should be structured, concise, and actionable. Include:

    1. Task Overview
    The user's core request and success criteria
    Any clarifications or constraints they specified

    2. Current State
    What has been completed so far
    Files created, modified, or analyzed (with paths if relevant)
    Key outputs or artifacts produced

    3. Important Discoveries
    Technical constraints or requirements uncovered
    Decisions made and their rationale
    Errors encountered and how they resolved
    What approaches were tried that didn't work (and why)

    4. Next Steps
    Specific actions needed to complete the task
    Any blockers or open questions to resolve
    Priority order if multiple steps remain

    5. Context to Preserve
    User preferences or style requirements
    Domain-specific details that aren't obvious
    Any promises made to the user

    Be concise but complete - err on the side of including information that would prevent duplicate work or repeated mistakes. Write in a way that enables immediate resumption of the task."""

    # 禁令在前，侧重指令居中，<summary> 格式约束保持末位——提取是硬契约，格式失守
    # 即整次压缩报废。
    _COMPACT_PROMPT_TOOL_BAN = """## CRITICAL: DO NOT call any tools or functions.
    ## DO NOT execute any tool calls.
    ## Any tool calls in your response will be SILENTLY IGNORED.

    """

    _COMPACT_PROMPT_FORMAT = """

    Wrap your summary in <summary></summary> tags.

    ## Your entire response must be ONLY the summary wrapped in <summary> tags."""

    def __init__(
        self,
        context_window_tokens: int,
        keep_recent_tokens: int,
    ) -> None:
        self._text_estimates: dict[tuple[str, str], int] = {}
        self.set_window(context_window_tokens, keep_recent_tokens)

    def set_window(self, context_window_tokens: int, keep_recent_tokens: int) -> None:
        """设置双阈值（构造期与运行期切换模型共用）。

        先校验后赋值：非法组合 raise 且状态零变化（调用方的切换不留半截）。
        """
        if context_window_tokens <= keep_recent_tokens:
            raise ValueError("context_window_tokens must > keep_recent_tokens")
        self.context_window_tokens = context_window_tokens
        self.keep_recent_tokens = keep_recent_tokens
        self.compact_window_tokens = context_window_tokens - keep_recent_tokens

    def copy(self) -> "Compactor":
        """独立副本——每个会话持有自己的阈值（换模型只改本会话）。"""
        return Compactor(self.context_window_tokens, self.keep_recent_tokens)

    def context_tokens(
        self, messages: list[Message], server_tokens: int | None = None
    ) -> int:
        return _resolve_context_tokens(messages, server_tokens, self._estimate_window)

    def _estimate_window(self, messages: list[Message]) -> int:
        previous = self._text_estimates
        current: dict[tuple[str, str], int] = {}
        retained_bytes = 0

        def estimate(message: Message) -> int:
            nonlocal retained_bytes
            key = Message.text_estimate_key(message, _TEXT_ESTIMATE_MIN_CHARS)
            if key is None:
                return message.estimate_tokens()

            tokens = current.get(key)
            if tokens is not None:
                return tokens
            tokens = previous.get(key)
            if tokens is None:
                tokens = message.estimate_tokens()

            if len(current) < _TEXT_ESTIMATE_MAX_ENTRIES:
                text = key[1]
                size = getsizeof(text)
                if not text.isascii():
                    # Serializers can attach a UTF-8 buffer to a Unicode string.
                    size += 4 * len(text) + 1
                if retained_bytes + size <= _TEXT_ESTIMATE_MAX_BYTES:
                    current[key] = tokens
                    retained_bytes += size
            return tokens

        total = sum(map(estimate, messages))
        # Keep only inputs from this scan. Earlier entries remain usable throughout
        # the scan even when the new window exceeds the cache capacity.
        self._text_estimates = current
        return total

    # ── 阈值判断 ────────────────────────────────

    def need_early_trigger(
        self, messages: list[Message], server_tokens: int | None = None
    ) -> bool:
        """判断是否应启动后台异步压缩。

        当 tokens >= compact_window_tokens 时触发。
        """
        return (
            self.context_tokens(messages, server_tokens) >= self.compact_window_tokens
        )

    def need_apply_compact(
        self, messages: list[Message], server_tokens: int | None = None
    ) -> bool:
        """判断是否应将预计算的压缩结果换入消息链。

        当 tokens >= context_window_tokens 时触发。`tokens` 走 `context_tokens`：
        服务端口径优先（server-wins）。生产换入判定因此不走这里——服务端口径量不到
        这一轮新增的输入 / 工具结果，组装期另取 `max(服务端口径, 本地估算
        (prospective))`（见 `ContextManager._try_apply_pending_compact`）。
        """
        return (
            self.context_tokens(messages, server_tokens) >= self.context_window_tokens
        )

    # ── 压缩执行 ────────────────────────────────

    def _extract_compact_result(
        self, response: LLMResponse
    ) -> tuple[str, CompactOutputFormat]:
        text = (response.content or "").strip()
        pattern = rf"<{_COMPACT_SUMMARY_TAG}>(.*?)</{_COMPACT_SUMMARY_TAG}>"
        match = re.search(pattern, text, re.DOTALL)
        if match is None:
            return "", CompactOutputFormat.MISSING_TAGS

        body = match.group(1).strip()
        summary = strip_compact_tags(body).strip()
        if not summary:
            return summary, CompactOutputFormat.EMPTY_SUMMARY
        if response.tool_attempted or response.tool_calls or response.tool_call_deltas:
            return summary, CompactOutputFormat.TOOL_ATTEMPTED
        if match.span() != (0, len(text)) or _COMPACT_TAG_PATTERN.search(body):
            return summary, CompactOutputFormat.NONCANONICAL
        return summary, CompactOutputFormat.VALID

    async def do_compact(
        self,
        full_messages: list[Message],
        model: str,
        model_provider: ModelProvider,
        tools: list | None = None,
        instruction: str | None = None,
        options: "RequestOptions | None" = None,
        *,
        on_usage: Callable[[LLMUsage], None] | None = None,
        on_output: Callable[[CompactOutputFormat], None] | None = None,
        on_provider_error: Callable[[], None] | None = None,
    ) -> LLMResponse:
        """执行压缩。

        full_messages 是完整上下文（system + 压缩区间），
        与主 agent 调用 LLM 的前缀完全一致（含 tools），从而最大化缓存命中率。

        prompt（BAN + BODY [+ 指令块] + FORMAT）被追加为最后一条 user message。
        工具调用在响应中被静默忽略。

        返回值的 content 是**完整的节点正文**（模板渲染，见 `build_compact_node`）：
        自动压缩与手动压缩都用它，节点形状因此天然一致。槽位全部从 full_messages
        现场推导——last-user 取区间内最后一条用户原话（跳过压缩节点与 System Reminder），
        没有则沿用上一节点的同名块；文件清单只取本区间。

        options 是调用方注入的会话级参数（session id 保持与主调用同一
        prompt cache key；thinking / effort 开关与主调用同口径）——provider
        无状态化后不再有「实例自带会话状态」可言，compact 请求的缓存亲和
        与开关一致性全靠它。

        ``on_usage`` 和 ``on_output`` 在取得最终响应后各同步调用一次，即使 Provider 收尾时
        失败或被取消。``on_provider_error`` 仅在消费 Provider 迭代器抛出普通异常时调用。
        回调抛出普通异常只记日志。

        instruction 是用户通过 /compact <侧重> 下发的压缩侧重指令
        （仅手动压缩传入；后台自动压缩不带）。条件渲染：存在则插入
        BODY 与 FORMAT 之间——指令只声明 summary content 范围内的
        优先级，<summary> 标签与格式约束保持末位 recency
        （_extract_compact_result 强提取标签，格式失守即整次压缩报废）。
        缺省或纯空白指令省略整个侧重块。
        """
        instruction_block = ""
        if instruction and instruction.strip():
            instruction_block = (
                "\n\n    ## Additional instruction from the user "
                "(highest priority for summary content):\n    "
                f"{instruction.strip()}"
            )
        prompt = (
            self._COMPACT_PROMPT_TOOL_BAN
            + self._COMPACT_PROMPT_BODY
            + instruction_block
            + self._COMPACT_PROMPT_FORMAT
        )
        # 压缩请求纯文本：剥离消息里的媒体引用（浅拷贝，原链消息零改动——model_copy 不写 uuid/parent_uuid，
        # 也不携带 media 字节）。纯图消息（content 为空）不能以空 content 出现在请求里（部分 OpenAI 兼容网关
        # 直接 400）——换成短标记（见 `_for_summary`）。
        request_messages = [_for_summary(m) for m in full_messages]
        messages = request_messages + [Message(role="user", content=prompt)]

        # 消费完整（非流式路径只产出一个响应）：不 break——被 break 放弃的
        # 生成器要到 finalizer 才收尾，provider 的在途计数（退场「排空即关」
        # 的依据）会白挂一程。
        response = None
        try:
            async for item in model_provider.generate(
                messages, model, tools=tools, stream=False, options=options
            ):
                response = item
        except Exception:
            if on_provider_error is not None:
                try:
                    on_provider_error()
                except Exception:
                    log.exception("Compaction provider error callback failed")
            raise
        finally:
            if response is not None:
                if on_usage is not None:
                    try:
                        on_usage(response.usage)
                    except Exception:
                        log.exception("Compaction usage callback failed")
                summary, output_format = self._extract_compact_result(response)
                if on_output is not None:
                    try:
                        on_output(output_format)
                    except Exception:
                        log.exception("Compaction output callback failed")

        if response is None:
            raise CompactionGenerationError("no_response")
        if output_format == CompactOutputFormat.MISSING_TAGS:
            raise CompactionGenerationError("missing_tags")
        interval = [m for m in full_messages if m.role != "system"]

        return LLMResponse(
            content=build_compact_node(interval, summary),
            usage=response.usage,
            reasoning_content=response.reasoning_content,
        )
