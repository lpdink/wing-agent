"""Tests for TrackedList — 持久化混合链容器。

核心场景：
1. append/extend: 基本追加，自动填充 uuid/parent_uuid（ChainNode 家族混排）
2. append_detached: 不自动填充，调用方自行管理拓扑
3. set_tip: 切换活跃链末尾
4. trace_chain: 从内存 map 沿 parent_uuid 回溯（倒序遍历）
5. find: 按 uuid 查找
6. load: 从 history.jsonl 恢复混合链（Message + 事件记录按 role 分发）
7. 混合链：事件节点与 Message 同链，rewind/fork 凭链序工作
8. walk_full_chain / 内存 full chain map
9. 加载期拓扑占位：读不回来的记录不吞掉它之前的整段会话（issue #318）
"""

import json
from pathlib import Path

import pytest
from pydantic import BaseModel
from pydantic.errors import PydanticUserError

from wing.chain import TrackedList, UnreadableRecord
from wing.context import ContextManager
from wing.event import DiffContentEvent, WingEvent
from wing.store.file import FileMessageLog
from wing.schema import ChainNode, Message, TextBlock


class Item(ChainNode):
    """Simple pydantic model for testing TrackedList type locking."""

    name: str
    value: int = 0


def _read_history(path: Path) -> list[dict]:
    """Read all lines from history.jsonl as parsed JSON dicts."""
    hist = path / "history.jsonl"
    if not hist.exists():
        return []
    lines = []
    with open(hist, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line:
                lines.append(json.loads(line))
    return lines


def _read_newest(path: Path) -> list[dict]:
    """读遗留 newest.json（快照已废弃：新代码不写，仅存量文件存在）。"""
    newest = path / "newest.json"
    if not newest.exists():
        return []
    return json.loads(newest.read_text(encoding="utf-8"))


# ── 1. append/extend ──────────────────────────


class TestAppendExtend:
    def test_append_assigns_uuid(self, tmp_dir):
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msg = Message(role="user", content="hello")
        tl.append(msg)

        assert msg.uuid is not None
        assert msg.parent_uuid is None  # first message
        assert len(tl) == 1

        entries = _read_history(tmp_dir)
        assert len(entries) == 1
        assert entries[0]["uuid"] == msg.uuid
        # null 字段在存储边界被剥除（parent_uuid 为 None → 键不存在）
        assert "parent_uuid" not in entries[0]
        assert entries[0]["role"] == "user"
        assert entries[0]["content"] == "hello"
        assert "ts" in entries[0]

    def test_append_chain_parent(self, tmp_dir):
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msg1 = Message(role="user", content="hello")
        msg2 = Message(role="assistant", content_blocks=[TextBlock(text="hi")])
        tl.append(msg1)
        tl.append(msg2)

        assert msg1.parent_uuid is None
        assert msg2.parent_uuid == msg1.uuid

        entries = _read_history(tmp_dir)
        assert len(entries) == 2
        assert entries[1]["parent_uuid"] == msg1.uuid

    def test_extend_assigns_uuids(self, tmp_dir):
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msgs = [
            Message(role="user", content="hello"),
            Message(role="assistant", content_blocks=[TextBlock(text="hi")]),
            Message(role="user", content="bye"),
        ]
        tl.extend(msgs)

        assert len(tl) == 3
        assert msgs[0].uuid is not None
        assert msgs[0].parent_uuid is None
        assert msgs[1].parent_uuid == msgs[0].uuid
        assert msgs[2].parent_uuid == msgs[1].uuid

        entries = _read_history(tmp_dir)
        assert len(entries) == 3

    def test_type_locking(self, tmp_dir):
        """ChainNode 家族约束：非 ChainNode 拒绝，家族内混排允许。"""
        tl = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Item(name="a"))
        with pytest.raises((TypeError, PydanticUserError)):
            tl.append(BaseModel())

    def test_no_newest_json_written(self, tmp_dir):
        """快照已废弃：append 不产生 newest.json。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="hello"))
        tl.append(Message(role="assistant", content_blocks=[TextBlock(text="hi")]))

        assert _read_newest(tmp_dir) == []
        assert not (tmp_dir / "newest.json").exists()

    def test_no_snapshot_lines(self, tmp_dir):
        """Verify that append does NOT write snapshot lines."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="hello"))
        tl.append(Message(role="assistant", content_blocks=[TextBlock(text="hi")]))

        entries = _read_history(tmp_dir)
        for entry in entries:
            assert entry.get("op") != "snapshot"

    def test_active_chain_matches_data(self, tmp_dir):
        """active_chain property returns current _data."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="hello"))
        tl.append(Message(role="assistant", content_blocks=[TextBlock(text="hi")]))

        chain = tl.active_chain
        assert len(chain) == 2
        assert chain[0].content == "hello"
        assert chain[1].content == "hi"

    def test_last_uuid_property(self, tmp_dir):
        """last_uuid returns the uuid of the last message."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msg1 = Message(role="user", content="hello")
        msg2 = Message(role="assistant", content_blocks=[TextBlock(text="hi")])
        tl.append(msg1)
        tl.append(msg2)

        assert tl.last_uuid == msg2.uuid


# ── 2. append_detached ────────────────────────


class TestAppendDetached:
    def test_append_detached_writes_as_is(self, tmp_dir):
        """append_detached writes to JSONL without auto-filling uuid/parent_uuid."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msg = Message(
            role="user",
            content="hello",
            uuid="my-custom-uuid",
            parent_uuid="some-parent",
        )
        tl.append_detached(msg)

        entries = _read_history(tmp_dir)
        assert len(entries) == 1
        assert entries[0]["uuid"] == "my-custom-uuid"
        assert entries[0]["parent_uuid"] == "some-parent"

        assert len(tl.active_chain) == 1
        assert tl.last_uuid == "my-custom-uuid"

    def test_append_detached_preserves_none_uuid(self, tmp_dir):
        """append_detached preserves None uuid (doesn't auto-fill)."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msg = Message(role="user", content="hello", uuid=None, parent_uuid=None)
        tl.append_detached(msg)

        # 内存对象保留 None（不自动填充）
        assert msg.uuid is None
        assert msg.parent_uuid is None
        # 存储记录剥除 null 键（uuid / parent_uuid 为 None → 键不存在）
        entries = _read_history(tmp_dir)
        assert len(entries) == 1
        assert "uuid" not in entries[0]
        assert "parent_uuid" not in entries[0]

    def test_append_detached_no_snapshot(self, tmp_dir):
        """append_detached 不产生快照文件。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msg = Message(role="user", content="hello", uuid="u1", parent_uuid=None)
        tl.append_detached(msg)

        assert not (tmp_dir / "newest.json").exists()

    def test_append_detached_chain(self, tmp_dir):
        """Multiple append_detached calls build a chain."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="a", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="b")],
            uuid="u2",
            parent_uuid="u1",
        )
        m3 = Message(role="user", content="c", uuid="u3", parent_uuid="u2")
        tl.append_detached(m1)
        tl.append_detached(m2)
        tl.append_detached(m3)

        assert len(tl.active_chain) == 3
        assert tl.last_uuid == "u3"
        assert [m.content for m in tl.active_chain] == ["a", "b", "c"]


# ── 3. set_tip ────────────────────────────────


class TestSetTip:
    def test_set_tip_switches_active_chain(self, tmp_dir):
        """set_tip rebuilds active chain from the specified tip."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="a", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="b")],
            uuid="u2",
            parent_uuid="u1",
        )
        m3 = Message(role="user", content="c", uuid="u3", parent_uuid="u2")
        tl.append_detached(m1)
        tl.append_detached(m2)
        tl.append_detached(m3)

        tl.set_tip("u2")
        assert len(tl.active_chain) == 2
        assert tl.active_chain[0].content == "a"
        assert tl.active_chain[1].content == "b"
        assert tl.last_uuid == "u2"

    def test_set_tip_to_root(self, tmp_dir):
        """set_tip to root gives chain of length 1."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="a", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="b")],
            uuid="u2",
            parent_uuid="u1",
        )
        tl.append_detached(m1)
        tl.append_detached(m2)

        tl.set_tip("u1")
        assert len(tl.active_chain) == 1
        assert tl.active_chain[0].content == "a"
        assert tl.last_uuid == "u1"

    def test_set_tip_no_snapshot(self, tmp_dir):
        """set_tip 不产生快照文件（重放职责由 history.jsonl 混合日志承担）。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="a", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="b")],
            uuid="u2",
            parent_uuid="u1",
        )
        tl.append_detached(m1)
        tl.append_detached(m2)

        tl.set_tip("u1")
        assert not (tmp_dir / "newest.json").exists()

    def test_set_tip_invalid_uuid(self, tmp_dir):
        """set_tip with nonexistent uuid raises ValueError."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="hello"))
        with pytest.raises(ValueError):
            tl.set_tip("nonexistent-uuid")


# ── 4. trace_chain ────────────────────────────


class TestTraceChain:
    def test_trace_chain_from_leaf(self, tmp_dir):
        """trace_chain from leaf traverses to root (倒序遍历)."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="a", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="b")],
            uuid="u2",
            parent_uuid="u1",
        )
        m3 = Message(role="user", content="c", uuid="u3", parent_uuid="u2")
        tl.append_detached(m1)
        tl.append_detached(m2)
        tl.append_detached(m3)

        chain = tl.trace_chain()
        assert len(chain) == 3
        assert [m.content for m in chain] == ["a", "b", "c"]

    def test_trace_chain_from_uuid(self, tmp_dir):
        """trace_chain from specific uuid."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="a", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="b")],
            uuid="u2",
            parent_uuid="u1",
        )
        m3 = Message(role="user", content="c", uuid="u3", parent_uuid="u2")
        tl.append_detached(m1)
        tl.append_detached(m2)
        tl.append_detached(m3)

        chain = tl.trace_chain(from_uuid="u2")
        assert len(chain) == 2
        assert [m.content for m in chain] == ["a", "b"]

    def test_trace_chain_empty(self, tmp_dir):
        """trace_chain on empty JSONL returns empty list."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        chain = tl.trace_chain()
        assert chain == []
        with pytest.raises(IndexError):
            tl._leaf_uuid()

    def test_trace_chain_single(self, tmp_dir):
        """trace_chain with single message."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="a", uuid="u1", parent_uuid=None)
        tl.append_detached(m1)

        chain = tl.trace_chain()
        assert len(chain) == 1
        assert chain[0].content == "a"

    def test_trace_chain_returns_typed_objects(self, tmp_dir):
        """trace_chain returns typed Message objects, not raw dicts."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="hello", uuid="u1", parent_uuid=None)
        tl.append_detached(m1)

        chain = tl.trace_chain()
        assert len(chain) == 1
        msg = chain[0]
        assert isinstance(msg, Message)
        assert msg.role == "user"
        assert msg.content == "hello"
        assert msg.uuid == "u1"
        assert msg.parent_uuid is None

    def test_trace_chain_branch_not_included(self, tmp_dir):
        """trace_chain only follows the specified branch (倒序遍历)."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="a", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="b")],
            uuid="u2",
            parent_uuid="u1",
        )
        m3 = Message(role="user", content="c", uuid="u3", parent_uuid="u2")
        tl.append_detached(m1)
        tl.append_detached(m2)
        tl.append_detached(m3)

        # Branch: u1 -> u4 (rewind scenario)
        m4 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="b2")],
            uuid="u4",
            parent_uuid="u1",
        )
        tl.append_detached(m4)

        # trace_chain from leaf picks the last leaf (u4, the branch)
        chain = tl.trace_chain()
        assert len(chain) == 2
        assert [m.content for m in chain] == ["a", "b2"]

        # trace_chain from u3: u1 -> u2 -> u3 (original chain)
        chain = tl.trace_chain(from_uuid="u3")
        assert len(chain) == 3
        assert [m.content for m in chain] == ["a", "b", "c"]

    def test_last_leaf_uses_append_order_with_duplicate_uuid(self):
        chain: TrackedList[Message] = TrackedList()
        parent = Message(role="user", uuid="parent")
        first = Message(role="assistant", uuid="leaf", parent_uuid="parent")
        sibling = Message(role="assistant", uuid="sibling", parent_uuid="parent")
        replacement = Message(role="assistant", uuid="leaf", parent_uuid="missing")
        chain.extend_detached([parent, first, sibling, replacement, parent])

        assert chain.trace_chain() == [replacement]
        assert chain.walk_full_chain() == [replacement]
        assert chain.walk_full_chain("sibling") == [parent, sibling]
        assert chain.trace_chain("missing") == []

    def test_leaf_fallback_uses_last_append_when_every_uuid_is_a_parent(self):
        chain: TrackedList[Message] = TrackedList()
        original = Message(role="user", uuid="root", parent_uuid="child")
        child = Message(role="assistant", uuid="child", parent_uuid="root")
        replacement = Message(role="user", uuid="root")
        chain.extend_detached([original, child, replacement])

        # The older record leaves "child" in the parent set after "root" is replaced.
        assert chain.trace_chain() == [replacement]
        assert chain.walk_full_chain() == [replacement]

    def test_full_walk_does_not_follow_unzip_with_an_empty_parent(self):
        chain: TrackedList[Message] = TrackedList()
        root = Message(role="user", uuid="root")
        compact = Message(
            role="assistant", uuid="compact", parent_uuid="", unzip_last_uuid="root"
        )
        chain.extend_detached([root, compact])

        assert chain.trace_chain("compact") == [compact]
        assert chain.walk_full_chain("compact") == [compact]
        assert chain.walk_full_chain("") == []

    def test_trace_chain_stops_at_compact_node(self, tmp_dir):
        """trace_chain stops at compact node (parent_uuid=None)."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="old1", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="old2")],
            uuid="u2",
            parent_uuid="u1",
        )
        tl.append_detached(m1)
        tl.append_detached(m2)

        # Compact node: parent_uuid=None, unzip_last_uuid=u2
        compact = Message(
            role="user",
            content="[Compact]",
            uuid="cu",
            parent_uuid=None,
            unzip_last_uuid="u2",
        )
        tl.append_detached(compact)

        # trace_chain from compact node: just [compact]
        chain = tl.trace_chain(from_uuid="cu")
        assert len(chain) == 1
        assert chain[0].uuid == "cu"


# ── 4b. walk_full_chain ───────────────────────


class TestWalkFullChain:
    """walk_full_chain 回溯完整链（包含压缩节点，可跨压缩继续回溯）。"""

    def test_walk_full_chain_includes_compact(self, tmp_dir):
        """walk_full_chain 包含压缩节点。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="old1", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="old2")],
            uuid="u2",
            parent_uuid="u1",
        )
        m3 = Message(role="user", content="tail1", uuid="u3", parent_uuid="u2")
        tl.append_detached(m1)
        tl.append_detached(m2)
        tl.append_detached(m3)

        compact = Message(
            role="user",
            content="[Compact] summary",
            uuid="cu",
            parent_uuid=None,
            unzip_last_uuid="u2",
        )
        relinked = Message(role="user", content="tail1", uuid="rt", parent_uuid="cu")
        tl.append_detached(compact)
        tl.append_detached(relinked)
        tl.set_tip("rt")

        # walk_full_chain: [old1, old2, compact, tail1] — 包含 compact
        walked = tl.walk_full_chain()
        assert [m.content for m in walked] == [
            "old1",
            "old2",
            "[Compact] summary",
            "tail1",
        ]
        # compact 节点可识别
        compact_in_result = [m for m in walked if m.unzip_last_uuid is not None]
        assert len(compact_in_result) == 1
        assert compact_in_result[0].uuid == "cu"

    def test_walk_full_chain_from_uuid(self, tmp_dir):
        """walk_full_chain 从指定 uuid 开始回溯。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="a", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="b")],
            uuid="u2",
            parent_uuid="u1",
        )
        m3 = Message(role="user", content="c", uuid="u3", parent_uuid="u2")
        tl.append_detached(m1)
        tl.append_detached(m2)
        tl.append_detached(m3)

        chain = tl.walk_full_chain(from_uuid="u2")
        assert [m.content for m in chain] == ["a", "b"]

    def test_walk_full_chain_empty(self, tmp_dir):
        """空链返回空列表。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        assert tl.walk_full_chain() == []


# ── 5. find ───────────────────────────────────


class TestFind:
    def test_find_by_uuid(self, tmp_dir):
        """find returns typed Message by uuid."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="a", uuid="u1", parent_uuid=None)
        m2 = Message(
            role="assistant",
            content_blocks=[TextBlock(text="b")],
            uuid="u2",
            parent_uuid="u1",
        )
        tl.append_detached(m1)
        tl.append_detached(m2)

        found = tl.find("u1")
        assert found is not None
        assert isinstance(found, Message)
        assert found.content == "a"
        assert found.uuid == "u1"
        assert found.role == "user"

    def test_find_nonexistent(self, tmp_dir):
        """find returns None for nonexistent uuid."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="hello"))
        assert tl.find("nonexistent") is None

    def test_find_last_write_wins(self, tmp_dir):
        """find returns the last occurrence of a uuid (last-write-wins)."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        m1 = Message(role="user", content="original", uuid="u1", parent_uuid=None)
        tl.append_detached(m1)

        m2 = Message(role="user", content="rewritten", uuid="u1", parent_uuid=None)
        tl.append_detached(m2)

        found = tl.find("u1")
        assert found is not None
        assert found.content == "rewritten"


# ── 6. load ───────────────────────────────────


class TestLoad:
    def test_normal_load(self, tmp_dir):
        """Load from newest.json when it exists and is valid."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="hello"))
        tl.append(Message(role="assistant", content_blocks=[TextBlock(text="hi")]))

        tl2 = TrackedList.load(FileMessageLog(tmp_dir), Message)
        assert len(tl2) == 2
        assert tl2.active_chain[0].content == "hello"
        assert tl2.active_chain[1].content == "hi"
        assert tl2.last_uuid == tl2.active_chain[1].uuid

    def test_missing_newest_fallback(self, tmp_dir):
        """老 session（快照废弃前的日志）load 回归：仅凭 history.jsonl 恢复。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="hello"))
        tl.append(Message(role="assistant", content_blocks=[TextBlock(text="hi")]))

        tl2 = TrackedList.load(FileMessageLog(tmp_dir), Message)
        assert len(tl2) == 2
        assert tl2.active_chain[0].content == "hello"
        assert tl2.active_chain[1].content == "hi"

    def test_corrupt_newest_fallback(self, tmp_dir):
        """遗留 newest.json（损坏）不影响 load——快照不参与恢复。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="hello"))

        (tmp_dir / "newest.json").write_text("NOT JSON!!")

        tl2 = TrackedList.load(FileMessageLog(tmp_dir), Message)
        assert len(tl2) == 1
        assert tl2.active_chain[0].content == "hello"

    def test_last_uuid_recovery(self, tmp_dir):
        """_last_uuid is restored from the loaded chain."""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msg1 = Message(role="user", content="hello")
        msg2 = Message(role="assistant", content_blocks=[TextBlock(text="hi")])
        tl.append(msg1)
        tl.append(msg2)

        tl2 = TrackedList.load(FileMessageLog(tmp_dir), Message)
        assert tl2.last_uuid == msg2.uuid

        msg3 = Message(role="user", content="bye")
        tl2.append(msg3)
        assert msg3.parent_uuid == msg2.uuid

    def test_load_empty_dir(self, tmp_dir):
        """Load from empty directory returns empty TrackedList."""
        tl = TrackedList.load(FileMessageLog(tmp_dir), Message)
        assert len(tl) == 0
        assert tl.last_uuid is None


# ── 7. In-memory full chain ───────────────────


class TestInMemoryCache:
    """验证 find/trace_chain 从内存读取，而非每次读外存。"""

    def test_find_after_load_without_newest(self, tmp_dir):
        """load 后 find 从内存读取（不依赖外存）。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="hello"))
        u = tl[0].uuid

        tl2 = TrackedList.load(FileMessageLog(tmp_dir), Message)
        found = tl2.find(u)  # ty: ignore[invalid-argument-type]
        assert found is not None
        assert found.content == "hello"

    def test_trace_chain_after_load_without_newest(self, tmp_dir):
        """load 后 trace_chain 从内存重建（不读外存）。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="a"))
        tl.append(Message(role="assistant", content_blocks=[TextBlock(text="b")]))

        tl2 = TrackedList.load(FileMessageLog(tmp_dir), Message)
        chain = tl2.trace_chain()
        assert len(chain) == 2
        assert chain[0].content == "a"
        assert chain[1].content == "b"

    def test_all_items_includes_branches(self, tmp_dir):
        """内存 map 包含分支消息（不在活跃链中也能 find）。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append_detached(
            Message(role="user", content="a", uuid="u1", parent_uuid=None)
        )
        tl.append_detached(
            Message(
                role="assistant",
                content_blocks=[TextBlock(text="b")],
                uuid="u2",
                parent_uuid="u1",
            )
        )
        tl.append_detached(
            Message(
                role="assistant",
                content_blocks=[TextBlock(text="b2")],
                uuid="u3",
                parent_uuid="u1",
            )
        )

        # 活跃链是 u1 -> u3（最后叶节点），但 u2 在内存中
        chain = tl.trace_chain()
        assert [m.content for m in chain] == ["a", "b2"]

        # find u2 应该成功（在内存中）
        found = tl.find("u2")
        assert found is not None
        assert found.content == "b"

    def test_find_after_append_uses_memory(self, tmp_dir):
        """append 后立即 find，从内存读取（不依赖外存）。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msg = Message(role="user", content="hello")
        tl.append(msg)

        # 删除外存文件，验证 find 仍能工作
        (tmp_dir / "history.jsonl").unlink()

        found = tl.find(msg.uuid)  # ty: ignore[invalid-argument-type]
        assert found is not None
        assert found.content == "hello"

    def test_trace_chain_after_append_uses_memory(self, tmp_dir):
        """append 后 trace_chain 从内存读取。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="a"))
        tl.append(Message(role="assistant", content_blocks=[TextBlock(text="b")]))

        (tmp_dir / "history.jsonl").unlink()

        chain = tl.trace_chain()
        assert len(chain) == 2
        assert chain[0].content == "a"
        assert chain[1].content == "b"

    def test_extend_updates_memory(self, tmp_dir):
        """extend 后 find 和 trace_chain 从内存读取。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msgs = [
            Message(role="user", content="a"),
            Message(role="assistant", content_blocks=[TextBlock(text="b")]),
        ]
        tl.extend(msgs)

        (tmp_dir / "history.jsonl").unlink()

        found = tl.find(msgs[0].uuid)  # ty: ignore[invalid-argument-type]
        assert found is not None
        assert found.content == "a"

        chain = tl.trace_chain()
        assert len(chain) == 2

    def test_append_detached_updates_memory(self, tmp_dir):
        """append_detached 后 find 从内存读取。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        msg = Message(role="user", content="hello", uuid="my-uuid", parent_uuid=None)
        tl.append_detached(msg)

        (tmp_dir / "history.jsonl").unlink()

        found = tl.find("my-uuid")
        assert found is not None
        assert found.content == "hello"

    def test_set_tip_uses_memory(self, tmp_dir):
        """set_tip 从内存重建链（不读外存）。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append_detached(
            Message(role="user", content="a", uuid="u1", parent_uuid=None)
        )
        tl.append_detached(
            Message(
                role="assistant",
                content_blocks=[TextBlock(text="b")],
                uuid="u2",
                parent_uuid="u1",
            )
        )
        tl.append_detached(
            Message(role="user", content="c", uuid="u3", parent_uuid="u2")
        )

        (tmp_dir / "history.jsonl").unlink()

        tl.set_tip("u2")
        assert len(tl.active_chain) == 2
        assert tl.active_chain[0].content == "a"
        assert tl.active_chain[1].content == "b"

    def test_last_write_wins_in_memory(self, tmp_dir):
        """相同 uuid 的消息，后写入的覆盖先写入的（last-write-wins）。"""
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append_detached(
            Message(role="user", content="original", uuid="u1", parent_uuid=None)
        )
        tl.append_detached(
            Message(role="user", content="rewritten", uuid="u1", parent_uuid=None)
        )

        (tmp_dir / "history.jsonl").unlink()

        found = tl.find("u1")
        assert found is not None
        assert found.content == "rewritten"


class TestPureMemoryMode:
    """log=None：纯内存链引擎，全部操作无文件产生。"""

    def test_full_chain_ops_no_files(self, tmp_dir):
        tl: TrackedList[Message] = TrackedList()
        tl.append(Message(role="user", content="a"))
        tl.append(Message(role="assistant", content_blocks=[TextBlock(text="b")]))
        tl.extend([Message(role="user", content="c")])

        assert len(tl) == 3
        assert tl.active_chain[-1].content == "c"
        assert tl.last_uuid is not None
        assert tl.find(tl.last_uuid) is not None
        assert len(tl.trace_chain()) == 3
        assert len(tl.walk_full_chain()) == 3

        # rewind 风格：append_detached + set_tip
        branch = Message(role="user", content="branch", parent_uuid=None)
        branch.uuid = "branch-1"
        tl.append_detached(branch)
        tl.set_tip("branch-1")
        assert tl.active_chain == [branch]

        # aux NOP
        tl.write_aux("pending_compact", {"k": "v"})
        assert tl.read_aux("pending_compact") is None
        tl.delete_aux("pending_compact")

        # 目录始终为空（无任何文件产生）
        assert list(Path(tmp_dir).iterdir()) == []

    def test_type_locking_still_works(self, tmp_dir):
        """ChainNode 家族约束（纯内存模式同构）：家族内混排 OK，族外拒绝。"""
        tl: TrackedList[ChainNode] = TrackedList()
        tl.append(Message(role="user", content="a"))
        # ChainNode 家族内混排：Item 也是 ChainNode，允许
        tl.append(Item(name="not a message"))
        # 非 ChainNode：拒绝
        with pytest.raises((TypeError, PydanticUserError)):
            tl.append(BaseModel())  # ty: ignore[invalid-argument-type]


# ── 8. 混合链（Message + 事件节点）─────────────


class TestMixedChain:
    """事件节点参与链构建：落盘、加载往返、rewind/fork 凭链序工作。"""

    def test_mixed_append_and_load_roundtrip(self, tmp_dir):
        """混合链 append → history.jsonl 记录序 → load 拓扑恢复。"""
        tl: TrackedList[ChainNode] = TrackedList(FileMessageLog(tmp_dir))
        u = Message(role="user", content="hi")
        tl.append(u)
        d = DiffContentEvent(
            old_start_line=1,
            new_start_line=1,
            tool_call_id="tc",
            path="a.txt",
            new_text="hello",
        )
        tl.append(d)
        a = Message(role="assistant", content_blocks=[TextBlock(text="ok")])
        tl.append(a)
        t = Message(role="tool", tool_call_id="c1", content="res")
        tl.append(t)

        records = _read_history(tmp_dir)
        assert [r["role"] for r in records] == ["user", "event", "assistant", "tool"]
        ev = records[1]
        assert ev["type"] == "diff_content"
        assert "target" not in ev and "persist" not in ev
        assert ev["path"] == "a.txt"

        tl2 = TrackedList.load(FileMessageLog(tmp_dir), Message)
        chain = tl2.active_chain
        assert [type(x).__name__ for x in chain] == [
            "Message",
            "DiffContentEvent",
            "Message",
            "Message",
        ]
        # 拓扑连续性：事件节点在链上
        assert chain[1].parent_uuid == chain[0].uuid
        assert chain[2].parent_uuid == chain[1].uuid
        assert chain[3].parent_uuid == chain[2].uuid
        # 事件字段还原
        assert chain[1].path == "a.txt"

    def test_unreadable_record_is_reported_not_silent(self, tmp_dir, wing_warnings):
        """读不回来的记录：跳过 + 一行可 grep 的 WARN（它切断了链前缀，不能无声）。"""
        log = FileMessageLog(tmp_dir)
        log.append(
            [
                {
                    "role": "assistant",
                    "uuid": "u1",
                    "content": "扁平旧形态：无块数组",
                },
                {"role": "user", "content": "hi", "uuid": "u2"},
            ]
        )

        loaded = TrackedList.load(log, Message)

        # 旧形态那条不进链，其余照常加载
        assert [m.content for m in loaded.active_chain] == ["hi"]
        assert any(
            "history record skipped (unreadable)" in line
            and "'assistant'" in line
            and "u1" in line
            for line in wing_warnings
        ), wing_warnings

    def test_non_assistant_blocks_record_is_skipped(self, tmp_dir, wing_warnings):
        """非 assistant 携带块数组的记录读不回来：跳过 + 同一行 WARN。

        守卫在 ``Message`` 的存储路由里拒绝它（正文只存扁平 ``content``）；加载侧
        因此把整条记录当不可读跳过——链上留一个拓扑占位（见
        :class:`~wing.chain.UnreadableRecord`），前缀 u1 因此不再被连带吞掉。
        """
        log = FileMessageLog(tmp_dir)
        log.append(
            [
                {"role": "user", "content": "hi", "uuid": "u1"},
                {
                    "role": "user",
                    "uuid": "u2",
                    "content_blocks": [{"type": "text", "text": "lost"}],
                    "parent_uuid": "u1",
                },
                {"role": "user", "content": "after", "uuid": "u3", "parent_uuid": "u2"},
            ]
        )

        loaded = TrackedList.load(log, Message)

        chain = loaded.active_chain
        assert [node.uuid for node in chain] == ["u1", "u2", "u3"]
        # 不可读那条不成为 Message（占位不是消息，只有拓扑）
        assert isinstance(chain[1], UnreadableRecord)
        assert [m.content for m in chain if isinstance(m, Message)] == ["hi", "after"]
        assert any(
            "history record skipped (unreadable)" in line
            and "'user'" in line
            and "u2" in line
            for line in wing_warnings
        ), wing_warnings

    def test_rewind_excludes_events_after_tip(self, tmp_dir):
        """rewind（set_tip）后，目标点之后的事件节点随链切换移出活跃链。"""
        tl: TrackedList[ChainNode] = TrackedList(FileMessageLog(tmp_dir))
        u1 = Message(role="user", content="q1")
        tl.append(u1)
        tl.append(
            DiffContentEvent(
                old_start_line=1,
                new_start_line=1,
                tool_call_id="tc",
                path="f1",
                new_text="x",
            )
        )
        tl.append(Message(role="assistant", content_blocks=[TextBlock(text="a1")]))
        u2 = Message(role="user", content="q2")
        tl.append(u2)
        tl.append(
            DiffContentEvent(
                old_start_line=1,
                new_start_line=1,
                tool_call_id="tc",
                path="f2",
                new_text="y",
            )
        )

        assert u2.uuid is not None
        tl.set_tip(u2.uuid)
        chain = tl.active_chain
        # tip=u2：f2 事件（u2 之后落盘）不在活跃链上；f1 保留
        assert [type(x).__name__ for x in chain] == [
            "Message",
            "DiffContentEvent",
            "Message",
            "Message",
        ]

    def test_fork_copies_events_with_prefix(self, tmp_dir):
        """fork（记录前缀拷贝 + 重映射 + 加载）事件随行、拓扑重映射后保持连续。"""
        tl: TrackedList[ChainNode] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="q1"))
        tl.append(
            DiffContentEvent(
                old_start_line=1,
                new_start_line=1,
                tool_call_id="tc",
                path="f1",
                new_text="x",
            )
        )
        tl.append(Message(role="assistant", content_blocks=[TextBlock(text="a1")]))

        # fork：记录前缀（含事件）uuid 重映射后写进子日志，再用加载路径构造
        from wing.session.manager import _remap_record_uuids

        forked_log = FileMessageLog(tmp_dir / "fork")
        forked_log.append(_remap_record_uuids(list(FileMessageLog(tmp_dir).iter_all())))
        forked: TrackedList[ChainNode] = TrackedList.load(forked_log, Message)

        kinds = [type(x).__name__ for x in forked.active_chain]
        assert kinds == ["Message", "DiffContentEvent", "Message"]
        # 拓扑重映射后保持连续
        fc = forked.active_chain
        assert fc[1].parent_uuid == fc[0].uuid
        assert fc[2].parent_uuid == fc[1].uuid

    def test_load_skips_unknown_event_type(self, tmp_dir):
        """未知事件 type 的记录不成为节点（前向容忍），但链上留一个拓扑占位。

        它和校验失败的记录同口径：不进窗口、不 WARN，但它是链上的断点，不占位
        就会连带吞掉它之前的整段会话。
        """
        tl: TrackedList[Message] = TrackedList(FileMessageLog(tmp_dir))
        tl.append(Message(role="user", content="hi"))

        # 手工追加一条未知类型的 event 记录
        with open(tmp_dir / "history.jsonl", "a", encoding="utf-8") as f:
            f.write(
                json.dumps(
                    {
                        "role": "event",
                        "type": "from_the_future",
                        "uuid": "ev-1",
                        "parent_uuid": tl[0].uuid,
                    }
                )
                + "\n"
            )

        tl2 = TrackedList.load(FileMessageLog(tmp_dir), Message)
        chain = tl2.active_chain
        assert [node.uuid for node in chain] == [tl[0].uuid, "ev-1"]
        assert chain[0].content == "hi"
        assert isinstance(chain[1], UnreadableRecord)
        assert chain[1].kind == "from_the_future"

    def test_persist_shrink_and_turn_result_disk_exclude(self, tmp_dir):
        """落盘集合收缩 + turn_result.result 字段级排除（经 sink 分流到存储边界）。

        - llm_call_metrics / tool_call_result：persist=False → 不落盘
          （孪生：截断审计由 Message.usage + Message.stop_reason 承载，工具结果
          由 role="tool" 的 Message 承载）；事件本身仍广播（走 event_bus）。
        - turn_result：persist=True 落盘，但 result 字段被 disk_exclude 剥离
          （最终 assistant 文本的孪生）；duration_ms / num_turns / usage /
          errors / subtype 保留——别处没有的审计字段。
        """
        from wing.agent.event_sink import AgentEventSink
        from wing.event_bus import event_bus
        from wing.schema import LLMUsage, ToolCall

        event_bus._subscribers.clear()
        tl: TrackedList[ChainNode] = TrackedList(FileMessageLog(tmp_dir))
        sink = AgentEventSink(session_id="s", append_event=tl.append)
        try:
            sink.llm_metrics(
                LLMUsage(
                    prompt_tokens=100,
                    completion_tokens=50,
                    cached_tokens=10,
                    first_chunk_rt_ms=123.0,
                    tokens_per_sec=42.0,
                    stop_reason="max_tokens",
                )
            )
            sink.tool_finished(
                ToolCall(id="tc", name="Bash", arguments={}),
                result="ok",
                success=True,
                model="m",
            )
            sink.turn_result(
                subtype="success",
                result="final assistant text",
                num_turns=2,
                duration_ms=999,
                usage={"input_tokens": 10, "output_tokens": 5},
            )
        finally:
            event_bus._subscribers.clear()

        records = _read_history(tmp_dir)
        types = [r.get("type") for r in records]
        # 孪生事件不落盘
        assert "llm_call_metrics" not in types
        assert "tool_call_result" not in types
        assert "tool_result_turn" not in types
        # turn_result 落盘但不含 result（disk_exclude），审计字段保留
        (tr,) = [r for r in records if r.get("type") == "turn_result"]
        assert "result" not in tr
        assert tr["subtype"] == "success"
        assert tr["num_turns"] == 2
        assert tr["duration_ms"] == 999
        assert tr["usage"] == {"input_tokens": 10, "output_tokens": 5}

    def test_turn_result_wire_frame_keeps_result(self, tmp_dir):
        """对照：turn_result 的 wire 帧仍携带 result（stdio 前端消费）。

        disk_exclude 只作用于存储记录，不影响直播/重放帧。
        """
        from wing.event import TurnResultEvent, wire_dump

        ev = TurnResultEvent(result="final text", num_turns=1, duration_ms=10)
        frame = wire_dump(ev)
        assert frame["result"] == "final text"
        # wire 帧剥除存储专用字段
        assert "parent_uuid" not in frame
        assert "unzip_last_uuid" not in frame
        assert "role" not in frame
        assert "persist" not in frame
        assert frame["uuid"]  # uuid 保留


# ── 9. 加载期拓扑占位（读不回来的记录）───────


def _cm(messages: TrackedList[ChainNode], sid: str = "s") -> ContextManager:
    """挂在这条链上的 ContextManager（窗口 / 事件 / rewind 三种投影的入口）。"""
    from wing.context import Compactor

    return ContextManager(
        session_id=sid,
        messages=messages,
        system_prompt="x",
        compactor=Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000),
    )


class TestUnreadablePlaceholder:
    """一条读不回来的记录不得吞掉它之前的整段会话（issue #318）。

    链是沿 ``parent_uuid`` 从叶回溯重建的：被跳过的那条记录就是断点，它之前的
    全部节点随之从活跃链上消失（fixture：5 条只剩 2 条）。占位节点把它接回去。
    """

    PREFIX = [
        {"role": "user", "content": "PREFIX-USER-TEXT", "uuid": "u1"},
        {
            "role": "assistant",
            "uuid": "u2",
            "parent_uuid": "u1",
            "content_blocks": [
                {"type": "tool_use", "id": "call-1", "name": "Bash", "input": {}}
            ],
        },
        # 坏记录：ask 少了必填的 questions（schema 收紧 / 老版本写入的形态）
        {
            "role": "event",
            "type": "ask",
            "uuid": "u3",
            "parent_uuid": "u2",
            "tool_call_id": "call-1",
        },
        {
            "role": "tool",
            "content": "hi",
            "tool_call_id": "call-1",
            "uuid": "u4",
            "parent_uuid": "u3",
        },
        {
            "role": "assistant",
            "uuid": "u5",
            "parent_uuid": "u4",
            "content_blocks": [{"type": "text", "text": "done"}],
        },
    ]

    def test_unreadable_event_record_keeps_the_chain_prefix(
        self, tmp_dir, wing_warnings
    ):
        """坏的是事件节点：链 5/5 个节点，窗口与健康链一致（事件本就不进窗口）。"""
        FileMessageLog(tmp_dir).append(self.PREFIX)

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        chain = loaded.active_chain
        assert [node.uuid for node in chain] == ["u1", "u2", "u3", "u4", "u5"]
        (placeholder,) = [n for n in chain if isinstance(n, UnreadableRecord)]
        # 诊断事实：原记录的判别词 + 校验失败首行（不解析日志也能查到）
        assert placeholder.kind == "ask"
        assert placeholder.parent_uuid == "u2"
        assert placeholder.error
        # 一行 WARN 照旧（可 grep 的载荷不变）
        assert any(
            "history record skipped (unreadable)" in line
            and "type='ask'" in line
            and "u3" in line
            for line in wing_warnings
        ), wing_warnings

        window = _cm(loaded).get_context_window()
        assert [m.role for m in window] == ["user", "assistant", "tool", "assistant"]
        assert window[0].content == "PREFIX-USER-TEXT"

    def test_unreadable_message_record_only_drops_itself(self, tmp_dir):
        """坏的是 Message：窗口 == 健康窗口去掉那一条（不是只剩尾巴）。"""
        records = [
            {"role": "user", "content": "hi", "uuid": "u1"},
            {"role": "user", "content": "lost", "uuid": "u2", "parent_uuid": "u1"},
            {
                "role": "assistant",
                "uuid": "u3",
                "parent_uuid": "u2",
                "content_blocks": [{"type": "text", "text": "after"}],
            },
        ]
        healthy_log = FileMessageLog(tmp_dir / "healthy")
        healthy_log.append(records)
        healthy = _cm(TrackedList.load(healthy_log, Message)).get_context_window()
        assert [m.content for m in healthy] == ["hi", "lost", "after"]

        # 同一份记录，把 u2 写成读不回来的形态（user 带只有 assistant 才有的块数组）
        broken = [dict(record) for record in records]
        broken[1]["content_blocks"] = [{"type": "text", "text": "lost"}]
        broken_log = FileMessageLog(tmp_dir / "broken")
        broken_log.append(broken)

        loaded: TrackedList[ChainNode] = TrackedList.load(broken_log, Message)

        assert [type(node).__name__ for node in loaded.active_chain] == [
            "Message",
            "UnreadableRecord",
            "Message",
        ]
        window = _cm(loaded).get_context_window()
        assert [m.content for m in window] == ["hi", "after"]

    def test_placeholder_is_neither_message_nor_event(self, tmp_dir):
        """占位节点不进窗口、不下发前端（两条 isinstance 过滤天然排除它）。"""
        FileMessageLog(tmp_dir).append(self.PREFIX)

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )
        cm = _cm(loaded)

        (placeholder,) = [
            n for n in loaded.active_chain if isinstance(n, UnreadableRecord)
        ]
        assert placeholder.role == "unreadable"
        assert not isinstance(placeholder, Message)
        assert not isinstance(placeholder, WingEvent)
        assert placeholder not in cm.get_context_window()
        assert placeholder not in cm.get_active_events(pending_ask_ids={"call-1"})
        # /rewind 候选是完整链上的 user 消息——占位不在其中
        assert placeholder.uuid not in {
            target["uuid"] for target in cm.get_branch_targets()
        }

    def test_record_without_uuid_leaves_no_placeholder(self, tmp_dir, wing_warnings):
        """没有 uuid 的记录桥接不了（不可能是谁的 parent_uuid）→ 跳过不变。"""
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "hi", "uuid": "u1"},
                {"role": "user", "content_blocks": [{"type": "text", "text": "bad"}]},
                {"role": "user", "content": "after", "uuid": "u3", "parent_uuid": "u1"},
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        assert [node.uuid for node in loaded.active_chain] == ["u1", "u3"]
        assert not any(isinstance(n, UnreadableRecord) for n in loaded.active_chain)
        assert any(
            "history record skipped (unreadable)" in line and "uuid=None" in line
            for line in wing_warnings
        ), wing_warnings

    def test_placeholder_tip_stays_appendable_and_is_not_rewindable(self, tmp_dir):
        """坏记录是最后一条：链尖是占位，续写接在它身上；它不可 rewind。"""
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "hi", "uuid": "u1"},
                {
                    "role": "user",
                    "uuid": "u2",
                    "parent_uuid": "u1",
                    "content_blocks": [{"type": "text", "text": "bad"}],
                },
            ]
        )
        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )
        assert isinstance(loaded.active_chain[-1], UnreadableRecord)
        assert loaded.last_uuid == "u2"

        tail = Message(role="assistant", content_blocks=[TextBlock(text="next")])
        loaded.append(tail)
        assert tail.parent_uuid == "u2"
        assert [m.content for m in _cm(loaded).get_context_window()] == ["hi", "next"]

        # set_tip 到占点上：窗口里没有它（它不是消息），链照常从它回溯
        loaded.set_tip("u2")
        cm = _cm(loaded)
        assert [node.uuid for node in loaded.active_chain] == ["u1", "u2"]
        assert [m.content for m in cm.get_context_window()] == ["hi"]
        # 回退目标必须是消息节点——占位节点明确报错而不是静默回退到别处
        with pytest.raises(ValueError, match="not a message node"):
            cm.rewind("u2")

    def test_unreadable_compact_node_keeps_unzip_last_uuid(self, tmp_dir):
        """坏掉的压缩节点：unzip_last_uuid 原样带上 → 仍能回到压缩之前。"""
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "old", "uuid": "u1"},
                {
                    "role": "assistant",
                    "uuid": "u2",
                    "parent_uuid": "u1",
                    "content_blocks": [{"type": "text", "text": "old reply"}],
                },
                # 压缩节点（user 摘要）读不回来：链上的起点只剩占位
                {
                    "role": "user",
                    "uuid": "cu",
                    "parent_uuid": None,
                    "unzip_last_uuid": "u2",
                    "content_blocks": [{"type": "text", "text": "[Compact] summary"}],
                },
                {"role": "user", "content": "tail", "uuid": "rt", "parent_uuid": "cu"},
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        # 活跃链从占位（压缩节点）开始：压缩前区间不在活跃链上
        assert [node.uuid for node in loaded.active_chain] == ["cu", "rt"]
        (placeholder,) = [
            n for n in loaded.active_chain if isinstance(n, UnreadableRecord)
        ]
        assert placeholder.unzip_last_uuid == "u2"
        # 完整链仍能跨过坏掉的压缩节点回溯到压缩前（/rewind、/fork 的候选据此列出）
        assert [node.uuid for node in loaded.walk_full_chain()] == [
            "u1",
            "u2",
            "cu",
            "rt",
        ]

    def test_placeholder_does_not_clobber_an_already_loaded_node(self, tmp_dir):
        """重复 uuid 的日志：占位不顶掉已经读到的好节点（last-write-wins 不吞消息）。"""
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "hi", "uuid": "u1"},
                {
                    "role": "user",
                    "uuid": "u2",
                    "parent_uuid": "u1",
                    "content_blocks": [{"type": "text", "text": "bad"}],
                },
                {
                    # 同 uuid 的重复记录——这次是读不回来的那条
                    "role": "user",
                    "uuid": "u1",
                    "content_blocks": [{"type": "text", "text": "bad again"}],
                },
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        head = loaded.find("u1")
        assert isinstance(head, Message)
        assert head.content == "hi"
        assert isinstance(loaded.find("u2"), UnreadableRecord)

    def test_unknown_event_in_the_middle_keeps_the_prefix(self, tmp_dir):
        """未知事件 type 在链中间：前向容忍（不进窗口）但同样不吞前缀。"""
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "hi", "uuid": "u1"},
                {
                    "role": "event",
                    "type": "from_the_future",
                    "uuid": "e1",
                    "parent_uuid": "u1",
                },
                {
                    "role": "assistant",
                    "uuid": "a1",
                    "parent_uuid": "e1",
                    "content_blocks": [{"type": "text", "text": "done"}],
                },
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        chain = loaded.active_chain
        assert [node.uuid for node in chain] == ["u1", "e1", "a1"]
        assert isinstance(chain[1], UnreadableRecord)
        assert chain[1].kind == "from_the_future"
        assert [m.content for m in _cm(loaded).get_context_window()] == ["hi", "done"]

    def test_unreadable_first_record_is_a_root_placeholder(self, tmp_dir):
        """坏记录是第一条：占位是链的根，后面的记录照常接在它身上。"""
        FileMessageLog(tmp_dir).append(
            [
                {
                    "role": "user",
                    "uuid": "u0",
                    "content_blocks": [{"type": "text", "text": "bad"}],
                },
                {"role": "user", "content": "hi", "uuid": "u1", "parent_uuid": "u0"},
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        chain = loaded.active_chain
        assert [node.uuid for node in chain] == ["u0", "u1"]
        assert isinstance(chain[0], UnreadableRecord)
        assert chain[0].parent_uuid is None
        assert [m.content for m in _cm(loaded).get_context_window()] == ["hi"]

    @pytest.mark.parametrize("bad_uuid", ["", 7, None])
    def test_uuid_that_cannot_be_bridged_is_skipped(self, tmp_dir, bad_uuid):
        """空串 / 非字符串 / 缺席的 uuid 桥接不了（没人能指着它）→ 不建占位。"""
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "hi", "uuid": "u1"},
                {
                    "role": "user",
                    "uuid": bad_uuid,
                    "parent_uuid": "u1",
                    "content_blocks": [{"type": "text", "text": "bad"}],
                },
                {"role": "user", "content": "after", "uuid": "u3", "parent_uuid": "u1"},
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        assert [node.uuid for node in loaded.active_chain] == ["u1", "u3"]
        assert not any(isinstance(n, UnreadableRecord) for n in loaded.active_chain)

    def test_placeholder_cannot_be_persisted(self, tmp_dir):
        """写路径拒绝占位节点：它永远不会被写进 history.jsonl（自我污染）。

        load 只读：占位活在内存链上，落盘侧一个字节不变。
        """
        FileMessageLog(tmp_dir).append(self.PREFIX)
        history = tmp_dir / "history.jsonl"
        before = history.read_bytes()

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )
        (placeholder,) = [
            n for n in loaded.active_chain if isinstance(n, UnreadableRecord)
        ]
        assert history.read_bytes() == before

        tl: TrackedList[ChainNode] = TrackedList(FileMessageLog(tmp_dir))
        for write in (tl.append, tl.append_detached):
            with pytest.raises(TypeError, match="load-only"):
                write(placeholder)
        with pytest.raises(TypeError, match="load-only"):
            tl.extend_detached([placeholder])
        assert history.read_bytes() == before

    def test_reload_round_trip_after_appending_to_a_placeholder_tip(self, tmp_dir):
        """占位链尖上续写 → 重新加载：占位与续写都在，拓扑连得上。"""
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "hi", "uuid": "u1"},
                {
                    "role": "user",
                    "uuid": "u2",
                    "parent_uuid": "u1",
                    "content_blocks": [{"type": "text", "text": "bad"}],
                },
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )
        tail = Message(role="assistant", content_blocks=[TextBlock(text="next")])
        loaded.append(tail)

        reloaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )
        chain = reloaded.active_chain
        assert [node.uuid for node in chain] == ["u1", "u2", tail.uuid]
        assert isinstance(chain[1], UnreadableRecord)
        # 落盘记录里没有占位节点（写路径只写了续写的那条）
        assert [r["role"] for r in _read_history(tmp_dir)] == [
            "user",
            "user",
            "assistant",
        ]

    @pytest.mark.parametrize(
        "records",
        [
            pytest.param(
                [
                    {
                        "role": "user",
                        "uuid": "u1",
                        "parent_uuid": "u1",  # 自环
                        "content_blocks": [{"type": "text", "text": "bad"}],
                    }
                ],
                id="self-loop",
            ),
            pytest.param(
                [
                    {
                        "role": "user",
                        "uuid": "a",
                        "parent_uuid": "b",
                        "content_blocks": [{"type": "text", "text": "bad"}],
                    },
                    {"role": "user", "content": "b", "uuid": "b", "parent_uuid": "a"},
                ],
                id="two-node-cycle",
            ),
        ],
    )
    def test_cyclic_topology_terminates(self, tmp_dir, records):
        """拓扑成环的损坏日志：截断链而不是挂死（占位会把坏拓扑接进内存 map）。"""
        FileMessageLog(tmp_dir).append(records)

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        assert loaded.active_chain
        assert loaded.walk_full_chain()

    @pytest.mark.parametrize("parent", [None, "ghost-uuid"])
    def test_tail_bad_record_does_not_hijack_the_tip(self, tmp_dir, parent):
        """尾部坏记录的 parent 缺失 / 悬空：占位不当叶，健康会话就是整个窗口。

        占位只是断点的桥：让一条没有 parent 链接的尾部占位当叶，会把整段健康
        会话从窗口 / 分支候选 / 完整链里一起挡掉（悬挂 tip）。
        """
        bad: dict = {
            "role": "user",
            "uuid": "bad1",
            "content_blocks": [{"type": "text", "text": "bad"}],
        }
        if parent is not None:
            bad["parent_uuid"] = parent
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "hello", "uuid": "u1"},
                {
                    "role": "assistant",
                    "uuid": "u2",
                    "parent_uuid": "u1",
                    "content_blocks": [{"type": "text", "text": "reply"}],
                },
                bad,
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )
        cm = _cm(loaded)

        assert [node.uuid for node in loaded.active_chain] == ["u1", "u2"]
        assert [m.content for m in cm.get_context_window()] == ["hello", "reply"]
        assert [target["uuid"] for target in cm.get_branch_targets()] == [
            "u1",
            "current",
        ]
        assert [node.uuid for node in loaded.walk_full_chain()] == ["u1", "u2"]
        # 续写接在健康链尖上，而不是占位上
        tail = Message(role="user", content="next")
        loaded.append(tail)
        assert tail.parent_uuid == "u2"

    def test_unreadable_assistant_holds_back_its_tool_result(self, tmp_dir):
        """坏 assistant（旧扁平形态，带 ``tool_calls``）：其 tool 结果不进窗口。

        占位只接拓扑，不修配对——那条可读的 tool 结果仍是孤儿，所以一并降级
        （链上仍是占位，拓扑不断）。
        """
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "hello", "uuid": "u1"},
                {
                    "role": "assistant",
                    "content": "flat",
                    "uuid": "a1",
                    "parent_uuid": "u1",
                    "tool_calls": [{"id": "call-1", "name": "Bash", "arguments": "{}"}],
                },
                {
                    "role": "tool",
                    "tool_call_id": "call-1",
                    "content": "hi",
                    "uuid": "t1",
                    "parent_uuid": "a1",
                },
                {
                    "role": "assistant",
                    "uuid": "a2",
                    "parent_uuid": "t1",
                    "content_blocks": [{"type": "text", "text": "done"}],
                },
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        assert [node.uuid for node in loaded.active_chain] == ["u1", "a1", "t1", "a2"]
        assert isinstance(loaded.find("t1"), UnreadableRecord)
        window = _cm(loaded).get_context_window()
        assert [m.role for m in window] == ["user", "assistant"]
        assert [m.content for m in window] == ["hello", "done"]

    def test_unreadable_tool_result_holds_back_its_assistant(self, tmp_dir):
        """坏 tool 结果：宿主 assistant 那一对都不进窗口（不留无应答的 tool_use）。"""
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "hello", "uuid": "u1"},
                {
                    "role": "assistant",
                    "uuid": "a1",
                    "parent_uuid": "u1",
                    "content_blocks": [
                        {"type": "text", "text": "running"},
                        {
                            "type": "tool_use",
                            "id": "call-1",
                            "name": "Bash",
                            "input": {},
                        },
                    ],
                },
                {
                    "role": "tool",
                    "tool_call_id": "call-1",
                    "uuid": "t1",
                    "parent_uuid": "a1",
                    "content_blocks": [{"type": "text", "text": "bad"}],
                },
                {
                    "role": "assistant",
                    "uuid": "a2",
                    "parent_uuid": "t1",
                    "content_blocks": [{"type": "text", "text": "done"}],
                },
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        assert [node.uuid for node in loaded.active_chain] == ["u1", "a1", "t1", "a2"]
        assert isinstance(loaded.find("a1"), UnreadableRecord)
        window = _cm(loaded).get_context_window()
        assert [m.role for m in window] == ["user", "assistant"]
        assert [m.tool_calls for m in window] == [None, None]

    def test_bad_tool_result_holds_back_every_sibling_tool_result(self, tmp_dir):
        """一次多调用：一条 tool 结果坏了，那轮 assistant 名下的结果全部降级。

        只摘掉坏的那条，其余配对结果会反过来变成孤儿。
        """
        FileMessageLog(tmp_dir).append(
            [
                {"role": "user", "content": "hello", "uuid": "u1"},
                {
                    "role": "assistant",
                    "uuid": "a1",
                    "parent_uuid": "u1",
                    "content_blocks": [
                        {
                            "type": "tool_use",
                            "id": "call-1",
                            "name": "Bash",
                            "input": {},
                        },
                        {
                            "type": "tool_use",
                            "id": "call-2",
                            "name": "Bash",
                            "input": {},
                        },
                    ],
                },
                {
                    "role": "tool",
                    "tool_call_id": "call-1",
                    "content": "ok",
                    "uuid": "t1",
                    "parent_uuid": "a1",
                },
                {
                    "role": "tool",
                    "tool_call_id": "call-2",
                    "uuid": "t2",
                    "parent_uuid": "t1",
                    "content_blocks": [{"type": "text", "text": "bad"}],
                },
                {
                    "role": "assistant",
                    "uuid": "a2",
                    "parent_uuid": "t2",
                    "content_blocks": [{"type": "text", "text": "done"}],
                },
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        assert [node.uuid for node in loaded.active_chain] == [
            "u1",
            "a1",
            "t1",
            "t2",
            "a2",
        ]
        assert isinstance(loaded.find("a1"), UnreadableRecord)
        assert isinstance(loaded.find("t1"), UnreadableRecord)
        assert isinstance(loaded.find("t2"), UnreadableRecord)
        window = _cm(loaded).get_context_window()
        assert [m.role for m in window] == ["user", "assistant"]
        assert [m.content for m in window] == ["hello", "done"]

    def test_rewind_across_a_cyclic_topology_raises(self, tmp_dir):
        """环拓扑下的 /rewind：明确报错而不是死循环挂住事件循环。"""
        FileMessageLog(tmp_dir).append(
            [
                {
                    "role": "user",
                    "uuid": "p1",
                    "parent_uuid": "p2",
                    "content_blocks": [{"type": "text", "text": "bad"}],
                },
                {
                    "role": "user",
                    "uuid": "p2",
                    "parent_uuid": "p1",
                    "content_blocks": [{"type": "text", "text": "bad"}],
                },
                {"role": "user", "content": "hi", "uuid": "m1", "parent_uuid": "p1"},
            ]
        )

        loaded: TrackedList[ChainNode] = TrackedList.load(
            FileMessageLog(tmp_dir), Message
        )

        assert [node.uuid for node in loaded.active_chain] == ["p2", "p1", "m1"]
        with pytest.raises(ValueError, match="loops back"):
            _cm(loaded).rewind("m1")
