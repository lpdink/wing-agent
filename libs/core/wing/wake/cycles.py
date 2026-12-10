"""wing/wake/cycles.py — 「这条登记会不会把唤醒图闭环」的判据（纯函数，零 I/O）。

只服务**指向自己的登记**（`wing run` 的目标是调用者自身：缺省 notify，或
`--notify-to` 点名自己；请求带 ``cycle_guard``）：子会话用
`wing run -r <父> -p "汇报"` 给父传消息时，缺省 notify 会登记一条「父收口叫醒子」的
订阅；而派发时「子收口叫醒父」的订阅还在武装——两条边闭环，done 互相叫醒，永不静息。
这种登记在落库前用本判据拒绝闭环的边；**指向别的会话的显式创建**（`wing wake` /
`wing watch` / `--notify-to <other>`）不经过这里——明确意图照单全收，图上的环由
静息判据的 ``visited`` 收敛兜底（见 ``quiescence.py``）。

与 ``quiescence.py`` 的口径差异是刻意的：静息判据只看 **done** 边（ask 常驻订阅不代表
「还有活没干完」）；防环看**所有** active 会话订阅——任何一次投递（done 或 ask 信封）
都可能让 target 再跑一轮，环上每一跳都可能是 ask。
"""

from __future__ import annotations

from collections.abc import Iterable


def closes_cycle(source: str, target: str, *, edges: Iterable[tuple[str, str]]) -> bool:
    """新增连线 ``source → target`` 是否会在唤醒图上闭环。

    Args:
        source: 被订阅的会话（它收口 / 提问会叫醒 target）。
        target: 收到唤醒消息的会话。调用方保证 ``source != target``（自指由
            ``WakeService.create`` 的 400 拦下，本函数不重复判）。
        edges: ``(source, target)`` 的 active 会话订阅连线（含 ask 常驻订阅）。
            timer 没有 source 会话，不成「会话之间」的边，不进图——定时自唤醒
            的环不在本判据的守护范围内。

    Returns:
        ``True`` = target 沿既有连线可达 source——新边会接成环，指向自己的登记应拒绝。

    候选边本身已在图里（同源刷新）不影响判定：从 target 出发的简单路径走到 source
    即返回，不会先展开 source 的出边（那正是候选边），因此不会把「刷新一条无环的
    既有订阅」误判成环。

    遍历结构与 ``quiescence.will_move_again`` 同形（邻接方向与命中判据不同）：
    改动其一时看一眼另一处。
    """
    callees: dict[str, list[str]] = {}
    for edge_source, edge_target in edges:
        callees.setdefault(edge_source, []).append(edge_target)

    visited = {target}
    stack = list(callees.get(target, ()))
    while stack:
        node = stack.pop()
        if node == source:
            return True
        if node in visited:
            continue
        visited.add(node)
        stack.extend(callees.get(node, ()))
    return False


__all__ = ["closes_cycle"]
