"""Tests for ContextManager — 上下文管理。

核心场景：
1. add_message / add_messages: 基本消息管理
2. get_messages_for_llm: 返回活跃链 + system_prompt
3. compact: 压缩节点 + relink 行
4. rewind: 追加回退行，返回 draft
5. get_branch_targets: 活跃链上的 user 消息列表
"""

import json
from pathlib import Path

import pytest

from _support import default_compactor, make_cm
from wing.context import ContextManager
from wing.chain import TrackedList
from wing.store.file import FileMessageLog
from wing.schema import ChainNode, LLMUsage, Message, TextBlock


def _contents(nodes: list) -> list:
    """提取链节点的 Message content（窄化 ChainNode → Message，事件跳过）。"""
    return [n.content or "" for n in nodes if isinstance(n, Message)]


def _read_history(path: Path) -> list[dict]:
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


def _make_cm(tmp_dir: Path, session_id: str | None = None) -> ContextManager:
    """Create a ContextManager for testing under tmp_dir."""
    return make_cm(
        tmp_dir,
        session_id=session_id or "test-session",
        compactor=default_compactor(),
    )


# ── 1. 基本消息管理 ──────────────────────────


class TestBasicMessageManagement:
    def test_add_message(self, tmp_dir):
        cm = _make_cm(tmp_dir)
        msg = Message(role="user", content="hello")
        cm.add_message(msg)

        assert msg.uuid is not None
        assert len(cm._messages) == 1

    def test_add_messages(self, tmp_dir):
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="hello"),
            Message(role="assistant", content_blocks=[TextBlock(text="hi")]),
        ]
        cm.add_messages(msgs)

        assert len(cm._messages) == 2
        assert msgs[1].parent_uuid == msgs[0].uuid

    @pytest.mark.asyncio
    async def test_get_messages_for_llm_includes_system_prompt(self, tmp_dir):
        from wing.provider.base import ModelProvider

        cm = _make_cm(tmp_dir)
        cm.add_message(Message(role="user", content="hello"))

        class _StubProvider(ModelProvider):
            async def _generate(
                self,
                messages,
                model,
                tools=None,
                stream=False,
                accumulator=None,
                options=None,
            ):
                yield  # pragma: no cover

        prov = _StubProvider()
        llm_msgs = (
            await cm.get_messages_for_llm(
                model="test", model_provider=prov, current_tools=lambda: []
            )
        ).messages
        assert len(llm_msgs) == 2  # system + user
        assert llm_msgs[0].role == "system"
        assert "helpful assistant" in (llm_msgs[0].content or "")
        assert llm_msgs[1].content == "hello"

    def test_append_system_prompt_composition_order(self, tmp_dir):
        """append_system_prompt 拼在 base 之后、rules/skills 之前。"""
        cm = _make_cm(tmp_dir)
        cm.setin_system_prompt = "BASE"
        cm._rules_prompt = "RULES"
        cm._skills_prompt = "SKILLS"

        cm.set_system_prompt_fragment("test", "first", "  first  ")
        cm.set_system_prompt_fragment("test", "empty", "")
        cm.set_system_prompt_fragment("test", "second", "second")

        assert cm.append_system_prompt == "first\nsecond"
        assert cm.system_prompt.content == "BASE\n\nfirst\nsecond\n\nRULES\n\nSKILLS"

    def test_append_system_prompt_empty_parts_skipped(self, tmp_dir):
        """append / rules / skills 为空时不留下空段（拼接不产生多余分隔符）。"""
        cm = _make_cm(tmp_dir)
        cm.setin_system_prompt = "BASE"
        assert cm.system_prompt.content == "BASE"

    def test_get_context_window(self, tmp_dir):
        cm = _make_cm(tmp_dir)
        cm.add_message(Message(role="user", content="hello"))
        cm.add_message(Message(role="assistant", content_blocks=[TextBlock(text="hi")]))

        window = cm.get_context_window()
        assert len(window) == 2
        assert window[0].content == "hello"
        assert window[1].content == "hi"


# ── 2. Compact ────────────────────────────────


class TestCompact:
    def test_compact_writes_compact_node_and_relink_tail(self, tmp_dir):
        """compact 写入压缩节点 + relink tail 行到 JSONL。"""
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="old1"),
            Message(role="assistant", content_blocks=[TextBlock(text="old2")]),
            Message(role="user", content="tail1"),
            Message(role="assistant", content_blocks=[TextBlock(text="tail2")]),
        ]
        cm.add_messages(msgs)

        # 手动触发 compact
        cut_idx = 2
        compact_node = Message(
            role="user",
            content="[Compact] summary of old1 and old2",
            parent_uuid=None,
            unzip_last_uuid=msgs[1].uuid,
        )
        compact_node.uuid = "compact-uuid"

        relink_tail = []
        prev_uuid = compact_node.uuid
        for i in range(cut_idx, len(msgs)):
            original = msgs[i]
            relinked = original.model_copy(update={"parent_uuid": prev_uuid})
            relinked.uuid = f"relink-{i}"
            relink_tail.append(relinked)
            prev_uuid = relinked.uuid

        cm._messages.append_detached(compact_node)
        for msg in relink_tail:
            cm._messages.append_detached(msg)
        tail_uuid = relink_tail[-1].uuid
        assert tail_uuid is not None
        cm._messages.set_tip(tail_uuid)

        entries = _read_history(tmp_dir / "test-session")
        assert len(entries) == 7  # 原始 4 + compact + 2 relink

        compact_entry = [e for e in entries if e.get("uuid") == "compact-uuid"][0]
        # compact 根节点 parent_uuid=None → 存储记录剥除该 null 键
        assert "parent_uuid" not in compact_entry
        assert compact_entry["unzip_last_uuid"] == msgs[1].uuid

        relink1 = [e for e in entries if e.get("uuid") == "relink-2"][0]
        assert relink1["parent_uuid"] == "compact-uuid"
        assert relink1["content"] == "tail1"

    def test_compact_context_window(self, tmp_dir):
        """compact 后上下文窗口 = [compact_node, relink_tail...]。"""
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="old1"),
            Message(role="assistant", content_blocks=[TextBlock(text="old2")]),
            Message(role="user", content="tail1"),
        ]
        cm.add_messages(msgs)

        compact_node = Message(
            role="user",
            content="[Compact] summary",
            parent_uuid=None,
            unzip_last_uuid=msgs[1].uuid,
        )
        compact_node.uuid = "cu"
        relinked = Message(role="user", content="tail1", parent_uuid="cu")
        relinked.uuid = "rt"

        cm._messages.append_detached(compact_node)
        cm._messages.append_detached(relinked)
        cm._messages.set_tip("rt")

        window = cm.get_context_window()
        assert len(window) == 2
        assert window[0].content == "[Compact] summary"
        assert window[1].content == "tail1"


# ── 3. Rewind ─────────────────────────────────


class TestRewind:
    @pytest.mark.parametrize(
        ("role", "usage", "model_name", "expected_model"),
        [
            ("user", None, None, None),
            ("assistant", None, "original-model", "original-model"),
            ("assistant", LLMUsage(model="usage-model"), None, "usage-model"),
            ("assistant", None, None, None),
        ],
    )
    def test_rewind_preserves_memory_origin(
        self, tmp_dir, role, usage, model_name, expected_model
    ):
        cm = _make_cm(tmp_dir)
        parent = Message(
            role=role,
            content="input" if role == "user" else None,
            content_blocks=[TextBlock(text="reply")] if role == "assistant" else None,
            workspace="/original",
            usage=usage,
            model_name=model_name,
        )
        target = Message(role="user", content="draft")
        cm.add_messages([parent, target])
        assert target.uuid is not None
        assert cm.rewind(target.uuid) == "draft"
        copy = _read_history(tmp_dir / "test-session")[-1]
        assert copy["workspace"] == "/original"
        assert copy.get("model_name") == expected_model
        assert "usage" not in copy
        assert copy["usage_boundary_uuid"] == copy["uuid"]

    def test_rewind_appends_line_and_returns_draft(self, tmp_dir):
        """rewind 追加回退行到 JSONL，返回 craft content 作为 draft。"""
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="hello"),
            Message(role="assistant", content_blocks=[TextBlock(text="hi")]),
            Message(role="user", content="question"),
        ]
        cm.add_messages(msgs)

        target_uuid = msgs[2].uuid
        draft = cm.rewind(target_uuid)  # ty: ignore[invalid-argument-type]

        assert draft == "question"

        entries = _read_history(tmp_dir / "test-session")
        assert len(entries) == 4  # 原始 3 条 + 1 条回退行

        rewind_entry = entries[-1]
        # 记录只存 content_blocks（派生字段不落盘），content 经 Message 派生
        assert Message.model_validate(rewind_entry).content == "hi"
        assert rewind_entry["role"] == "assistant"
        assert rewind_entry["parent_uuid"] == msgs[0].uuid  # 祖父 uuid

    def test_rewind_to_first_message_after_compact_keeps_region_reachable(
        self, tmp_dir
    ):
        """回退到压缩后的第一条消息：回退行带上 unzip，压缩前区间不消失。

        回退行复制的是目标的 parent——parent 是压缩节点时，`unzip_last_uuid`
        是"被压缩区间在哪"的唯一编码，丢了会让压缩前区间（乃至整段历史）从
        /rewind、/fork 候选里消失。

        同时回退行自己成了新链的根：usage 边界重设为自己（`usage_boundary_uuid`），
        此后落链的 usage 都是新事实——继承旧边界会指向被这次回退剪掉的节点，让
        token 口径永久退回估算。
        """
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="old1"),
            Message(role="assistant", content_blocks=[TextBlock(text="old2")]),
        ]
        cm.add_messages(msgs)

        compact_node = Message(
            role="user",
            content="[Compact] summary",
            sender="compaction",
            parent_uuid=None,
        )
        compact_node.uuid = "cu"
        compact_node.unzip_last_uuid = msgs[1].uuid
        compact_node.usage_boundary_uuid = "cu"
        first = Message(role="user", content="first post compact", parent_uuid="cu")
        first.uuid = "u2"
        cm._messages.append_detached(compact_node)
        cm._messages.append_detached(first)
        cm._messages.set_tip("u2")
        assert [target["content"] for target in cm.get_branch_targets()] == [
            "old1",
            "[Compact] summary",
            "first post compact",
            "(current)",
        ]

        draft = cm.rewind("u2")
        assert cm.get_context_window()[-1].sender == "compaction"
        assert draft == "first post compact"

        rewind_entry = _read_history(tmp_dir / "test-session")[-1]
        assert Message.model_validate(rewind_entry).content == "[Compact] summary"
        assert rewind_entry["unzip_last_uuid"] == msgs[1].uuid
        # 新链的根：边界重设为自己（不是旧边界 "cu"——它已不在链上）。
        assert rewind_entry["usage_boundary_uuid"] == rewind_entry["uuid"]
        assert cm._last_prompt_tokens() is None
        # 回退之后的真实 usage 是当前窗口的事实，不因旧边界被否掉。
        cm.add_message(
            Message(
                role="assistant",
                content_blocks=[TextBlock(text="post rewind")],
                usage=LLMUsage(prompt_tokens=42, completion_tokens=1),
            )
        )
        assert cm._last_prompt_tokens() == 42
        assert [target["content"] for target in cm.get_branch_targets()] == [
            "old1",
            "[Compact] summary",
            "(current)",
        ]

    def test_rewind_context_window(self, tmp_dir):
        """rewind 后上下文窗口从回退行重建。"""
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="hello"),
            Message(role="assistant", content_blocks=[TextBlock(text="hi")]),
            Message(role="user", content="question"),
        ]
        cm.add_messages(msgs)

        cm.rewind(msgs[2].uuid)  # ty: ignore[invalid-argument-type]

        window = cm.get_context_window()
        assert len(window) == 2
        assert window[0].content == "hello"
        assert window[1].content == "hi"

    def test_rewind_to_first_message(self, tmp_dir):
        """rewind 到第一条消息，上下文窗口只包含回退行。"""
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="hello"),
            Message(role="assistant", content_blocks=[TextBlock(text="hi")]),
        ]
        cm.add_messages(msgs)

        draft = cm.rewind(msgs[0].uuid)  # ty: ignore[invalid-argument-type]
        assert draft == "hello"

        window = cm.get_context_window()
        assert len(window) == 1
        assert window[0].parent_uuid is None

    def test_rewind_invalid_uuid(self, tmp_dir):
        """rewind 到不存在的 uuid 抛出 ValueError。"""
        cm = _make_cm(tmp_dir)
        cm.add_message(Message(role="user", content="hello"))
        with pytest.raises(ValueError):
            cm.rewind("nonexistent-uuid")

    def test_rewind_then_continue(self, tmp_dir):
        """rewind 后追加新消息，新消息从回退行继续。"""
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="hello"),
            Message(role="assistant", content_blocks=[TextBlock(text="hi")]),
            Message(role="user", content="question"),
        ]
        cm.add_messages(msgs)

        cm.rewind(msgs[2].uuid)  # ty: ignore[invalid-argument-type]

        new_msg = Message(
            role="assistant", content_blocks=[TextBlock(text="new answer")]
        )
        cm.add_message(new_msg)

        window = cm.get_context_window()
        assert len(window) == 3
        assert window[0].content == "hello"
        assert window[1].content == "hi"
        assert window[2].content == "new answer"

    def test_rewind_to_compressed_message(self, tmp_dir):
        """rewind 可以回退到被压缩的消息（通过 find 在 JSONL 中定位）。"""
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="old1"),
            Message(role="assistant", content_blocks=[TextBlock(text="old2")]),
            Message(role="user", content="tail1"),
        ]
        cm.add_messages(msgs)

        # 模拟 compact
        compact_node = Message(
            role="user",
            content="[Compact]",
            parent_uuid=None,
            unzip_last_uuid=msgs[1].uuid,
        )
        compact_node.uuid = "cu"
        relinked = Message(role="user", content="tail1", parent_uuid="cu")
        relinked.uuid = "rt"
        cm._messages.append_detached(compact_node)
        cm._messages.append_detached(relinked)
        cm._messages.set_tip("rt")

        # rewind 到被压缩的 old1
        draft = cm.rewind(msgs[0].uuid)  # ty: ignore[invalid-argument-type]
        assert draft == "old1"

        # 上下文窗口只包含回退行（old1 是根消息）
        window = cm.get_context_window()
        assert len(window) == 1
        assert window[0].parent_uuid is None


# ── 4. get_branch_targets ─────────────────────


class TestGetBranchTargets:
    def test_branch_targets_from_active_chain(self, tmp_dir):
        """get_branch_targets 只返回活跃链上的 user 消息。"""
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="hello"),
            Message(role="assistant", content_blocks=[TextBlock(text="hi")]),
            Message(role="user", content="question"),
        ]
        cm.add_messages(msgs)

        targets = cm.get_branch_targets()
        # 2 user messages in active chain + (current)
        assert len(targets) == 3
        user_targets = [t for t in targets if t["uuid"] != "current"]
        assert len(user_targets) == 2
        assert user_targets[0]["uuid"] == msgs[0].uuid
        assert user_targets[1]["uuid"] == msgs[2].uuid

    def test_branch_targets_after_rewind(self, tmp_dir):
        """rewind 后 get_branch_targets 只返回新活跃链上的 user 消息。"""
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="hello"),
            Message(role="assistant", content_blocks=[TextBlock(text="hi")]),
            Message(role="user", content="question"),
        ]
        cm.add_messages(msgs)

        # rewind 到 question，活跃链变为 hello -> hi(rewind)
        cm.rewind(msgs[2].uuid)  # ty: ignore[invalid-argument-type]

        targets = cm.get_branch_targets()
        # 只有 hello 在活跃链上 + (current)
        assert len(targets) == 2
        user_targets = [t for t in targets if t["uuid"] != "current"]
        assert len(user_targets) == 1
        assert user_targets[0]["content"] == "hello"

    def test_branch_targets_after_compact(self, tmp_dir):
        """compact 后 get_branch_targets 包含压缩节点标记 + user 消息。"""
        cm = _make_cm(tmp_dir)
        msgs = [
            Message(role="user", content="old1"),
            Message(role="assistant", content_blocks=[TextBlock(text="old2")]),
            Message(role="user", content="tail1"),
        ]
        cm.add_messages(msgs)

        # 模拟 compact
        compact_node = Message(
            role="user",
            content="[Compact]",
            parent_uuid=None,
            unzip_last_uuid=msgs[1].uuid,
        )
        compact_node.uuid = "cu"
        relinked = Message(role="user", content="tail1", parent_uuid="cu")
        relinked.uuid = "rt"
        cm._messages.append_detached(compact_node)
        cm._messages.append_detached(relinked)
        cm._messages.set_tip("rt")

        targets = cm.get_branch_targets()
        # old1, [compact], tail1 + (current)
        assert len(targets) == 4
        # 第一个是 old1（完整链中的 user 消息）
        assert targets[0]["content"] == "old1"
        # 第二个是压缩节点标记
        assert targets[1]["uuid"] == "cu"
        assert targets[1]["content"].startswith("[Compact]")
        # 第三个是 tail1
        assert targets[2]["content"] == "tail1"
        # 最后是 (current)
        assert targets[3]["uuid"] == "current"

    def test_branch_targets_includes_current(self, tmp_dir):
        """get_branch_targets 末尾包含 (current) 选项。"""
        cm = _make_cm(tmp_dir)
        cm.add_message(Message(role="user", content="hello"))

        targets = cm.get_branch_targets()
        assert len(targets) == 2  # 1 user + (current)
        assert targets[-1]["uuid"] == "current"
        assert targets[-1]["content"] == "(current)"


# ── 12. Rules 文件跟踪 ──────────────────────────


def _make_cm_with_rules(tmp_dir: Path, rules_patterns: list[str]) -> ContextManager:
    """构造带 rules_patterns 的 ContextManager（复用 _make_cm 的组装方式）。"""
    from wing.context import Compactor

    sid = "test-session-rules"
    messages: TrackedList[ChainNode] = TrackedList(FileMessageLog(tmp_dir / sid))
    return ContextManager(
        session_id=sid,
        messages=messages,
        system_prompt="You are a helpful assistant.",
        compactor=Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000),
        rules_patterns=rules_patterns,
    )


class TestRulesFilesTracking:
    """_rules_files：实际匹配并成功读取的规则文件路径（AgentInfo 下发用）。"""

    def test_load_rules_records_matched_files(self, tmp_dir):
        """glob 匹配到的文件按序记录到 _rules_files。"""
        rules_dir = tmp_dir / "rules"
        rules_dir.mkdir()
        (rules_dir / "b.md").write_text("rule b", encoding="utf-8")
        (rules_dir / "a.md").write_text("rule a", encoding="utf-8")

        cm = _make_cm_with_rules(tmp_dir, [str(rules_dir / "*.md")])

        # sorted glob 顺序
        assert cm._rules_files == [
            str(rules_dir / "a.md"),
            str(rules_dir / "b.md"),
        ]
        assert "rule a" in cm._rules_prompt

    def test_unmatched_pattern_yields_empty_list(self, tmp_dir):
        """pattern 无匹配 → _rules_files 为空。"""
        cm = _make_cm_with_rules(tmp_dir, [str(tmp_dir / "nope" / "*.md")])
        assert cm._rules_files == []
        assert cm._rules_prompt == ""

    def test_no_patterns_yields_empty_list(self, tmp_dir):
        """未配置 rules → _rules_files 为空。"""
        cm = _make_cm(tmp_dir)
        assert cm._rules_files == []

    def test_reload_updates_rules_files(self, tmp_dir):
        """reload_skills_and_rules 后 _rules_files 与磁盘状态同步。"""
        rules_file = tmp_dir / "rule.md"
        rules_file.write_text("v1", encoding="utf-8")
        cm = _make_cm_with_rules(tmp_dir, [str(rules_file)])
        assert cm._rules_files == [str(rules_file)]

        # 磁盘变化后 reload → 记录更新（pattern 不再匹配）
        rules_file.unlink()
        cm.reload_skills_and_rules()
        assert cm._rules_files == []

    def test_get_skills_info_lists_rules_files(self, tmp_dir):
        """/skills 详情包含 rules patterns 与已加载文件。"""
        rules_file = tmp_dir / "rule.md"
        rules_file.write_text("rule content", encoding="utf-8")
        cm = _make_cm_with_rules(tmp_dir, [str(rules_file)])

        info = cm.get_skills_info()
        assert "Rules patterns:" in info
        assert str(rules_file) in info
        assert "已加载的 Rules 文件:" in info
