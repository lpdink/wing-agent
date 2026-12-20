# wing/context/__init__.py
"""wing/context 包 — 上下文窗口、压缩、skills/rules 加载与缓存账本。

公共 API 通过此 __init__ re-export：
    from wing.context import ContextManager, Compactor, PendingCompact, LLMMessagesResult
    from wing.context import CacheLedger, build_report, empty_report

内部模块：``manager``（ContextManager —— 窗口投影 / 声明集 / rewind / 压缩编排）·
``snapshot``（RequestSnapshot —— 请求前缀的唯一形态：主调用与旁路调用共用同一个构造点）·
``compaction``（Compactor —— 压缩策略 + 压缩链路上的数据类；``resolve_context_tokens``
是 token 口径的唯一实现，压缩阈值与 context stats 共用；``pick_cut`` 是自动压缩
切点的唯一实现（触发那次测量覆盖的前缀）；压缩节点正文由槽位模板渲染，``is_compact_node``
按发送方识别节点、``build_compact_node`` 是正文的唯一组装点）·
``resources``（skills/rules 文件加载，与消息链无关）·
``cache_ledger``（缓存账本 —— 分段指纹 / 命中归因 / 端点投影）·
``cache_store``（账本的唯一 SQL 处：`cache_call` / `cache_head` 读写）。
"""

from .cache_ledger import CacheLedger, build_report, empty_report
from .compaction import (
    CompactionAborted,
    Compactor,
    LLMMessagesResult,
    PendingCompact,
    pick_cut,
    resolve_context_tokens,
)
from wing.common.prompt_fragments import (
    HookApiMigrationError,
    SystemPromptFragment,
    SystemPromptFragmentBudgetError,
    SystemPromptFragmentError,
)
from .manager import ContextManager
from .resources import preview_context_prompts
from .snapshot import RequestSnapshot

__all__ = [
    "CacheLedger",
    "ContextManager",
    "HookApiMigrationError",
    "SystemPromptFragment",
    "SystemPromptFragmentBudgetError",
    "SystemPromptFragmentError",
    "CompactionAborted",
    "Compactor",
    "LLMMessagesResult",
    "PendingCompact",
    "RequestSnapshot",
    "build_report",
    "pick_cut",
    "preview_context_prompts",
    "resolve_context_tokens",
    "empty_report",
]
