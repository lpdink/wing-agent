# wing/context/manager.py
import asyncio
import json
import uuid
from collections.abc import Callable, Sequence
from dataclasses import replace
from functools import partial
from pathlib import Path
from time import perf_counter
from typing import TYPE_CHECKING, Literal

from wing.chain import TrackedList
from wing.common.logger import log
from wing.provider.base import ModelProvider
from wing.schema import (
    CacheObservation,
    CachePart,
    CacheProbe,
    ChainNode,
    LLMResponse,
    LLMUsage,
    Message,
    Tool,
)
from wing.schema.cache import (
    PURPOSE_COMPACT,
    SYSTEM_APPEND,
    SYSTEM_BASE,
    rules_label,
    skills_label,
)
from wing.telemetry.registry import registry
from wing.telemetry.usage import record_provider_tokens

from .cache_ledger import CacheLedger
from .compaction import (
    SYSTEM_REMINDER_PREFIX,
    CompactOutputFormat,
    CompactionAborted,
    CompactionGenerationError,
    Compactor,
    LLMMessagesResult,
    PendingCompact,
    pick_cut,
    resolve_context_tokens,
)
from .resources import (
    append_prompt,
    collect_skill_sources,
    load_context_resources,
    project_resource_declarations,
    render_skills_info,
    render_system_prompt,
    resolve_resource_workspace,
    skill_block,
)
from .snapshot import RequestSnapshot

if TYPE_CHECKING:
    from wing.context.tool_execution import ToolExecutionRecovery
    from wing.event import WingEvent
    from wing.provider.base import RequestOptions


_compactions = registry.counter(
    "wing_compactions_total", "Compaction outcomes", ("mode", "outcome")
)
_compaction_started = registry.counter(
    "wing_compaction_started_total", "Compaction generations started", ("mode",)
)
_compaction_generation = registry.counter(
    "wing_compaction_generation_total",
    "Compaction generation outcomes",
    ("mode", "outcome"),
)
_compaction_output = registry.counter(
    "wing_compaction_output_total", "Compaction response formats", ("mode", "format")
)
for _mode in ("manual", "auto"):
    for _format in CompactOutputFormat:
        _compaction_output.inc(0, mode=_mode, format=_format)
_compaction_duration = registry.histogram(
    "wing_compaction_duration_seconds", "Time spent in compaction calls", ("mode",)
)
_compaction_tokens = registry.counter(
    "wing_compaction_tokens_total", "Tokens used by compaction calls", ("mode", "kind")
)


def _record_compaction_tokens(mode: str, usage: LLMUsage) -> None:
    for kind, tokens in (
        ("prompt", usage.prompt_tokens),
        ("completion", usage.completion_tokens),
    ):
        record_provider_tokens(_compaction_tokens, tokens, mode=mode, kind=kind)


class ContextManager:
    def __init__(
        self,
        session_id: str,
        messages: TrackedList[ChainNode],
        system_prompt: str,
        compactor: Compactor,
        skills_patterns: list[str] | None = None,
        rules_patterns: list[str] | None = None,
        workspace: str | None = None,
    ) -> None:
        """
        Args:
            session_id: Session 标识符（只读，不用于生成或路径计算）
            messages: TrackedList 混合链（Message + 事件节点，外部创建）
            system_prompt: 系统提示词
            compactor: 压缩助手原型（必填；本 CM 持有**独立副本**——模板 / 兄弟会话
                共享同一个 Compactor 对象，换模型改写阈值必须只影响本会话）
            skills_patterns: Skills glob 模式列表
            rules_patterns: Rules glob 模式列表
            workspace: 工作目录，相对路径的 patterns 基于此解析
        """
        self.compactor = compactor.copy() if compactor is not None else None
        self.setin_system_prompt = system_prompt

        self._session_id = session_id
        self._messages = messages
        self.on_history_refresh: Callable[[], None] | None = None
        self.on_background_compaction_failure: Callable[[], None] | None = None
        self._workspace = resolve_resource_workspace(workspace)

        self._skills_patterns = skills_patterns or []
        self._rules_patterns = rules_patterns or []

        self._load_resources()
        # 会话级持久状态（metadata.append_system_prompt）：Session 构造时恢复、
        # create/update 后落盘——丢失会让系统提示词变化，碎掉 KV cache 前缀。
        self.append_system_prompt: str = ""

        # ── 异步 compact 状态 ──────────────────────
        self._pending_compact_task: asyncio.Task[None] | None = None
        self._pending_compact_result = self._load_pending_compact()
        self._reported_background_compaction_failure = False
        # 已就「悬空的 usage 边界」告警过的 uuid（同一个边界只报一次日志）。
        self._usage_trust_warned: str | None = None

        # ── 工具声明集（LLM 可见视图）──────────────
        # 由 on_tools_changed() 管理。冻结策略：链非空时不动（保护 KV prefix cache），
        # compaction 时自动同步（cache 已碎）。Agent 不持有此状态。
        self._declared_tools: list[Tool] = []
        # 显式标志区分「未初始化」和「合法为空」。声明集**有意不持久化**：resume 重建 agent 时新 CM 走 init
        # 路径（_declared_initialized=False）直接采用当前可执行集，不会误触热切换注入 reminder。代价是「热切换
        # 工具后又重启」会改变 tools 声明（前缀碎裂一次）——已知限制，先按最简单语义处理。
        self._declared_initialized: bool = False

    @property
    def id(self) -> str:
        """当前 session 的标识符。"""
        return self._session_id

    @property
    def skills_patterns(self) -> list[str]:
        """Skills glob 模式列表（构造时固化；副本，外部改动不回写）。"""
        return list(self._skills_patterns)

    @property
    def rules_patterns(self) -> list[str]:
        """Rules glob 模式列表（构造时固化；副本，外部改动不回写）。"""
        return list(self._rules_patterns)

    @property
    def workspace(self) -> Path | None:
        """当前工作目录（相对 patterns 的解析基准；None = 未设置）。"""
        return self._workspace

    @property
    def context_window_tokens(self) -> int:
        """当前模型的上下文窗口上限（token）；无 compactor = 0。

        0 是对外语义（前端据此判断是否显示占比），所以没有 compactor 时不给
        一个编造的默认值。`runtime` 的两处 `ContextStatsEvent`、本轮统计与
        `get_status` 都读它。
        """
        return self.compactor.context_window_tokens if self.compactor else 0

    def set_workspace(self, workspace: Path | None) -> None:
        """替换工作目录解析基准（唯一入口）。

        只替换路径字段——已缓存的 rules/skills 不重载（与既有语义一致：
        改 workspace 后需重建会话才重新加载）。
        """
        self._workspace = workspace

    @property
    def system_prompt(self) -> Message:
        """构造完整系统提示词，按顺序拼接：system_prompt + append + rules + skills"""
        return Message(
            role="system",
            content=render_system_prompt(
                self.setin_system_prompt,
                self.append_system_prompt,
                self._rules_prompt,
                self._skills_prompt,
            ),
        )

    def append_to_system_prompt(self, text: str) -> None:
        """追加系统提示词片段——append_system_prompt 的唯一写入入口。

        hook（如 workspace_env_inject 注入环境信息）与 AgentOverride
        共用本入口；多片段按追加顺序以换行连接，结果整体随会话持久化。
        空串忽略（None 语义的字符串形态）。

        约定：**写入端规范化（strip / 丢弃空串），还原端原样赋值**（Session
        直接把持久化值写回 `append_system_prompt`）——还原必须逐字节，不能再
        规整一次，否则落盘值与请求前缀会漂移。新增写入入口请同样走本方法。
        """
        self.append_system_prompt = append_prompt(self.append_system_prompt, text)

    # ── 工具声明集管理 ─────────────────────────────

    def reset_declared_tools(self) -> None:
        """把声明集复位为「未初始化」——resume / fork 重建 agent 专用。

        声明集不持久化：重建后它必须**跟随可执行集**（on_tools_changed 的
        init 冷路径直接设置），而不是被当作热切换冻结并注入 System Reminder
        ——那会往重建后的链里塞一条重启前不存在的 reminder 消息，前缀与
        重启前不同（KV cache 碎裂）。
        """
        self._declared_initialized = False

    def on_tools_changed(self, new_tools: list[Tool]) -> None:
        """工具集变更通知——由 Agent.set_tools() 调用。

        策略：
        - 首次初始化（_declared_tools 为空）→ 直接设置（无论链状态）
        - 链为空（无 user/assistant 消息）→ 冷切换：直接更新声明集
        - 链非空 → 热切换：冻结声明集，注入 System Reminder

        Compaction 时声明集自动同步（见 get_messages_for_llm 内部）。
        """
        sorted_new = sorted(new_tools, key=lambda t: t.effective_llm_name)

        if not self._declared_initialized or self._chain_is_empty():
            self._declared_tools = sorted_new
            self._declared_initialized = True
        else:
            old_set = {
                (t.namespace, t.effective_llm_name) for t in self._declared_tools
            }
            new_set = {(t.namespace, t.effective_llm_name) for t in new_tools}
            removed = old_set - new_set
            added = new_set - old_set
            if removed or added:
                self._inject_tool_change_reminder(removed, added, new_tools)

    def _chain_is_empty(self) -> bool:
        """活跃链中是否存在 user 或 assistant 消息（事件节点不计）。"""
        for node in self._messages.active_chain:
            if isinstance(node, Message) and node.role in ("user", "assistant"):
                return False
        return True

    def _inject_tool_change_reminder(
        self,
        removed: set[tuple[str, str]],
        added: set[tuple[str, str]],
        current_tools: list[Tool],
    ) -> None:
        """向 context chain 追加 System Reminder，告知模型工具变更。"""
        lines: list[str] = [
            f"{SYSTEM_REMINDER_PREFIX} Your available tools have changed.",
            "",
        ]

        if removed:
            details = [f"{name} (namespace: {ns})" for ns, name in sorted(removed)]
            lines.append(f"Removed: {', '.join(details)}")

        if added:
            details = [f"{name} (namespace: {ns})" for ns, name in sorted(added)]
            lines.append(f"Added: {', '.join(details)}")

        lines.append("")
        lines.append("Available tools (full schema):")
        lines.append("<tools>")
        for tool in sorted(current_tools, key=lambda t: t.effective_llm_name):
            lines.append(json.dumps(tool.to_openai(), ensure_ascii=False))
        lines.append("</tools>")

        lines.append("")
        lines.append(
            "The tools listed in the system prompt above may be outdated.\n"
            "Use ONLY the tools listed in this reminder going forward.\n"
            "If you attempt to call a removed tool, you will receive an error."
        )

        self.add_message(
            Message(role="user", content="\n".join(lines), sender="system")
        )

    def _sync_declared_tools(self, current_tools: list[Tool]) -> None:
        """Compaction 后同步声明集。"""
        self._declared_tools = sorted(current_tools, key=lambda t: t.effective_llm_name)

    def reload_skills_and_rules(self) -> None:
        """重新加载 skills 和 rules，用于 /reload 命令。"""
        self._load_resources()

    def _load_resources(self) -> None:
        resources = load_context_resources(
            self._skills_patterns, self._rules_patterns, self._workspace
        )
        self._rule_files = resources.rule_files
        self._rules_prompt = resources.rules_prompt
        self._rules_files = resources.rule_paths
        self._skills_cache = resources.skills
        self._skills_prompt = resources.skills_prompt
        # skills 的 `src`（path/mtime/size）加载时采集一次，热路径不再 stat。
        self._skill_sources = collect_skill_sources(self._skills_cache)

    # ── 缓存账本（探针只观察，绝不改写请求）─────────

    def cache_system_parts(self) -> list[CachePart]:
        """system 侧分段（契约）：base / append / rules:<path> / skills:<name>。

        顺序即它们拼进系统提示的顺序；`src` 取自加载期快照——本方法在每次 LLM 调用的
        热路径上跑，只做 sha256，**不碰文件系统**。
        """
        parts: list[CachePart] = []
        if self.setin_system_prompt:
            parts.append(CachePart.text(SYSTEM_BASE, self.setin_system_prompt))
        if self.append_system_prompt:
            parts.append(CachePart.text(SYSTEM_APPEND, self.append_system_prompt))
        for rule in self._rule_files:
            parts.append(
                CachePart.text(
                    rules_label(rule.path),
                    f"{rule.path}\n\n{rule.content}",
                    rule.source(),
                )
            )
        for name, skill in self._skills_cache.items():
            parts.append(
                CachePart.text(
                    skills_label(name),
                    skill_block(skill),
                    self._skill_sources.get(name),
                )
            )
        return parts

    def _cache_parts_for(
        self, options: "RequestOptions | None"
    ) -> tuple[CachePart, ...]:
        """探针开启时才计算 system 侧分段（关闭 = 零额外计算，请求体与今天一致）。

        分段计算失败按「没有分段」降级（WARNING）：探针是观察面，绝不能因为它把
        模型调用打断。
        """
        if options is None or options.cache_probe is None:
            return ()
        try:
            return tuple(self.cache_system_parts())
        except Exception as e:
            log.warning(
                f"Cache segment computation failed (session={self._session_id}): {e}"
            )
            return ()

    def compact_options(
        self, options: "RequestOptions | None"
    ) -> "RequestOptions | None":
        """压缩调用的 options：**自己的**探针 + system 侧分段。

        压缩是**另一次** LLM 调用，而 `provider` 对探针是覆盖式写入
        （`CacheProbe.set_segments`）。与主调用共享 options 的对象关系在增量压缩
        触发时才出现（`get_messages_for_llm` 拿到的正是主调用的 options），共用一个
        探针会让主调用的账本行与直播字段记成压缩请求的段列表。探针关闭时原样返回。
        """
        if options is None or options.cache_probe is None:
            return options
        return replace(
            options,
            cache_probe=CacheProbe(),
            cache_parts=self._cache_parts_for(options),
        )

    def snapshot(
        self,
        options: "RequestOptions | None" = None,
        *,
        window: Sequence[Message] | None = None,
        cache_parts: tuple[CachePart, ...] | None = None,
    ) -> RequestSnapshot:
        """请求前缀的冻结快照——**同步、只读**（唯一构造点）。

        主调用（`get_messages_for_llm`）与旁路调用（`wing.aside`）共用本方法：两条
        路径的 messages / tools / system 侧分段因此不可能漂移。

        不触发压缩、不应用 pending compact、不写链——旁路永远看「已提交的窗口」；
        下一次主调用若会先应用压缩，那是主调用的事。同一个 tick 内取完所有字段
        （无 await），因此拿到的是一致快照。

        已知的第二处前缀拼装：压缩请求（`Compactor.do_compact` 的 `full_context`）
        自己拼 `system + 区间`，因为它要的是**子前缀**。将来接入旁路机制时改成
        「取本快照再截断到某个 uuid」，那时它才会进入这条唯一的构造点。

        Args:
            options: 会话级调用参数；探针关闭（或 None）时 `cache_parts` 为空元组
                （零额外计算）。显式给了 `cache_parts` 时不看它。
            window: 活跃窗口的显式视图（调用方已持有）；None 取当前窗口。
            cache_parts: 显式 system 侧分段；None 按 options 现算。
        """
        parts = self._cache_parts_for(options) if cache_parts is None else cache_parts
        messages = self.get_context_window() if window is None else window
        return RequestSnapshot(
            messages=(self.system_prompt, *messages),
            tools=tuple(self._declared_tools),
            cache_parts=tuple(parts),
        )

    async def observe_cache_call(
        self,
        probe: CacheProbe | None,
        *,
        purpose: str,
        model: str,
        provider: str,
        prompt: int,
        cached: int,
        advance_head: bool = True,
    ) -> CacheObservation | None:
        """把一个已完成调用的探针结果记进缓存账本（best-effort，永不抛）。

        返回本次调用的归因（理论命中 / verdict / 分叉点），供 `llm_call_metrics`
        直播字段直接透传——账本记录与直播字段因此永远同源。旁路调用（aside）
        传 ``advance_head=False``：它要记账（这是「旁路也命中缓存」的唯一证据面），
        但它是叶子、不是请求链的一节——不推进 head，下一次主调用才拿得到正确的
        分叉对照。

        走线程池：记账是「查参照 → 判定 → 插一行 + 存一份段列表 → 环形裁剪」的一小串
        SQL，都在同一个写事务里；但不该让任何一次 SQLite 等锁（`busy_timeout` 是秒级）
        挂在事件循环上——同一条流上还有别的会话的帧要发。
        """
        if probe is None or not probe.segments:
            return None
        return await asyncio.to_thread(
            CacheLedger(self._session_id).record,
            probe.segments,
            purpose=purpose,
            model=model,
            provider=provider,
            prompt=prompt,
            cached=cached,
            advance_head=advance_head,
        )

    async def _record_compact_call(
        self,
        options: "RequestOptions | None",
        usage: LLMUsage | None,
        *,
        model: str,
        provider: str,
    ) -> None:
        """压缩调用同样进账本（`purpose="compact"`，缓存账本口径）。

        无 usage 的压缩响应（服务端没回带内 usage）不记——账本不发明 token 数。
        """
        if options is None or usage is None:
            return
        await self.observe_cache_call(
            options.cache_probe,
            purpose=PURPOSE_COMPACT,
            model=model,
            provider=provider,
            prompt=usage.prompt_tokens,
            cached=usage.cached_tokens,
        )

    def get_resource_declarations(self) -> tuple[list[str], list[str]]:
        """返回已加载的技能名称与规则文件路径。"""
        return project_resource_declarations(self._skills_cache, self._rules_files)

    def get_skills_info(self) -> str:
        """返回 skills/rules 信息，用于 /skills 命令显示。"""
        return render_skills_info(
            self._skills_patterns,
            self._skills_cache,
            self._rules_patterns,
            self._rules_files,
        )

    async def get_messages_for_llm(
        self,
        model: str,
        model_provider: ModelProvider,
        current_tools: Callable[[], list[Tool]],
        options: "RequestOptions | None" = None,
        *,
        compaction_applied: bool = False,
    ) -> LLMMessagesResult:
        """Get messages ready for LLM API call.

        异步 compact 三步流程（无同步 fallback）：
        1. 有 pending result + tokens >= context_window_tokens → 尝试 apply
        2. 有 running task → 本次沿用旧窗口
        3. tokens >= compact_window_tokens → 启动后台 compact task

        Returns:
            LLMMessagesResult(messages, tools)——tools 为本次调用应使用的声明集。

        Args:
            model: 主 model 名称（触发 compact 时透传给 provider）。
            model_provider: ModelProvider 实例（仅后台 compact 消费——主调用由调用方在发送时刻重新
                解析）。
            current_tools: 零参 callable，返回 Agent 当前可执行工具。compact sync 在 await 结束后
                求值，避免并发切换导致过期快照。
            options: 会话级调用参数（缓存亲和 session id / 开关）——compact 请求与主调用保持同一
                prompt cache key 与开关口径。
        """
        cache_parts = self._cache_parts_for(options)

        def result(window: list[Message]) -> LLMMessagesResult:
            """本次调用的输入快照（系统提示词 + 窗口 + 声明集 + 分段）——唯一构造点。

            经 `snapshot()` 成型（旁路调用 `wing.aside` 走同一个方法）：两条路径的
            前缀因此结构性同源，而不是靠纪律同步。
            """
            snap = self.snapshot(cache_parts=cache_parts, window=window)
            return LLMMessagesResult(
                list(snap.messages),
                tools=list(snap.tools),
                cache_parts=snap.cache_parts,
            )

        if not self.compactor or compaction_applied:
            return result(self.get_context_window())

        msgs = self.get_context_window()
        anchor = self._usage_anchor()
        server_tokens = None if anchor is None else anchor[1]

        # ── Step 1: 有预计算结果？尝试 apply ──
        if self._pending_compact_result is not None:
            if self._try_apply_pending_compact(msgs, server_tokens, current_tools):
                self.publish_history_refresh()
                return result(self.get_context_window())
            if self._pending_compact_result is not None:
                return result(msgs)

        # ── Step 2: task 还在跑？ ──
        if self._pending_compact_task is not None:
            if self._pending_compact_task.done():
                self._pending_compact_task = None
            else:
                return result(msgs)

        # ── Step 3: 该触发 early compact 了？ ──
        if self.compactor.need_early_trigger(msgs, server_tokens):
            self._start_background_compact(
                msgs,
                model,
                model_provider,
                options,
                measured_end=None if anchor is None else anchor[0],
            )

        return result(msgs)

    def append_with_pending_compact(
        self, message: Message, current_tools: Callable[[], list[Tool]]
    ) -> bool:
        """Append the input with a ready compaction when this request reaches the threshold."""
        if self._pending_compact_result is None:
            return False
        messages = self.get_context_window()
        server_tokens = self._last_prompt_tokens()
        return self._try_apply_pending_compact(
            messages, server_tokens, current_tools, next_message=message
        )

    def _try_apply_pending_compact(
        self,
        messages: list[Message],
        server_tokens: int | None,
        current_tools: Callable[[], list[Tool]],
        *,
        next_message: Message | None = None,
    ) -> bool:
        # 先验快照、再判阈值：区间已不在活跃链上（rewind 改过链）就当场丢弃——它永远
        # 不会再换入，而"有 pending 就提前返回"的组装路径会挡住后续的 early 压缩。
        end_idx = self._verify_snapshot_valid(messages)
        if end_idx is None:
            if not self._discard_pending_compact():
                self._report_background_compaction_failure()
            return False
        prospective = (
            [*messages, next_message] if next_message is not None else messages
        )
        if self.compactor is None or not self.compactor.need_apply_compact(
            prospective, server_tokens
        ):
            return False
        tools = current_tools()
        self._apply_pending_compact(messages, end_idx, next_message=next_message)
        self._sync_declared_tools(tools)
        return True

    def publish_history_refresh(self) -> None:
        if self.on_history_refresh is not None:
            self.on_history_refresh()

    # ── 异步 compact 内部方法 ─────────────────────

    async def _run_compaction(
        self,
        mode: Literal["auto", "manual"],
        full_context: list[Message],
        model: str,
        model_provider: ModelProvider,
        tools: list[Tool],
        options: "RequestOptions | None",
        *,
        instruction: str | None = None,
    ) -> LLMResponse:
        compactor = self.compactor
        if compactor is None:
            raise RuntimeError("compactor not configured")
        outcome = "internal_error"

        def provider_failed() -> None:
            nonlocal outcome
            outcome = "provider_error"

        def record_output(output_format: CompactOutputFormat) -> None:
            _compaction_output.inc(mode=mode, format=output_format)

        _compaction_started.inc(mode=mode)
        started = perf_counter()
        try:
            response = await compactor.do_compact(
                full_context,
                model,
                model_provider,
                tools=tools,
                instruction=instruction,
                options=options,
                on_usage=partial(_record_compaction_tokens, mode),
                on_output=record_output,
                on_provider_error=provider_failed,
            )
        except CompactionGenerationError as e:
            outcome = e.outcome
            raise
        except asyncio.CancelledError:
            outcome = "cancelled"
            raise
        else:
            outcome = "generated"
            return response
        finally:
            _compaction_generation.inc(mode=mode, outcome=outcome)
            _compaction_duration.observe(perf_counter() - started, mode=mode)

    def _start_background_compact(
        self,
        msgs: list[Message],
        model: str,
        model_provider: ModelProvider,
        options: "RequestOptions | None",
        *,
        measured_end: int | None,
    ) -> None:
        """启动后台异步 compact task（切点判据见 `compaction.pick_cut`）。"""
        cut_idx = pick_cut(msgs, measured_end=measured_end)
        if cut_idx == 0:
            return

        start_uuid: str = msgs[0].uuid  # ty: ignore[invalid-assignment]
        end_uuid: str = msgs[cut_idx - 1].uuid  # ty: ignore[invalid-assignment]
        full_context = [self.system_prompt] + msgs[:cut_idx]
        # 使用声明集——与主调用 prefix 一致，最大化缓存命中
        compact_tools = list(self._declared_tools)

        async def _run() -> None:
            try:
                compact_options = self.compact_options(options)
                response = await self._run_compaction(
                    "auto",
                    full_context,
                    model,
                    model_provider,
                    compact_tools,
                    compact_options,
                )
                await self._record_compact_call(
                    compact_options,
                    response.usage,
                    model=model,
                    provider=getattr(model_provider, "name", ""),
                )
                if self._pending_compact_task is not asyncio.current_task():
                    _compactions.inc(mode="auto", outcome="discarded")
                    return
                result = PendingCompact(
                    compact_content=response.content or "",
                    start_uuid=start_uuid,
                    end_uuid=end_uuid,
                    usage=response.usage,
                )
                self._persist_pending_compact(result)
                self._pending_compact_result = result
            except asyncio.CancelledError:
                _compactions.inc(mode="auto", outcome="cancelled")
                raise
            except Exception as e:
                _compactions.inc(mode="auto", outcome="failed")
                # 异常类型 + traceback：`str(KeyError)` 只有一个键名，定位不到行。
                log.warning(
                    f"Background compact failed: {type(e).__name__}: {e}",
                    exc_info=True,
                )
                self._report_background_compaction_failure()
            else:
                self._reported_background_compaction_failure = False
                log.info(f"Background compact done: {start_uuid[:8]}..{end_uuid[:8]}")

        self._pending_compact_task = asyncio.create_task(_run())

    def _report_background_compaction_failure(self) -> None:
        if not self._reported_background_compaction_failure:
            self._reported_background_compaction_failure = True
            if self.on_background_compaction_failure is not None:
                self.on_background_compaction_failure()

    def _verify_snapshot_valid(self, msgs: list[Message]) -> int | None:
        """校验 pending compact 的 start/end UUID 仍在当前消息列表里。

        返回 compact 区间**末消息**的下标（apply 的插入点），UUID 对不上
        （rewind / 手动 compact 改过链）返回 None。start 也参与校验——区间
        必须完整存在且有序，但它不参与换入（摘要节点用 unzip_last_uuid
        编码区间，插入点由 end 决定）。
        """
        pc = self._pending_compact_result
        if pc is None:
            return None

        start_idx = None
        end_idx = None
        for i, msg in enumerate(msgs):
            if msg.uuid == pc.start_uuid:
                start_idx = i
            if msg.uuid == pc.end_uuid:
                end_idx = i

        if start_idx is not None and end_idx is not None and start_idx <= end_idx:
            return end_idx
        return None

    def _apply_pending_compact(
        self, msgs: list[Message], end_idx: int, *, next_message: Message | None = None
    ) -> None:
        """将预计算的 compact 结果换入消息链。

        摘要节点取代 msgs[:end_idx+1]（区间起点由它的 unzip_last_uuid
        编码），relink msgs[end_idx+1 :]。

        同时维护 usage 边界（见 `_usage_trust_start`）：换入把「压缩前窗口」的
        usage 留在链上（保留区整条复制、`usage` 随行），所以摘要节点声明本次换入
        的信任起点（换入时刻的链尖）；保留区自带的边界随 relink 重映射（保留区里的
        rewind 回退行），指到被压缩区间的清掉——照抄旧 uuid 会指向离链的节点。
        """
        pc = self._pending_compact_result
        if pc is None:
            raise RuntimeError("apply called without pending compact result")

        try:
            self._write_pending_compact(pc, msgs, end_idx, next_message)
        except Exception:
            # A failed append leaves no node in memory. Keep the candidate for the next attempt.
            if self._messages.find(pc.node_uuid) is not None:
                _compactions.inc(mode="auto", outcome="failed")
                self._clear_pending_compact()
            raise
        _compactions.inc(mode="auto", outcome="applied")
        self._clear_pending_compact()

    def _write_pending_compact(
        self,
        pc: PendingCompact,
        msgs: list[Message],
        end_idx: int,
        next_message: Message | None,
    ) -> None:
        compact_node = Message(
            role="user",
            sender="compaction",
            content=pc.compact_content,
            parent_uuid=None,
            unzip_last_uuid=pc.end_uuid,
            uuid=pc.node_uuid,
        )

        tail = msgs[end_idx + 1 :]
        relink_tail: list[Message] = []
        prev_uuid: str | None = compact_node.uuid
        for msg in tail:
            # 整条复制（只换链坐标）：tail 是"未被压缩的保留区"，除 uuid/parent_uuid 外的一切字段都是原消息的
            # 事实。手抄字段清单会随 schema 漂移——`stop_reason` / `media` 就这样被静默丢掉过。
            relinked = msg.model_copy(
                update={"uuid": str(uuid.uuid4()), "parent_uuid": prev_uuid}
            )
            relink_tail.append(relinked)
            prev_uuid = relinked.uuid

        # 整条复制会把保留区自带的窗口边界一起带走（rewind 回退行的自指边界）：复制行换了 uuid，边界必须跟着
        # 重映射——照抄旧值就指向离链的节点，读侧一条都不采信，此后落链的真实 usage 全部失效。指到被压缩
        # 区间的边界一律清掉（那段窗口已经不存在了）。
        relinked_uuids: dict[str, str] = {}
        for msg, copy in zip(tail, relink_tail):
            if msg.uuid is not None and copy.uuid is not None:
                relinked_uuids[msg.uuid] = copy.uuid
        for copy in relink_tail:
            boundary = copy.usage_boundary_uuid
            if boundary is not None:
                copy.usage_boundary_uuid = relinked_uuids.get(boundary)

        # 本次换入的窗口边界 = 换入时刻的链尖：这批保留区（以及它们之前的一切）携带的 usage 度量的是**压缩前**
        # 窗口（含已被摘要掉的 head），下一轮真实 usage 落链之前不得当作当前 context 大小。
        if next_message is not None:
            next_message.uuid = str(uuid.uuid4())
            next_message.parent_uuid = prev_uuid
            relink_tail.append(next_message)
            prev_uuid = next_message.uuid
        assert prev_uuid is not None
        compact_node.usage_boundary_uuid = prev_uuid

        self._messages.extend_detached([compact_node, *relink_tail])
        self._messages.set_tip(prev_uuid)

    def _clear_pending_compact(self) -> None:
        self._pending_compact_task = None
        self._pending_compact_result = None
        self._delete_pending_compact()

    def _discard_pending_compact(self) -> bool:
        """Cancel generation and confirm that a ready candidate is no longer recoverable."""
        task = self._pending_compact_task
        self._pending_compact_task = None
        if task is not None and not task.done():
            task.cancel()
        pending = self._pending_compact_result
        if pending is None:
            return True

        key = self._PENDING_COMPACT_AUX_KEY
        if not self._messages.delete_aux(key):
            # Replace the recoverable payload in the same slot if unlink fails.
            try:
                confirmed = self._messages.write_aux(
                    key, {"discarded": pending.node_uuid}
                )
            except Exception as e:
                log.warning(f"Failed to invalidate pending compaction: {e}")
                return False
            if not confirmed:
                log.warning("Pending compaction invalidation was not confirmed")
                return False

        self._pending_compact_result = None
        _compactions.inc(mode="auto", outcome="discarded")
        return True

    async def do_manual_compact(
        self,
        model: str,
        model_provider: ModelProvider,
        current_tools: Callable[[], list[Tool]],
        instruction: str | None = None,
        options: "RequestOptions | None" = None,
    ) -> tuple[int, int]:
        """手动压缩上下文。

        丢弃 pending async compact，对当前消息链执行同步压缩，将压缩结果写入消息链。Compact 打破
        prefix cache，完成后自动同步声明集为 current_tools()（await 后求值，避免并发切换导致过期
        快照）。

        Args:
            model: 主 model 名称
            model_provider: ModelProvider 实例
            current_tools: 零参 callable，返回 Agent 当前可执行工具
            instruction: 用户下发的压缩侧重指令（/compact <侧重>），透传给 Compactor

        Returns:
            (original_tokens, compressed_tokens)

        Raises:
            RuntimeError: 未配置 compactor 或压缩失败
        """
        if not self.compactor:
            raise RuntimeError("compactor not configured")

        # An explicit manual request can generate from the system prompt alone.
        if not self._discard_pending_compact():
            raise CompactionAborted(
                "could not confirm pending compaction discard; retry"
            )
        msgs = self.get_context_window()
        full_context = [self.system_prompt] + msgs

        compact_options = self.compact_options(options)
        try:
            compacted = await self._run_compaction(
                "manual",
                full_context,
                model,
                model_provider,
                list(self._declared_tools),
                compact_options,
                instruction=instruction,
            )
            await self._record_compact_call(
                compact_options,
                compacted.usage,
                model=model,
                provider=getattr(model_provider, "name", ""),
            )

            # 快照 ⇄ 现在的窗口必须一致：压缩期间任何改链动作（rewind / 未来的新入口）
            # 都会被下面这个 `set_tip` 静默覆盖。不一致就整次放弃——绝不落半份摘要。
            if [m.uuid for m in self.get_context_window()] != [m.uuid for m in msgs]:
                raise CompactionAborted(
                    "session chain changed during compaction; retry"
                )

            last_compressed_uuid = msgs[-1].uuid if msgs else None
            compact_node = Message(
                role="user",
                sender="compaction",
                content=compacted.content or "",
                parent_uuid=None,
                unzip_last_uuid=last_compressed_uuid,
            )
            compact_node.uuid = uuid.uuid4().hex
            # 与自动压缩 apply / rewind 同一条规则：窗口重置到哪个节点，边界就写在哪个
            # 节点上（读侧因此不必为每条写入路径特判）。
            compact_node.usage_boundary_uuid = compact_node.uuid

            self._messages.append_detached(compact_node)
            self._messages.set_tip(compact_node.uuid)
        except CompactionAborted:
            _compactions.inc(mode="manual", outcome="discarded")
            raise
        except asyncio.CancelledError:
            _compactions.inc(mode="manual", outcome="cancelled")
            raise
        except Exception:
            _compactions.inc(mode="manual", outcome="failed")
            raise
        else:
            _compactions.inc(mode="manual", outcome="applied")

        # Compact 打破 prefix cache——同步声明集（await 后求值）
        self._sync_declared_tools(current_tools())

        return compacted.usage.prompt_tokens, compacted.usage.completion_tokens

    # ── Pending compact 持久化 ────────────────────
    # 经由 MessageLog 的 aux kv 通道（key="pending_compact"），
    # 与消息日志同生命周期，CM 不感知任何存储介质细节。

    _PENDING_COMPACT_AUX_KEY = "pending_compact"

    def _persist_pending_compact(self, result: PendingCompact) -> None:
        """持久化 pending compact（经 MessageLog aux 通道）。"""
        data = {
            "compact_content": result.compact_content,
            "start_uuid": result.start_uuid,
            "end_uuid": result.end_uuid,
            "usage": result.usage.model_dump() if result.usage else None,
            "timestamp": result.timestamp,
        }
        try:
            if not self._messages.write_aux(self._PENDING_COMPACT_AUX_KEY, data):
                log.warning("Pending compaction persistence was not confirmed")
        except Exception as e:
            log.warning(f"Failed to persist pending compact: {e}")

    def _load_pending_compact(self) -> PendingCompact | None:
        """恢复 pending compact（经 MessageLog aux 通道）。

        损坏数据由 MessageLog 后端丢弃（返回 None）。
        """
        data = self._messages.read_aux(self._PENDING_COMPACT_AUX_KEY)
        if data is None:
            return None
        try:
            if data.get("discarded"):
                self._delete_pending_compact()
                return None
            usage = None
            if data.get("usage"):
                usage = LLMUsage(**data["usage"])
            pending = PendingCompact(
                compact_content=data["compact_content"],
                start_uuid=data["start_uuid"],
                end_uuid=data["end_uuid"],
                usage=usage,
                timestamp=data.get("timestamp", ""),
            )
        except Exception as e:
            log.warning(f"Failed to load pending compact, deleting: {e}")
            self._delete_pending_compact()
            return None
        # The append is durable before aux cleanup. A matching node already owns the result.
        if self._messages.find(pending.node_uuid) is not None:
            self._delete_pending_compact()
            return None
        return pending

    def _delete_pending_compact(self) -> None:
        if not self._messages.delete_aux(self._PENDING_COMPACT_AUX_KEY):
            log.warning("Pending compaction aux remains after cleanup")

    def add_message(self, message: Message) -> None:
        self._messages.append(message)

    def add_messages(self, messages: list[Message]) -> None:
        self._messages.extend(iter(messages))

    def append_event(self, event: "WingEvent") -> None:
        """将事件节点追加进混合链（即时落盘，唯一持久化入口）。

        事件与 Message 同链：uuid/parent_uuid 由 TrackedList 填充，
        记录级判别靠 role="event"。调用方（AgentEventSink / runtime）负责
        仅对 persist=true 的事件调用本方法——persist=false 的瞬态事件只
        广播、不落盘、不缓冲。
        """
        self._messages.append(event)

    def append_events(self, events: list["WingEvent"]) -> None:
        """将一批事件作为一个 history 写入批次追加。"""
        from wing.context.tool_execution import (
            ToolExecutionHistoryError,
            lifecycle_key,
            lifecycle_payload,
        )
        from wing.event import ToolExecutionFinishedEvent, ToolExecutionStartedEvent

        lifecycle_errors = tuple(
            error
            for error in self._messages.load_errors
            if "tool_execution_started" in error or "tool_execution_finished" in error
        )
        if lifecycle_errors:
            raise ToolExecutionHistoryError(
                "unreadable lifecycle records: " + "; ".join(lifecycle_errors)
            )
        for event in events:
            if isinstance(event, ToolExecutionStartedEvent) and (
                not event.tool_call_id or not event.tool_name
            ):
                raise ToolExecutionHistoryError(
                    "lifecycle start requires non-empty call id and name"
                )
            if isinstance(event, ToolExecutionFinishedEvent) and not event.tool_call_id:
                raise ToolExecutionHistoryError(
                    "lifecycle finish requires non-empty call id"
                )
        existing: dict[tuple[str, str], tuple[object, ...]] = {}
        started_ids: set[str] = set()
        for node in self._messages.all_items():
            if not isinstance(
                node, (ToolExecutionStartedEvent, ToolExecutionFinishedEvent)
            ):
                continue
            key = lifecycle_key(node)
            if isinstance(node, ToolExecutionStartedEvent):
                started_ids.add(node.tool_call_id)
            if key in existing:
                raise ToolExecutionHistoryError(f"duplicate lifecycle key: {key!r}")
            existing[key] = lifecycle_payload(node)

        batch_keys: set[tuple[str, str]] = set()
        batch_started = {
            event.tool_call_id
            for event in events
            if isinstance(event, ToolExecutionStartedEvent)
        }
        missing = {
            event.tool_call_id
            for event in events
            if isinstance(event, ToolExecutionFinishedEvent)
            and event.tool_call_id not in started_ids | batch_started
        }
        if missing:
            raise ToolExecutionHistoryError(
                f"finished fact has no started fact: {', '.join(sorted(missing))}"
            )

        new_events: list[ChainNode] = []
        for event in events:
            if not isinstance(
                event, (ToolExecutionStartedEvent, ToolExecutionFinishedEvent)
            ):
                new_events.append(event)
                continue
            key = lifecycle_key(event)
            payload = lifecycle_payload(event)
            if key in batch_keys:
                raise ToolExecutionHistoryError(f"duplicate lifecycle key: {key!r}")
            batch_keys.add(key)
            previous = existing.get(key)
            if previous is not None:
                if previous != payload:
                    raise ToolExecutionHistoryError(
                        f"conflicting lifecycle payload: {key!r}"
                    )
                continue
            new_events.append(event)
            existing[key] = payload
        self._messages.extend(new_events)
        self.tool_execution_recovery()

    def tool_execution_recovery(self) -> list["ToolExecutionRecovery"]:
        """读取全部历史中的工具生命周期事实并返回内部恢复分类。"""
        from wing.context.tool_execution import (
            ToolExecutionHistoryError,
            classify_tool_execution,
        )

        lifecycle_errors = tuple(
            error
            for error in self._messages.load_errors
            if "tool_execution_started" in error or "tool_execution_finished" in error
        )
        if lifecycle_errors:
            raise ToolExecutionHistoryError(
                "unreadable lifecycle records: " + "; ".join(lifecycle_errors)
            )
        active_chain = self._messages.active_chain
        return classify_tool_execution(active_chain, tool_message_nodes=active_chain)

    def _last_prompt_tokens(self) -> int | None:
        """服务端回传的真实 context 大小（信任区间里最后一条 assistant 的 usage）。

        这是压缩两个阈值的唯一数字（`need_early_trigger` / `need_apply_compact`），与
        `context_stats` 同一口径；没有可信 usage 时返回 None（调用方退回本地估算）。
        """
        anchor = self._usage_anchor()
        return None if anchor is None else anchor[1]

    def _usage_anchor(self) -> tuple[int, int] | None:
        """信任区间里最后一条可信 usage：``(窗口下标, prompt_tokens)``。

        事件节点不计；只采信**能证明度量在当前窗口上**的 usage（见 `_usage_trust_start`）。

        下标是那条 assistant 消息自己：它的 `prompt_tokens` 度量的是**它之前**的窗口，
        不含它自己的 reasoning / content / tool_calls，也不含其后的工具结果。压缩切点
        因此取这个下标（`pick_cut` 的 `measured_end`）——阈值与切点必须是同一次测量。
        """
        chain = self._messages
        start = self._usage_trust_start(chain)
        if start is None:
            return None
        anchor: tuple[int, int] | None = None
        window_index = 0
        for position, node in enumerate(chain):
            if not isinstance(node, Message):
                continue
            if (
                position >= start
                and node.role == "assistant"
                and node.usage is not None
                and node.usage.prompt_tokens > 0
            ):
                anchor = (window_index, node.usage.prompt_tokens)
            window_index += 1
        return anchor

    def _usage_trust_start(self, chain: TrackedList[ChainNode]) -> int | None:
        """活跃链上「服务端 usage 可采信」的起点下标（None = 一条都不采信）。

        压缩换入会重排窗口：换入之前产生的 usage（**含被重链接的保留区**——它的
        prompt 里含已被摘要掉的 head）度量的是一个已经不存在的窗口。窗口重置的锚点
        是链上的边界 `usage_boundary_uuid`（"此后 usage 度量在当前窗口上"），写入点：
        自动压缩 apply / 手动压缩 / rewind 回退行；保留区里的边界在换入时随 relink
        重映射（见 `_apply_pending_compact`）。

        读法：**所有可解析边界里最靠后的那个起点**（不是"链序最后一条"——压缩节点在
        链序上位于保留区之前，把起点往回拉会复活保留区里压缩前的 usage）。最后一条
        边界不可解析（被 rewind 剪断 / 日志损坏）→ 一条都不采信：无法证明任何一条
        usage 度量在当前窗口上。链上没有任何边界（从未压缩 / rewind 的会话）→ 整链可采信，
        即历史口径。
        """
        positions = {node.uuid: index for index, node in enumerate(chain)}
        start = 0
        dangling: str | None = None
        for node in chain:
            if not isinstance(node, Message):
                continue
            boundary = node.usage_boundary_uuid
            if boundary is None:
                continue
            resolved = positions.get(boundary)
            if resolved is None:
                dangling = boundary
                continue
            dangling = None
            start = max(start, resolved + 1)
        if dangling is not None:
            # 降级要留痕：此后 token 口径全面退回估算，而 `context_stats` 看起来
            # 一切正常（数字小一档）——没有这条日志就没有任何线索。同一个悬空
            # 边界只报一次（本函数每个请求调两次）。
            if dangling != self._usage_trust_warned:
                self._usage_trust_warned = dangling
                log.warning(
                    "usage 信任边界悬空（活跃链上找不到 %s）：token 口径退回本地估算，"
                    "直到下一次窗口重置（压缩 / rewind）产出可解析的边界",
                    dangling,
                )
            return None
        self._usage_trust_warned = None
        return start

    def get_context_window(self) -> list[Message]:
        """返回当前上下文窗口——活跃链的 Message 投影（事件节点过滤）。

        这是 LLM 上下文的唯一视图：get_messages_for_llm、token 统计、
        compact、序列化等所有消费方都经此过滤，事件节点绝不进入模型请求。
        """
        return [m for m in self._messages if isinstance(m, Message)]

    def last_context_message_uuid(self) -> str | None:
        return next(
            (
                node.uuid
                for node in reversed(self._messages)
                if isinstance(node, Message)
            ),
            None,
        )

    def get_active_events(
        self, pending_ask_ids: set[str] | None = None
    ) -> list["WingEvent"]:
        """返回活跃链上**可下发**的事实事件节点（按链序）——前端重放视图。

        过滤策略归属后端单点（前端只做能力分发，不编码"某类不得渲染"）：
        - 仅事实类事件（`FACT_EVENTS`，与 persist 标记同处一文件）下发；
          存量日志里已写入的孪生记录（tool_call_result / llm_call_metrics）
          能加载进链但不在集合中，自然不下发；
        - `ask`（提问）与 `ask_settled`（一次 ask 的收场）是**两种事件类型**：
          结算记录一律下发——它是"这条 ask 怎么收场的"的权威事实，前端据它渲染已
          结算卡（问答记录 / 取消 / 超时）；`ask` 按 `pending_ask_ids` 过滤（只下发仍
          挂起的提问，回它一个活卡是对的；`None` = 调用方没给待答集合，一条都不下发）。

        **`ask` 只下发该 `tool_call_id` 的最后一笔记录**：Bash 危险命令确认的重问
        复用同一个 id，链上是 `ask → ask_settled → ask → ask_settled`，waiter 集合
        只有键（不看轮次）——不做这一层，前端会把上一轮那条已被结算取代的提问
        当成还在挂的，注册出一个答完的幽灵面板。

        已知边界：崩溃残留的 pending ask（进程被杀，pending 记录后面没有结算记录）
        不可见——链上那条 pending 不在 waiter 集合里。读路径不写盘（不补写结算）。

        被压缩/回退区间的事件不在活跃链上，自然不发射（无需孤儿处理）。
        """
        from wing.event import FACT_EVENTS, AskEvent, WingEvent

        chain = self._messages
        # 每个 tool_call_id 在链上的最后一笔 ask 记录（重问序列的同 id 归并）。
        last_ask: dict[str, int] = {}
        for index, node in enumerate(chain):
            if isinstance(node, AskEvent):
                last_ask[node.tool_call_id] = index

        result: list[WingEvent] = []
        for index, e in enumerate(chain):
            if not isinstance(e, WingEvent):
                continue
            if e.type not in FACT_EVENTS:
                continue
            if isinstance(e, AskEvent):
                if pending_ask_ids is None or e.tool_call_id not in pending_ask_ids:
                    continue
                if last_ask[e.tool_call_id] != index:
                    # 同 id 的后续记录（结算 / 下一轮提问）已经取代它
                    continue
            result.append(e)
        return result

    def get_context_stats(self) -> tuple[int, int]:
        """获取上下文统计信息：消息数量和 token 数（事件节点不计）。

        token 口径与压缩阈值同源（`resolve_context_tokens`）：服务端 usage
        （`_last_prompt_tokens`）优先，没有才退回 TokenCounter 估算。
        """
        msgs = self.get_context_window()
        count = len(msgs)
        server_tokens = self._last_prompt_tokens()
        tokens = (
            self.compactor.context_tokens(msgs, server_tokens)
            if self.compactor is not None
            else resolve_context_tokens(msgs, server_tokens)
        )
        return count, tokens

    def rewind(self, target_uuid: str) -> str | None:
        """回退到 target_uuid 之前的状态。

        算法：
        1. 用 find() 在内存 full chain map 中定位 target 消息
        2. 用 find() 定位 target 的 parent
        3. 构造回退行（复制 parent 的内容，新 uuid，parent_uuid = 祖父 uuid）
        4. append_detached + set_tip
        5. 返回 target.content 作为 draft

        target = "current" → 不操作，返回 None。
        """
        if target_uuid == "current":
            return None

        target = self._messages.find(target_uuid)
        if target is None:
            raise ValueError(f"uuid {target_uuid} not found")
        if not isinstance(target, Message):
            raise ValueError(f"uuid {target_uuid} is not a message node")
        target_msg = target

        draft = target_msg.content or ""

        # 找到 target 的 parent（沿链回溯跳过事件节点——事件是显示注解，
        # 不是上下文状态，rewind 的"回到 parent"语义只对 Message 有定义）
        parent_uuid = target_msg.parent_uuid
        while parent_uuid is not None:
            parent_node = self._messages.find(parent_uuid)
            if parent_node is None:
                raise ValueError(f"parent uuid {parent_uuid} not found")
            if isinstance(parent_node, Message):
                break
            parent_uuid = parent_node.parent_uuid
        if parent_uuid is None:
            # target 是根消息（或其上只有事件节点）：回退到空
            rewind_msg = Message(
                role="system",
                content="[rewind_to_root]",
                parent_uuid=None,
            )
            rewind_msg.uuid = str(uuid.uuid4())
        else:
            parent_msg = self._messages.find(parent_uuid)
            assert isinstance(parent_msg, Message)

            # 构造回退行——`unzip_last_uuid` 必须跟着走：parent 是压缩节点时，它是"被压缩区间在哪"的唯一编码，
            # 丢了会让压缩前区间（乃至整段历史）从 /rewind、/fork 候选里消失。字段清单**刻意**不是"整条复制"：
            # 审计字段（usage / stop_reason / ts）不复制，其余消息属性照抄；assistant 的扁平字段是派生物，不抄。
            stored_flat = parent_msg.role != "assistant"
            rewind_msg = Message(
                role=parent_msg.role,
                content=parent_msg.content if stored_flat else None,
                reasoning_content=(
                    parent_msg.reasoning_content if stored_flat else None
                ),
                content_blocks=parent_msg.content_blocks,
                tool_calls=parent_msg.tool_calls if stored_flat else None,
                tool_call_id=parent_msg.tool_call_id,
                tool_success=parent_msg.tool_success,
                media=parent_msg.media,
                origin_session_id=parent_msg.origin_session_id,
                sender=parent_msg.sender,
                workspace=parent_msg.workspace,
                model_name=(parent_msg.usage.model if parent_msg.usage else None)
                or parent_msg.model_name,
                parent_uuid=parent_msg.parent_uuid,
                unzip_last_uuid=parent_msg.unzip_last_uuid,
            )
            rewind_msg.uuid = str(uuid.uuid4())

        # 回退行是新的链尖：边界写在这里 = 此后落链的 usage 度量在当前窗口上（与换入
        # 同一个锚点）。必须写——继承被剪掉的旧指针会让 token 口径永久退回估算，
        # 不写则链上残留的保留区 usage（压缩前的窗口）会被信回去。
        rewind_msg.usage_boundary_uuid = rewind_msg.uuid
        self._messages.append_detached(rewind_msg)
        self._messages.set_tip(rewind_msg.uuid)
        return draft

    def get_branch_targets(self) -> list[dict]:
        """返回完整链上的 user 消息 + (current)。

        遍历完整链（walk_full_chain，包含压缩节点与事件节点——事件节点
        无 user role，天然被过滤）：压缩节点本身是 user 消息，正文即摘要。

        末尾追加 (current) 选项，代表当前最新状态。每项格式：{"uuid": str, "content": str}
        """
        result = []
        for node in self._messages.walk_full_chain():
            if not isinstance(node, Message):
                continue
            if node.role == "user" and node.content:
                result.append(
                    {
                        "uuid": node.uuid,
                        "content": (node.content or "")[:100],
                    }
                )
        result.append({"uuid": "current", "content": "(current)"})
        return result
