"""压缩相关的共享原语：等 pending 落盘 + 节点正文的模板镜像。

**`wait_pending` 是唯一一份轮询实现**。后台压缩是异步 task：完成时刻不可预测，但
**落盘即确定**——结果先写进 aux kv 通道（`<session_dir>/pending_compact.json`，key
见 [`PENDING_KEY`]），下一轮请求才换入消息链。于是场景只要轮询到 aux 出现，之后的一切
都是确定性的。三个压缩红线场景（自动压缩、在保留区里 fork、压缩后 rewind）都要等同一
件事：轮询只留这一份，失败信息才带得全（aux 路径 + 请求留档）——手写循环各自设 magic
deadline、失败只说一句「没等到」，排查时得反推是谁没发出来。

**`compact_node_text` 是节点模板的镜像**：场景拿它做整节点等值断言，模板的字节契约
另由 `scenarios/test_compact_node_template.py` 用字面量独立钉住。
"""

from __future__ import annotations

import asyncio
import time
from collections.abc import Sequence
from typing import TYPE_CHECKING, Any

from wing_probe.history.view import COMPACT_PREFIX, HistoryView

if TYPE_CHECKING:  # 只服务类型标注：运行时避免 env / driver 的循环导入
    from wing_probe.driver import Session
    from wing_probe.probe import Probe

#: pending compact 的 aux key（`ContextManager._PENDING_COMPACT_AUX_KEY`）。
PENDING_KEY = "pending_compact"

#: 压缩节点模板的块标签（契约见 `docs/dev/compaction.md` §2）。
COMPACT_LAST_USER_TAG = "last-user-message"
COMPACT_READ_FILES_TAG = "read-files"
COMPACT_MODIFIED_FILES_TAG = "modified-files"


def compact_node_text(
    summary: str,
    *,
    last_user: str | None = None,
    read: Sequence[str] = (),
    modified: Sequence[str] = (),
) -> str:
    """压缩节点正文的期望值（模板镜像）。

    场景用它做**整节点**等值断言：空槽整块消失、块间一个空行、顺序固定为
    last-user → read-files → modified-files。模板本身的字节契约由
    `scenarios/test_compact_node_template.py` 用字面量独立钉住——这里只是让既有场景
    不必逐条抄模板。
    """
    blocks = [f"{COMPACT_PREFIX} {summary}"]
    if last_user:
        blocks.append(_block(COMPACT_LAST_USER_TAG, last_user))
    if read:
        blocks.append(_block(COMPACT_READ_FILES_TAG, "\n".join(read)))
    if modified:
        blocks.append(_block(COMPACT_MODIFIED_FILES_TAG, "\n".join(modified)))
    return "\n\n".join(blocks)


def _block(tag: str, body: str) -> str:
    return f"<{tag}>\n{body}\n</{tag}>"


#: 轮询预算：后台压缩是本地一次 HTTP 往返，给足余量即失败可读。
PENDING_DEADLINE = 20.0

#: 轮询间隔。
POLL_INTERVAL = 0.05


async def wait_pending(
    probe: "Probe", session: "Session", *, deadline: float = PENDING_DEADLINE
) -> dict[str, Any]:
    """轮询到 pending compact 已落盘（返回 aux 内容）。

    超时是**失败**而不是空返回：调用方要的是「待生效状态已就位」这个前提，等不到
    就该带着现场报出来。报告里带 aux 路径与请求留档——能立刻区分「压缩请求压根没
    发出」与「发出但结果没落盘」。
    """
    view: HistoryView = probe.history(session)
    expires = time.monotonic() + deadline
    while True:
        observed = view.aux(PENDING_KEY)
        if observed is not None:
            return observed
        if time.monotonic() >= expires:
            break
        await asyncio.sleep(POLL_INTERVAL)
    raise AssertionError(
        f"no pending compact under key {PENDING_KEY!r} within {deadline:.0f}s "
        f"(aux path: {view.aux_path(PENDING_KEY)}); "
        f"requests: {probe.requests.summary()}"
    )
