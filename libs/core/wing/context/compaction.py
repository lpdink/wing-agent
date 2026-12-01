# wing/context/compaction.py
"""Compactor — 上下文压缩引擎。

负责判断压缩阈值、计算切割点、执行 LLM 压缩调用，以及压缩节点的正文——由槽位模板
渲染而来（摘要 / 最后一条用户原话 / 读过与改过的文件）。
不管理消息链状态——那是 ContextManager 的职责。
"""

import re
from dataclasses import dataclass, field
from datetime import datetime
from typing import TYPE_CHECKING

from wing.provider.base import ModelProvider
from wing.schema import LLMResponse, LLMUsage, Message, Tool, ToolCall

if TYPE_CHECKING:
    from wing.provider.base import RequestOptions
    from wing.schema import CachePart


@dataclass
class LLMMessagesResult:
    """get_messages_for_llm() 的结构化返回值。

    tools: 本次 LLM 调用应使用的工具列表（声明集快照）。
    Agent 直接将此传给 provider.generate(tools=...)。

    cache_parts: system 侧的分段（缓存账本探针的输入，契约 §1）。由 CM 产出、经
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


class CompactionAborted(RuntimeError):
    """手动压缩在写链前发现窗口已被改动（并发 rewind / 热切工具注入 reminder）。

    这次摘要作废、链未被触碰，调用方可以**原样重试**。网关因此把它映射成 409
    （"等它过去再试"这类可行动结论），而不是 400（参数 / 状态错误）。
    """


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
    保留 role 与 tool_call_id（tool 消息在两条协议里都必须携带它）。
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
    )


COMPACT_PREFIX = "[Compact]"
"""压缩节点正文的固定前缀——fork / rewind / 宿主前端与人工识别都依赖它。"""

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
    """压缩节点的**内容**判据（全仓单点定义）：user + ``[Compact]`` 前缀 + 链根。

    链拓扑上还有一套 ``unzip_last_uuid`` 编码（它同时编码被压缩区间的末端），服务的是
    fork / rewind 候选，不是"这段正文是不是压缩节点"。

    代价：会话**第一条** user 消息同样没有 parent——用户自己以 ``[Compact]`` 开头打字时
    会被当成节点（不进 last-user 槽）。前缀是保留字，这个误判可以接受。
    """
    return (
        message.role == "user"
        and message.parent_uuid is None
        and (message.content or "").startswith(COMPACT_PREFIX)
    )


def parse_last_user_slot(content: str) -> str | None:
    """解析压缩节点正文的 ``<last-user-message>`` 块（继承的唯一来源）。

    定界符包含模板自己补的那对换行（见 `_compact_block`），块内字节**原样**返回——首尾空白
    与缩进都是原话的一部分，跨轮继承因此与首次写入逐字节一致。

    其余块一律不解析：文件清单随本轮区间替换、不继承（见 docs/dev/compaction.md）。
    块缺失 / 内容为空 → ``None``（老节点因此自然退化）。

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
    """区间内最后一条**用户原话**（机器生成的 user 消息不算）。

    两类 user 消息跳过：压缩节点（单轮长任务再压一次时区间首条就是上一轮节点，把它当
    last-user 会把整份摘要抄进槽位、越压越长）与 System Reminder（工具热切换注入的
    schema 清单）。判据按**正文前缀**：它不依赖链根位置，节点哪天不在链根也不会漏。
    正文无文本（纯图 / 纯空白）的同样跳过——没有原话可留。
    """
    for message in reversed(interval):
        if message.role != "user":
            continue
        content = message.content or ""
        if content.startswith((COMPACT_PREFIX, SYSTEM_REMINDER_PREFIX)):
            continue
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


def resolve_context_tokens(
    messages: list[Message], server_tokens: int | None = None
) -> int:
    """当前上下文的 token 数：服务端回传的 prompt_tokens（非零）优先，否则本地估算。

    这是**唯一**口径：压缩阈值与 `context_stats` 的显示数字共用它，否则会出现
    "面板显示没超、却触发了压缩"。
    """
    if server_tokens is not None and server_tokens > 0:
        return server_tokens
    return sum(m.estimate_tokens() for m in messages)


def select_cut(
    messages: list[Message],
    *,
    trust_start: int,
    total_tokens: int,
    keep_recent_tokens: int,
) -> int:
    """按**服务端 usage** 选压缩切点：返回保留区起点下标（0 = 无可压）。

    不变量：切点只落在 ``user`` / ``assistant`` 上（上下文大小已知、工具调用对构造性
    闭合）；候选 ``p(c)`` = c 及之后第一条有 usage 的 assistant 的 ``prompt_tokens``
    （c 在最后一条 assistant 之后时是 ``total``）；取最左的 ``p(c) >= total -
    keep_recent`` 者，即"保留区尽可能大、逼近 keep_recent"。判据全文与已知边界
    （软上界 / 换模型的 tokenizer 漂移）见 ``docs/dev/compaction.md`` §2。

    Args:
        messages: 上下文窗口（``ContextManager.get_context_window()``）。
        trust_start: 窗口里服务端 usage 可信的起点（``ContextManager`` 的信任边界；
            压缩换入 / rewind 之前的 usage 度量的是已经不存在的窗口）。
        total_tokens: 当前上下文大小（信任区间里最后一条 usage）。
        keep_recent_tokens: 目标保留区大小（模型声明）。
    """
    if not messages or total_tokens <= 0:
        return 0
    target = total_tokens - keep_recent_tokens
    # 从右向左扫（保留区起点向左 = 保留区变大），记下最左的合格候选。cursor 恒为
    # "c 处上下文有多大"：c 及之后第一条有 usage 的 assistant 的 prompt_tokens；c 在
    # 最后一条 assistant 之后时就是 total 本身。**不因 cursor 越过 target 而提前退出**
    # ——那要求 usage 沿链单调，而换模型 / 上游截断都会打破它；整窗只有几十条消息，
    # 扫完的代价可以忽略。
    cursor = total_tokens
    choice = 0
    for idx in range(len(messages) - 1, -1, -1):
        if idx < trust_start:
            break
        msg = messages[idx]
        if (
            msg.role == "assistant"
            and msg.usage is not None
            and msg.usage.prompt_tokens > 0
        ):
            cursor = msg.usage.prompt_tokens
        # 候选只能落在 user / assistant 上：两者都是"上下文大小已知、且不破坏配对"
        # 的位置（保留区以 assistant 开头合法、由序列化层合并相邻同角色；以 tool
        # 开头会让 tool_result 变成孤儿）。
        if idx == 0 or msg.role not in ("user", "assistant"):
            continue
        if cursor >= target:
            choice = idx
    return choice


class Compactor:
    """上下文压缩引擎。

    双阈值模型：
      - compact_window_tokens = context_window_tokens - keep_recent_tokens
      - Early trigger: tokens >= compact_window_tokens → 后台异步压缩
      - Apply:         tokens >= context_window_tokens → 换入预计算结果

    切点见模块级 `select_cut`（服务端 usage 锚定）与 `_calc_cut_idx`（无服务端
    数字时的估算兜底）。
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

    # ── 阈值判断 ────────────────────────────────

    def need_early_trigger(
        self, messages: list[Message], server_tokens: int | None = None
    ) -> bool:
        """判断是否应启动后台异步压缩。

        当 tokens >= compact_window_tokens 时触发。
        """
        return (
            resolve_context_tokens(messages, server_tokens)
            >= self.compact_window_tokens
        )

    def need_apply_compact(
        self, messages: list[Message], server_tokens: int | None = None
    ) -> bool:
        """判断是否应将预计算的压缩结果换入消息链。

        当 tokens >= context_window_tokens 时触发。
        """
        return (
            resolve_context_tokens(messages, server_tokens)
            >= self.context_window_tokens
        )

    # ── 压缩执行 ────────────────────────────────

    def _extract_compact_result(self, text: str) -> str:
        pattern = rf"<{_COMPACT_SUMMARY_TAG}>(.*?)</{_COMPACT_SUMMARY_TAG}>"
        if match := re.search(pattern, text, re.DOTALL):
            return match.group(1).strip()
        raise RuntimeError("can't extract summary")

    def pick_cut(
        self,
        messages: list[Message],
        *,
        trust_start: int,
        server_tokens: int | None,
    ) -> int:
        """自动压缩的切点（保留区起点下标；0 = 本轮压不掉任何东西）。

        服务端 usage 可用时走 `select_cut`（与触发同源）；整条信任区间都没有可信
        usage 时退回本地估算——"末尾那条还没被回答的 user 消息不得进摘要"只在估算
        路径上需要显式剔除，服务端路径的候选位置本就要求"该处上下文大小已知"。
        """
        if server_tokens is not None:
            return select_cut(
                messages,
                trust_start=trust_start,
                total_tokens=server_tokens,
                keep_recent_tokens=self.keep_recent_tokens,
            )
        head = messages[:-1] if messages and messages[-1].role == "user" else messages
        return self._calc_cut_idx(head)

    def _calc_cut_idx(self, messages: list[Message]) -> int:
        """**兜底**切点：没有任何可信的服务端 usage 时才走这里。

        从头部开始累积本地估算的 token，超过 compact_window_tokens 时停止，然后通过
        `_find_safe_cut_idx` 补齐工具调用对。口径与 `need_early_trigger` 的估算兜底
        一致（两边都拿不到服务端数字时才同时生效），因此不会出现"触发用服务端、
        切点用估算"的混单位。已知偏差：message 估算不含 system + tools 声明
        （窗口阈值含），切点会偏深——这正是主路径改用 `select_cut` 的原因。
        """
        if not messages:
            return 0

        cut_idx = 0
        tokens = 0
        for i, msg in enumerate(messages):
            cut_idx = i + 1
            tokens += msg.estimate_tokens()
            if tokens >= self.compact_window_tokens:
                break

        return self._find_safe_cut_idx(messages, cut_idx)

    def _find_safe_cut_idx(self, messages: list[Message], cut_idx: int) -> int:
        """确保工具调用对完整：向后扩展直到所有 pending tool calls 闭合。"""
        # Phase 1: 扫描窗口内，收集未闭合的 tool calls
        pending = set()
        for msg in messages[:cut_idx]:
            if msg.role == "assistant" and msg.tool_calls:
                pending.update(tc.id for tc in msg.tool_calls)
            elif msg.role == "tool" and msg.tool_call_id in pending:
                pending.discard(msg.tool_call_id)

        if not pending:
            return cut_idx

        # Phase 2: 向后扩展，直到闭合所有 pending
        for i, msg in enumerate(messages[cut_idx:], start=cut_idx):
            if msg.role == "tool" and msg.tool_call_id in pending:
                pending.discard(msg.tool_call_id)
                if not pending:
                    return i + 1

        return len(messages)

    async def do_compact(
        self,
        full_messages: list[Message],
        model: str,
        model_provider: ModelProvider,
        tools: list | None = None,
        instruction: str | None = None,
        options: "RequestOptions | None" = None,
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
        # 压缩请求纯文本：剥离消息里的媒体引用（浅拷贝，原链消息零改动——
        # model_copy 不写 uuid/parent_uuid，也不携带 media 字节）。摘要目标是
        # 文本，连占位都不需要；图片引用留在原消息里，会话继续可用。
        # 纯图消息（content 为空、内容全在 media）不能以空 content 出现在请求里
        # （部分 OpenAI 兼容网关直接 400）——换成短标记（见 `_for_summary`）。
        request_messages = [_for_summary(m) for m in full_messages]
        messages = request_messages + [Message(role="user", content=prompt)]

        # 消费完整（非流式路径只产出一个响应）：不 break——被 break 放弃的
        # 生成器要到 finalizer 才收尾，provider 的在途计数（退场「排空即关」
        # 的依据）会白挂一程。
        response = None
        async for item in model_provider.generate(
            messages, model, tools=tools, stream=False, options=options
        ):
            response = item

        if response is None:
            response = LLMResponse(content="")

        summary = strip_compact_tags(
            self._extract_compact_result(response.content or "")
        ).strip()
        interval = [m for m in full_messages if m.role != "system"]

        return LLMResponse(
            content=build_compact_node(interval, summary),
            usage=response.usage,
            reasoning_content=response.reasoning_content,
        )
