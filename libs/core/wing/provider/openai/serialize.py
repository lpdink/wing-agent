# wing/provider/openai/serialize.py
"""OpenAI 兼容协议请求期消息序列化：Message 列表 → OpenAI 格式。

含请求期媒体投影（inline / followup 线格式与占位追加）与 cache_control 标记；
方法经 ``_SerializeMixin`` 与 ``OpenAICompatProvider`` 合体（见 ``provider``）。
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any, TYPE_CHECKING

from wing.attribution import attribution_prefix
from wing.provider.base import mark_last_cache_control
from wing.provider.media import (
    FOLLOWUP_GUIDE_TEXT,
    group_plans_by_message,
    message_slots,
    plan_for_request,
    resolve_image_delivery,
)
from wing.schema import CachePart, MediaRef, Message

if TYPE_CHECKING:
    from wing.config import ProviderConfig
    from wing.provider.base import RequestOptions

_IMAGE_PART_TYPES: frozenset[str] = frozenset({"image_url"})
"""cache_control 不落在图片 block 上——本协议的图片 part 类型名。"""


class _SerializeMixin:
    """``OpenAICompatProvider`` 的请求期序列化方法组（与 provider 类合体后生效）。"""

    _config: ProviderConfig

    probe_part: Callable[[str, Any], "CachePart | None"]
    """由 ``ModelProvider`` 提供（分段构造的永不抛边界，见 base）。

    位置-only 的 `Callable`：`ModelProvider.probe_part` 的签名同样是位置-only
    （`label, obj, /`），两处必须一起改。
    """

    _history_part: Callable[[Message, dict], "CachePart | None"]
    """由 ``ModelProvider`` 提供（history 段摘要 + 按 (协议, label) 记忆，见 base）。

    同样是位置-only：`ModelProvider._history_part` 的签名带 `/`。
    """

    def _serialize_messages(
        self,
        messages: list[Message],
        model: str,
        options: "RequestOptions | None" = None,
        parts: list[CachePart] | None = None,
    ) -> list[dict]:
        """序列化请求消息（含请求期媒体投影：能力降级 / 高水位驱逐 / 线格式）。

        会话媒体读接口经 ``options.media`` 注入（会话级；None = 无存储，图片位
        退化占位）。整条请求任何消息都无媒体时，直接 ``[m.to_openai() ...]``
        返回——与引入媒体前的请求体逐字节一致，且不触碰全局配置。请求内有
        媒体时按 ``image_delivery`` 发射（无媒体的邻座消息仍逐条经
        ``to_openai()``，字节不变）：

        - ``inline``：图片留在原消息的 content 数组里（``image_url`` data URL）；
        - ``followup``（openai 协议默认）：**连续 tool 消息段**内的保留图片
          汇总成一条 user 消息，插在该段之后（即下一个非 tool 消息之前）；
          多 tool call 多图只出一条、顺序 == tool 消息顺序 × 消息内顺序。

        被丢弃 / 字节缺失的图片位：不改原文本块，只在其后追加一个占位文本
        part（保留消息的字节在驱逐前后完全一致 → 前缀 cache 最大复用）。

        ``parts`` 非 None 时顺带收集缓存探针的 ``history:<uuid>:<role>`` 分段
        （每条非 system 消息一段，hash 对象就是这里产出的协议 dict）。system
        消息不产生 history 段——它由 ``system:wire`` 封口段承载。
        """
        if not any(m.media for m in messages):
            serialized: list[dict] = []
            for message in messages:
                wire = _with_attribution(message, message.to_openai())
                if parts is not None and message.role != "system":
                    part = self._history_part(message, wire)
                    if part is not None:
                        parts.append(part)
                serialized.append(wire)
            return serialized

        delivery = resolve_image_delivery(self._config)
        plans = group_plans_by_message(
            plan_for_request(messages, provider_cfg=self._config, model=model)
        )
        media = options.media if options is not None else None
        cache: dict[str, str | None] = {}
        out: list[dict] = []
        pending: list[dict] = []  # followup：待汇总到段后 user 消息的 image_url parts

        def flush_pending() -> None:
            """把当前连续 tool 段积累的图片落到一条 user 消息（段后位置）。"""
            if not pending:
                return
            out.append(
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": FOLLOWUP_GUIDE_TEXT},
                        *pending,
                    ],
                }
            )
            pending.clear()

        for i, msg in enumerate(messages):
            if delivery == "followup" and msg.role != "tool":
                # 连续 tool 段结束——图片挂段后（即当前消息之前）。
                flush_pending()

            # system 消息的 media 一律忽略（投影层已剔除，见 plan_request_media）：
            # 本协议 system content 只允许文本 part——此处 slots 恒为空，不发图
            # 也不加占位，与 anthropic 路径行为一致。
            slots = message_slots(
                plans.get(i, []), media=media, cache=cache, role=msg.role
            )
            base = _with_attribution(msg, msg.to_openai())
            move_kept = delivery == "followup" and msg.role == "tool"
            extra: list[dict] = []
            for slot in slots:
                if slot.b64 is None:
                    extra.append({"type": "text", "text": slot.placeholder})
                elif move_kept:
                    pending.append(self._image_part(slot.ref, slot.b64))
                else:
                    extra.append(self._image_part(slot.ref, slot.b64))
            if extra:
                # content 数组化：原文本保持为独立 part（一个字节都不改），
                # 追加物随后——空原文不发射空 text part。
                base["content"] = (
                    [{"type": "text", "text": base["content"]}]
                    if base["content"]
                    else []
                ) + extra
            if parts is not None and msg.role != "system":
                part = self._history_part(msg, base)
                if part is not None:
                    parts.append(part)
            out.append(base)

        flush_pending()
        return out

    @staticmethod
    def _image_part(ref: MediaRef, b64: str) -> dict:
        """图片位 → OpenAI content part（data URL，base64 内联）。"""
        return {
            "type": "image_url",
            "image_url": {"url": f"data:{ref.mime};base64,{b64}"},
        }

    # ─── Cache Control ────────────────────────────────────────────

    @staticmethod
    def _apply_cache_control(openai_messages: list[dict]) -> None:
        """为最后一条消息的最后一个 content block 追加 cache_control 标记。

        ``content`` 是裸字符串时先归一成单个 text block（OpenAI 兼容网关的既有
        写法，cache_control 只能挂在块上）；块数组的落点规则见
        :func:`wing.provider.base.mark_last_cache_control`。
        """
        if not openai_messages:
            return
        last_msg = openai_messages[-1]
        content = last_msg.get("content")
        if isinstance(content, str):
            last_msg["content"] = [
                {
                    "type": "text",
                    "text": content,
                    "cache_control": {"type": "ephemeral"},
                }
            ]
            return
        mark_last_cache_control(openai_messages, image_types=_IMAGE_PART_TYPES)


def _with_attribution(message: Message, wire: dict) -> dict:
    """把发送方归属拼进 user 消息的**文本**（正文本身在落盘时是干净的）。

    前缀落在 content 字符串里，因此后续的 content 数组化（media part 追加）自然把它
    作为第一个 text part；纯媒体消息（content 为空）因此变成一个前导 text part——
    文本在前、图片在后的顺序与有正文时一致。只在有 origin 的 user 消息上动手。
    """
    if message.role != "user" or message.origin_session_id is None:
        return wire
    wire["content"] = attribution_prefix(message.origin_session_id) + wire["content"]
    return wire
