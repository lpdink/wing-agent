"""tests/test_wake_cycles.py — 隐式登记的防环判据（纯函数，零 I/O）。

被守的语义（``wing/wake/cycles.py``）：新边 ``source → target`` 闭环 ⇔ target 沿
既有连线可达 source。典型场景：派发时已有「子收口叫醒父」（child → parent），
子会话 `wing run -r <父>` 的隐式 notify 想登记「父收口叫醒子」（parent → child）
——必须拒绝；无关的边、已终结的边（调用方不喂进来）不影响判定。
"""

from __future__ import annotations

from wing.wake.cycles import closes_cycle

CHILD = "20260101-120000-child"
PARENT = "20260101-120000-parent"
OTHER = "20260101-120000-other"
GRAND = "20260101-120000-grand"


class TestClosesCycle:
    def test_empty_graph_never_closes(self) -> None:
        assert not closes_cycle(CHILD, PARENT, edges=[])

    def test_the_dispatch_edge_blocks_the_reverse_registration(self) -> None:
        # 派发：child 收口叫醒 parent。子给父传消息时的隐式反向登记必须被拒。
        assert closes_cycle(PARENT, CHILD, edges=[(CHILD, PARENT)])

    def test_forward_registration_is_fine(self) -> None:
        # 同一张图，顺着已有方向再登记一条（parent 收口叫醒 grand）不成环。
        assert not closes_cycle(PARENT, GRAND, edges=[(CHILD, PARENT)])

    def test_transitive_chain_closes(self) -> None:
        # child → parent → grand 已在武装：grand 收口叫醒 child 会接成三元环。
        edges = [(CHILD, PARENT), (PARENT, GRAND)]
        assert closes_cycle(GRAND, CHILD, edges=edges)
        # 反向（child 收口叫醒 grand）只是抄近路，不成环。
        assert not closes_cycle(CHILD, GRAND, edges=edges)

    def test_unrelated_edges_do_not_close(self) -> None:
        edges = [(OTHER, GRAND), (GRAND, OTHER)]  # 别处的环与本次登记无关
        assert not closes_cycle(CHILD, PARENT, edges=edges)

    def test_an_existing_same_edge_is_not_a_false_positive(self) -> None:
        # 候选边本身已在图里（同源刷新路径）：无环的既有订阅刷新不该被误判。
        assert not closes_cycle(CHILD, PARENT, edges=[(CHILD, PARENT)])
        # 但既有边真的在环上时，刷新同样要拒（环不因"是刷新"而豁免）。
        assert closes_cycle(CHILD, PARENT, edges=[(CHILD, PARENT), (PARENT, CHILD)])

    def test_visited_converges_on_existing_cycles(self) -> None:
        # 图里已有别处的环：遍历必须收敛，不死循环。
        edges = [(PARENT, OTHER), (OTHER, PARENT), (OTHER, GRAND)]
        assert not closes_cycle(CHILD, PARENT, edges=edges)
        assert closes_cycle(GRAND, CHILD, edges=[*edges, (CHILD, PARENT)])
