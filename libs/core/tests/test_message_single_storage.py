"""Message 单一存储测试——每条消息只有一种存储形态。

锁定核心决策：消灭双存储与手动同步（sync_flat_from_blocks）。

- assistant：块数组是唯一存储，content / reasoning_content / tool_calls 是实时
  派生访问器（扁平入参被拒绝、记录里不出现派生扁平字段）；
- 非 assistant：扁平 content 是唯一存储（块数组被拒绝——块进字段就不进请求体）。
"""

import pytest

from wing.schema import (
    ContentBlock,
    Message,
    TextBlock,
    ThinkingBlock,
    ToolCall,
    ToolUseBlock,
)


def _assistant_msg() -> Message:
    return Message(
        role="assistant",
        content_blocks=[
            ThinkingBlock(thinking="let me think", signature="sig1"),
            TextBlock(text="hello "),
            TextBlock(text="world"),
            ThinkingBlock(thinking="encrypted", signature="payload", redacted=True),
            ToolUseBlock(id="t1", name="bash", input={"command": "ls"}),
        ],
    )


class TestDerivedAccessors:
    def test_content_joins_text_blocks(self):
        assert _assistant_msg().content == "hello world"

    def test_reasoning_content_joins_non_redacted_thinking(self):
        # redacted 块的 payload 不是推理文本，不进派生串
        assert _assistant_msg().reasoning_content == "let me think"

    def test_tool_calls_extracted_from_blocks(self):
        tcs = _assistant_msg().tool_calls
        assert tcs is not None and len(tcs) == 1
        assert tcs[0].name == "bash" and tcs[0].arguments == {"command": "ls"}

    def test_empty_blocks_derive_none(self):
        m = Message(role="assistant")
        assert m.content is None
        assert m.reasoning_content is None
        assert m.tool_calls is None

    def test_derivation_is_live_after_block_mutation(self):
        """修改块数组后派生字段实时一致——无需任何同步调用。"""
        m = _assistant_msg()
        blocks = m.content_blocks
        assert blocks is not None
        remaining: list[ContentBlock] = [
            b for b in blocks if not isinstance(b, ThinkingBlock)
        ]
        m.content_blocks = remaining
        assert m.reasoning_content is None
        assert m.content == "hello world"
        assert len(m.tool_calls or []) == 1

    def test_assistant_flat_setters_rejected(self):
        m = _assistant_msg()
        with pytest.raises(AttributeError):
            m.content = "x"
        with pytest.raises(AttributeError):
            m.tool_calls = []


class TestNonAssistantStorage:
    def test_user_message_stores_content(self):
        m = Message(role="user", content="question")
        assert m.content == "question"
        assert m.content_blocks is None

    def test_user_content_setter_writes_storage(self):
        m = Message(role="user", content="a")
        m.content = "b"
        assert m.content == "b"

    def test_tool_message_round_trip(self):
        m = Message(role="tool", tool_call_id="t1", content="result")
        m.content = "result2"
        assert Message.model_validate(m.model_dump()).content == "result2"

    def test_content_blocks_rejected(self):
        """非 assistant 携带块数组 → raise（块进不了请求体，正文会凭空消失）。"""
        with pytest.raises(ValueError, match="flat content"):
            Message(role="user", content_blocks=[TextBlock(text="lost")])
        with pytest.raises(ValueError, match="flat content"):
            Message(
                role="tool", tool_call_id="c1", content_blocks=[TextBlock(text="x")]
            )
        with pytest.raises(ValueError, match="flat content"):
            Message(role="system", content_blocks=[TextBlock(text="x")])
        # 空数组同样是"携带"：它会把 content_blocks 键写进记录。
        with pytest.raises(ValueError, match="flat content"):
            Message(role="user", content_blocks=[])

    def test_content_blocks_record_is_rejected(self):
        """加载路径共用同一守卫：坏记录不静默通过。"""
        with pytest.raises(ValueError, match="content_blocks"):
            Message.model_validate(
                {
                    "role": "user",
                    "uuid": "u1",
                    "content_blocks": [{"type": "text", "text": "lost"}],
                }
            )

    def test_explicit_null_content_blocks_equals_absent(self):
        """显式 null 等同缺席（与 `exclude_none` / `canonical_record` 同一语义）。"""
        message = Message.model_validate(
            {"role": "user", "content": "ok", "content_blocks": None}
        )
        assert message.content == "ok"
        assert message.content_blocks is None
        assert "content_blocks" not in message.dump_for_history()
        # 构造路径同理：`__init__` 只把非 None 的入参放进 dict。
        assert Message(role="user", content="ok", content_blocks=None).content == "ok"


class TestSenderStorage:
    @pytest.mark.parametrize(
        "sender", ["user", "agent", "wake", "system", "compaction", "mixed"]
    )
    def test_user_sender_round_trips(self, sender):
        record = {"role": "user", "content": "hello", "sender": sender}
        message = Message.model_validate(record)
        assert message.sender == sender
        assert message.dump_for_history() == record
        assert message.to_openai() == {"role": "user", "content": "hello"}

    @pytest.mark.parametrize("role", ["assistant", "tool", "system"])
    def test_non_user_sender_is_rejected(self, role):
        with pytest.raises(ValueError, match="only user messages carry sender"):
            Message(role=role, sender="wake")
        with pytest.raises(ValueError, match="only user messages carry sender"):
            Message.model_validate({"role": role, "sender": "wake"})
        assert "sender" not in Message(role=role).dump_for_history()

    def test_unknown_sender_kind_is_rejected(self):
        with pytest.raises(ValueError, match="sender"):
            Message.model_validate({"role": "user", "sender": "other"})

    def test_missing_sender_stays_unknown_even_with_an_origin(self):
        record = {"role": "user", "content": "hello", "origin_session_id": "origin"}
        message = Message.model_validate(record)
        assert message.sender is None
        assert message.dump_for_history() == record


class TestAssistantConstruction:
    def test_flat_args_rejected(self):
        """扁平内容入参一律拒绝：块数组是唯一存储（不猜、不重建）。"""
        with pytest.raises(ValueError, match="content_blocks only"):
            Message(role="assistant", content="hi")
        with pytest.raises(ValueError, match="content_blocks only"):
            Message(role="assistant", reasoning_content="hmm")
        with pytest.raises(ValueError, match="content_blocks only"):
            Message(
                role="assistant",
                tool_calls=[ToolCall(id="x", name="n", arguments={"a": 1})],
            )

    def test_flat_args_rejected_even_with_blocks(self):
        with pytest.raises(ValueError, match="content_blocks only"):
            Message(
                role="assistant",
                content_blocks=[TextBlock(text="real")],
                content="ignored",
            )

    def test_empty_flat_values_are_rejected_too(self):
        """空串 / 空列表同样是"给了扁平入参"——不能被静默吞掉。"""
        with pytest.raises(ValueError, match="content_blocks only"):
            Message(role="assistant", content="")
        with pytest.raises(ValueError, match="content_blocks only"):
            Message(role="assistant", tool_calls=[])


class TestAssistantRecordShape:
    def test_record_carries_blocks_only(self):
        """assistant 记录只带 content_blocks——派生扁平字段是第二份存储。"""
        d = _assistant_msg().model_dump()
        assert d["content_blocks"] is not None
        assert "content" not in d
        assert "reasoning_content" not in d
        assert "tool_calls" not in d

    def test_dump_validate_round_trip_stable(self):
        record = _assistant_msg().model_dump()
        again = Message.model_validate(record).model_dump()
        assert again == record

    def test_flat_record_is_rejected(self):
        """只有扁平字段的记录（无块数组）不是本版本的记录形态。"""
        with pytest.raises(ValueError, match="content_blocks only"):
            Message.model_validate(
                {
                    "role": "assistant",
                    "content": "hi",
                    "reasoning_content": "hmm",
                    "tool_calls": [{"id": "x", "name": "n", "arguments": {"a": 1}}],
                    "uuid": "u1",
                }
            )

    def test_user_message_round_trip(self):
        record = {"role": "user", "content": "hello", "uuid": "u2"}
        m = Message.model_validate(record)
        assert m.content == "hello"
        assert Message.model_validate(m.model_dump()).content == "hello"
