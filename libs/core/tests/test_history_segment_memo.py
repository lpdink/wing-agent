"""缓存探针的 history 段记忆（`schema.cache.SegmentMemo`）测试。

探针每次调用都为窗口里每条消息重算一次 `canonical_json` + `sha256`（实测占
`_build_body` 的 82%），而链 append-only、链上的 `Message` 不在原地改写——同一个
协议里，无媒体消息的段摘要是入链常量。

记忆的键是 **`(序列化协议, label)`**：`history:<uuid>:<role>` 在 openai / anthropic
两个 serializer 里是同一个 label，但同一条消息产出的 wire dict 完全不同（sha 与
chars 都逐条不同）——键里不带协议，切协议（`/model`）就会命中陈旧摘要。

覆盖：只算一次 / 请求体与探针输出不变 / 媒体消息与无 uuid 不记 / 有界 LRU /
跨协议不串 / `None` 不入表。
"""

from __future__ import annotations

import json
from typing import Any, Literal
from uuid import uuid4

import pytest

from wing.config import ModelSpec, ProviderConfig
from wing.context.compaction import _for_summary
from wing.provider.anthropic.provider import AnthropicProvider
from wing.provider.base import RequestOptions
from wing.provider.openai.provider import OpenAICompatProvider
from wing.schema import CachePart, CacheProbe, MediaRef, Message, TextBlock
from wing.schema import cache as cache_schema
from wing.schema.cache import SegmentMemo, history_label, history_segments

# ─────────────────────────────────────────────────────────────────────────────
# 构造工具
# ─────────────────────────────────────────────────────────────────────────────


def cfg(protocol: Literal["openai", "anthropic"]) -> ProviderConfig:
    return ProviderConfig(
        name=f"t-{protocol}",
        protocol=protocol,
        base_url="https://api.example.com",
        api_key="sk-test",
        explicit_cache_mode=False,
        models=[ModelSpec(name="m")],
    )


def make_provider(
    protocol: Literal["openai", "anthropic"],
) -> OpenAICompatProvider | AnthropicProvider:
    if protocol == "openai":
        return OpenAICompatProvider(cfg("openai"))
    return AnthropicProvider(cfg("anthropic"))


def make_messages() -> list[Message]:
    """一条 system + 三条非 system，**uuid 每次新出**（memo 按 uuid 记）。"""
    return [
        Message(role="system", content="SYS", uuid=str(uuid4())),
        Message(role="user", content="first ask", uuid=str(uuid4())),
        Message(
            role="assistant",
            content_blocks=[TextBlock(text="first answer")],
            uuid=str(uuid4()),
        ),
        Message(role="user", content="second ask", uuid=str(uuid4())),
    ]


def make_mixed_messages() -> list[Message]:
    """一条 system + 6 条无媒体消息（user / assistant / tool 混合）。

    两条协议都为这 6 条各产一段（label 逐条撞名）。
    """
    tool_call_id = f"call_{uuid4().hex[:8]}"
    return [
        Message(role="system", content="SYS", uuid=str(uuid4())),
        Message(role="user", content="ask one", uuid=str(uuid4())),
        Message(
            role="assistant",
            content_blocks=[TextBlock(text="working on it")],
            uuid=str(uuid4()),
        ),
        Message(
            role="tool",
            content="tool output",
            tool_call_id=tool_call_id,
            uuid=str(uuid4()),
        ),
        Message(role="user", content="ask two", uuid=str(uuid4())),
        Message(
            role="assistant",
            content_blocks=[TextBlock(text="final answer")],
            uuid=str(uuid4()),
        ),
        Message(role="user", content="ask three", uuid=str(uuid4())),
    ]


def history_parts(segments: list[CachePart]) -> list[CachePart]:
    return [segment for segment in segments if segment.label.startswith("history:")]


async def probe_build(
    protocol: Literal["openai", "anthropic"], messages: list[Message]
) -> tuple[dict, list[CachePart]]:
    """跑一次 `_build_body`（探针开着），返回 (body, 全部分段)。"""
    provider = make_provider(protocol)
    try:
        probe = CacheProbe()
        body = provider._build_body(
            messages, "m", None, False, RequestOptions(cache_probe=probe)
        )
        return body, probe.segments
    finally:
        await provider.aclose()


def spy_canonical_json(monkeypatch: pytest.MonkeyPatch) -> list[Any]:
    """把 `wing.schema.cache.canonical_json` 换成带计数的同一个函数。"""
    calls: list[Any] = []
    real = cache_schema.canonical_json

    def counting(obj: Any) -> str:
        calls.append(obj)
        return real(obj)

    monkeypatch.setattr(cache_schema, "canonical_json", counting)
    return calls


# ─────────────────────────────────────────────────────────────────────────────
# 1. 只算一次：第二轮不再为 history 段做 canonical_json
# ─────────────────────────────────────────────────────────────────────────────


class TestComputeOnce:
    @pytest.mark.asyncio
    @pytest.mark.parametrize("protocol", ["openai", "anthropic"])
    async def test_second_build_reuses_history_segments(self, monkeypatch, protocol):
        calls = spy_canonical_json(monkeypatch)
        provider = make_provider(protocol)
        messages = make_messages()  # 3 条非 system 消息 → 3 个 history 段
        try:
            provider._build_body(
                messages, "m", None, False, RequestOptions(cache_probe=CacheProbe())
            )
            first = len(calls)
            provider._build_body(
                messages, "m", None, False, RequestOptions(cache_probe=CacheProbe())
            )
        finally:
            await provider.aclose()
        assert first == 3 + 1  # 3 个 history 段 + system:wire
        # 第二次只剩 system:wire 还在算；没有记忆时这里会是 3（总数 8）
        assert len(calls) - first == 1

    @pytest.mark.asyncio
    async def test_body_and_probe_output_are_identical_across_builds(self):
        """第 2 次（全命中）与第 3 次（清空后现算）的 body / 分段逐字节相同。"""
        provider = OpenAICompatProvider(cfg("openai"))
        messages = make_messages()
        probes = [CacheProbe(), CacheProbe(), CacheProbe()]
        try:
            bodies = [
                provider._build_body(
                    messages, "m", None, False, RequestOptions(cache_probe=probe)
                )
                for probe in probes[:2]
            ]
            history_segments.clear()  # 第三次：memo 空，全部现算
            bodies.append(
                provider._build_body(
                    messages, "m", None, False, RequestOptions(cache_probe=probes[2])
                )
            )
        finally:
            await provider.aclose()
        first, second, fresh = probes
        dumps = [
            json.dumps(body, sort_keys=True, ensure_ascii=False) for body in bodies
        ]
        assert len(set(dumps)) == 1
        assert [p.key for p in second.segments] == [p.key for p in first.segments]
        assert [p.chars for p in second.segments] == [p.chars for p in first.segments]
        # 清空后现算的段与记忆命中的段逐字段相等（记忆不改任何事实）
        assert fresh.segments == second.segments


# ─────────────────────────────────────────────────────────────────────────────
# 2. 不能记的两条：有媒体 / uuid 缺失
# ─────────────────────────────────────────────────────────────────────────────


class TestNotMemoized:
    @pytest.mark.asyncio
    async def test_media_message_is_computed_every_build(self, monkeypatch):
        """有媒体 = 媒体投影随配置变 → 一律现算，且一段都不写进 memo。"""
        provider = OpenAICompatProvider(cfg("openai"))
        ref = MediaRef(id="a" * 64, mime="image/png", bytes=16, width=1, height=1)
        message = Message(role="user", content="look", media=[ref], uuid=str(uuid4()))
        target = history_label(message.uuid, "user")
        seen: list[str] = []
        real = provider.probe_part

        def recording(label: str, obj: Any, /) -> CachePart | None:
            seen.append(label)
            return real(label, obj)

        monkeypatch.setattr(provider, "probe_part", recording)
        try:
            for _ in range(2):
                provider._build_body(
                    [message],
                    "m",
                    None,
                    False,
                    RequestOptions(cache_probe=CacheProbe()),
                )
        finally:
            await provider.aclose()
        assert seen.count(target) == 2  # 两次都在算
        assert len(history_segments) == 0  # 一段都没入表

    @pytest.mark.asyncio
    async def test_uuidless_message_is_computed_every_build(self, monkeypatch):
        """`history:-:<role>` 会撞名 → 无 uuid 的消息一律现算。"""
        provider = OpenAICompatProvider(cfg("openai"))
        message = Message(role="user", content="anonymous")
        target = history_label(None, "user")
        seen: list[str] = []
        real = provider.probe_part

        def recording(label: str, obj: Any, /) -> CachePart | None:
            seen.append(label)
            return real(label, obj)

        monkeypatch.setattr(provider, "probe_part", recording)
        try:
            for _ in range(2):
                provider._build_body(
                    [message],
                    "m",
                    None,
                    False,
                    RequestOptions(cache_probe=CacheProbe()),
                )
        finally:
            await provider.aclose()
        assert seen.count(target) == 2
        assert len(history_segments) == 0


# ─────────────────────────────────────────────────────────────────────────────
# 3. 有界 LRU
# ─────────────────────────────────────────────────────────────────────────────


class TestSegmentMemo:
    @staticmethod
    def part(index: int) -> CachePart:
        return CachePart.text(f"history:{index}:user", f"content-{index}")

    def test_evicts_oldest_beyond_limit(self):
        memo = SegmentMemo(limit=3)
        for index in range(4):
            memo.put("openai", f"history:{index}:user", self.part(index))
        assert len(memo) == 3
        assert memo.get("openai", "history:0:user") is None
        assert memo.get("openai", "history:3:user") == self.part(3)

    def test_get_refreshes_recency(self):
        """`get` 把命中的键挪到最新——接下来淘汰的是别人，不是它。"""
        memo = SegmentMemo(limit=3)
        for index in range(3):
            memo.put("openai", f"history:{index}:user", self.part(index))
        assert memo.get("openai", "history:0:user") == self.part(0)
        memo.put("openai", "history:3:user", self.part(3))
        assert len(memo) == 3
        assert memo.get("openai", "history:1:user") is None
        assert memo.get("openai", "history:0:user") == self.part(0)

    def test_put_of_existing_key_does_not_grow(self):
        memo = SegmentMemo(limit=2)
        for _ in range(5):
            memo.put("openai", "history:same:user", self.part(0))
        assert len(memo) == 1

    def test_protocol_is_part_of_the_key(self):
        memo = SegmentMemo(limit=8)
        memo.put("openai", "history:u1:user", self.part(0))
        assert memo.get("anthropic", "history:u1:user") is None
        assert memo.get("openai", "history:u1:user") == self.part(0)


# ─────────────────────────────────────────────────────────────────────────────
# 4. 跨协议不串（键的第二维：序列化协议）
# ─────────────────────────────────────────────────────────────────────────────


class TestCrossProtocol:
    @pytest.mark.asyncio
    @pytest.mark.parametrize(
        ("first", "second"),
        [("openai", "anthropic"), ("anthropic", "openai")],
    )
    async def test_protocol_memo_does_not_leak_into_the_other(self, first, second):
        messages = make_mixed_messages()
        # 先在 first 协议下算一轮（memo 写满同 label 的 first 协议段）
        _, first_segments = await probe_build(first, messages)
        # 再在 second 协议下算一轮：必须全部现算，不能被 first 协议喂料
        _, second_segments = await probe_build(second, messages)
        # 对照：清空 memo 后单独算 second 协议
        history_segments.clear()
        _, fresh_segments = await probe_build(second, messages)

        first_history = history_parts(first_segments)
        second_history = history_parts(second_segments)
        fresh_history = history_parts(fresh_segments)

        assert second_history == fresh_history  # 跨协议命中 = 0，全是现算的
        assert len(first_history) == len(second_history) == 6
        # 夹具前提：这两条协议的 wire 对同一条消息**不得重合**（重合 = 这个夹具
        # 证明不了跨协议不会串，需要换消息而不是改断言）。
        assert [p.label for p in first_history] == [p.label for p in second_history]
        assert not [
            a for a, b in zip(first_history, second_history) if a.sha == b.sha
        ], (
            "夹具里两个协议产出的 sha 有重合——跨协议碰撞这条断言失去意义",
            list(zip(first_history, second_history)),
        )

    @pytest.mark.asyncio
    async def test_same_protocol_hits_are_byte_identical(self):
        """同协议第二轮全命中，且段（label / sha / chars）与现算的一致。"""
        messages = make_mixed_messages()
        _, first = await probe_build("anthropic", messages)
        _, second = await probe_build("anthropic", messages)
        history_segments.clear()
        _, fresh = await probe_build("anthropic", messages)
        assert [p.key for p in second] == [p.key for p in first]
        assert [p.chars for p in second] == [p.chars for p in first]
        assert second == fresh


# ─────────────────────────────────────────────────────────────────────────────
# 5. `None` 不入表（一次瞬时失败不能被钉住）
# ─────────────────────────────────────────────────────────────────────────────


class TestNoneNotMemoized:
    @pytest.mark.asyncio
    async def test_probe_failure_is_retried_next_build(self, monkeypatch):
        provider = OpenAICompatProvider(cfg("openai"))
        messages = make_messages()
        target = history_label(messages[1].uuid, "user")
        attempts: list[str] = []
        real = provider.probe_part

        def flaky(label: str, obj: Any, /) -> CachePart | None:
            attempts.append(label)
            if label == target and attempts.count(label) == 1:
                return None  # 第一次失败：段丢掉，但不该进 memo
            return real(label, obj)

        monkeypatch.setattr(provider, "probe_part", flaky)
        try:
            first, second = CacheProbe(), CacheProbe()
            provider._build_body(
                messages, "m", None, False, RequestOptions(cache_probe=first)
            )
            provider._build_body(
                messages, "m", None, False, RequestOptions(cache_probe=second)
            )
        finally:
            await provider.aclose()
        assert target not in [p.label for p in first.segments]
        assert target in [p.label for p in second.segments]
        assert attempts.count(target) == 2  # 第二次照样重试，没有被 None 钉住


# ─────────────────────────────────────────────────────────────────────────────
# 6. 压缩投影副本（新对象 + 同 uuid）不污染主窗口
# ─────────────────────────────────────────────────────────────────────────────


class TestCompactionProjectionCopy:
    @pytest.mark.asyncio
    async def test_summary_copy_does_not_poison_the_main_window(self):
        """`_for_summary` 的媒体剥离副本进表，主窗口照样现算（读不到它）。

        这是记忆键的**已知例外**：`context.compaction._for_summary` 造出的副本是
        「新对象 + 同 uuid」、wire 变了（媒体引用被剥掉）。今天两者不会互相读到——
        主窗口那条带媒体（`not message.media` → 永不查表），副本只在压缩请求里出现。
        本用例把这条巧合钉成契约：改成「带媒体也查表」「副本换 uuid」都会在这里说话。
        """
        ref = MediaRef(id="b" * 64, mime="image/png", bytes=16, width=1, height=1)
        original = Message(role="user", content="look", media=[ref], uuid=str(uuid4()))
        copy = _for_summary(original)
        assert (
            copy is not original and copy.uuid == original.uuid and copy.media is None
        )

        _, main_first = await probe_build("openai", [original])
        _, summary = await probe_build("openai", [copy])  # 无媒体 → 写进 memo 那一格
        _, main_second = await probe_build("openai", [original])

        assert history_parts(main_second) == history_parts(main_first), (
            "主窗口第二次构建必须还是自己的（带媒体）摘要，不是副本那一版"
        )
        assert history_parts(summary)[0].label == history_parts(main_first)[0].label, (
            "两者的段 label 相同（同一个 uuid）",
            history_parts(summary),
            history_parts(main_first),
        )
        assert history_parts(summary)[0].sha != history_parts(main_first)[0].sha, (
            "媒体剥离改了 wire：副本的摘要与主窗口那段本来就不同",
            history_parts(summary),
            history_parts(main_first),
        )
