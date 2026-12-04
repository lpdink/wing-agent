"""请求期图片投影的边界与两种协议的线格式（真网关 + 假 Provider）。

被守的语义：

- **投影是消息列表的确定性函数**：同一媒体集合重复组装得到同一形态；丢弃不改写原文
  本块（占位只**追加**在后面）；
- **三条丢弃规则各自可单独观测**：``no_vision``（能力）/ ``too_large``（provider 单图
  兜底，对 user 贴图与 tool 读图是同一句文案）/ ``budget``（计数与字节高水位取更激进
  者）——计数规则"启用但没超"必须一张都不丢，字节规则在最极端配置下能丢掉**全部**；
- **同一张图在一条请求里出现两次只编码一次**：两个 image part 必须逐字节相同（缓存
  命中不是"少发一张"）；
- **线格式按协议分流**：Anthropic 缺省 ``inline``（图在 ``tool_result.content`` 数组里），
  ``followup`` 把图搬到段后 user 消息（工具结果只留文本，首块是引导文案）；被丢弃的位
  在两种形态下都是**占位文本块**（原文不动，空文本不发射空块）。

断言只锚定两个取证面：**假 Provider 请求留档**（请求体的 part / block 结构）与
**history.jsonl**（链上引用不被投影改动）。
"""

from __future__ import annotations

import base64
import json
from collections.abc import Mapping
from typing import Any

import pytest

from _probe_media_images import (
    media_dir,
    png,
    png_padded,
    sha256,
    write_workspace_file,
)
from wing_probe import Probe, Session, ToolCall, Turn

# ── 模型与配置 ────────────────────────────────────────────────────

VISION_MODEL = "probe/media-projection-vision"

VISION_SPEC: dict[str, Any] = {
    "name": VISION_MODEL,
    "display_name": "Projection Vision",
    "description": "declares vision capability",
    "capabilities": {"vision": True},
}

#: provider 单图兜底：200 B 的图超限，几十字节的图照常发射。
SMALL_IMAGE_CAP = 100

#: 计数规则启用且**没有**超出（4 张图 ≤ 4）：一张都不该丢。
NO_EXCESS_IMAGES: dict[str, Any] = {"max_images": 4, "count_quantum": 2}

#: 字节规则的最极端配置：预算 250 B、量子远大于任何可释放量 → 目标释放量永远够不着，
#: 规则退化为"丢掉全部 eligible"。
ALL_DROP_IMAGES: dict[str, Any] = {
    "max_images": 0,
    "request_budget_bytes": 250,
    "evict_quantum_bytes": 100_000,
}

# ── 协议常量（冻结字符串；probe 不得 import wing，字面量即线上事实） ──

TOO_LARGE_PLACEHOLDER = "(image omitted: exceeds this provider's per-image size limit)"
BUDGET_PLACEHOLDER = (
    "(image omitted from this request: context image budget; "
    "re-read the file to attach it again)"
)
BUDGET_USER_PLACEHOLDER = (
    "(image omitted from this request: context image budget; "
    "the image is still in the session)"
)
FOLLOWUP_GUIDE = "Images read by the preceding tool results are attached below."


########## 取证助手


def messages_of(body: Mapping[str, Any]) -> list[dict[str, Any]]:
    messages = body["messages"]
    assert isinstance(messages, list), body
    return [message for message in messages if isinstance(message, dict)]


def blocks_of(message: Mapping[str, Any]) -> list[dict[str, Any]]:
    content = message.get("content")
    return (
        [block for block in content if isinstance(block, dict)]
        if isinstance(content, list)
        else []
    )


def text_blocks(message: Mapping[str, Any]) -> list[str]:
    return [
        str(block.get("text", ""))
        for block in blocks_of(message)
        if block.get("type") == "text"
    ]


def tool_result_blocks(message: Mapping[str, Any]) -> list[dict[str, Any]]:
    return [block for block in blocks_of(message) if block.get("type") == "tool_result"]


def decode_anthropic_image(block: Mapping[str, Any]) -> tuple[str, bytes]:
    source = block["source"]
    assert source["type"] == "base64", source
    return str(source["media_type"]), base64.b64decode(str(source["data"]))


def decode_openai_image(block: Mapping[str, Any]) -> tuple[str, bytes]:
    url = str(block["image_url"]["url"])
    header, payload = url.split(",", 1)
    assert header.startswith("data:") and header.endswith(";base64"), header
    return header[len("data:") : -len(";base64")], base64.b64decode(payload)


def media_shape(body: Mapping[str, Any]) -> list[tuple[str, ...]]:
    """整条请求的媒体形态签名：每条含图 / 占位的消息 → part 级签名。"""
    signature: list[tuple[str, ...]] = []
    for message in messages_of(body):
        entries: list[str] = []
        for block in blocks_of(message):
            kind = block.get("type")
            if kind == "image":
                entries.append("image:" + decode_anthropic_image(block)[0])
            elif kind == "image_url":
                entries.append("image:" + decode_openai_image(block)[0])
            elif kind == "text" and str(block.get("text")) in {
                TOO_LARGE_PLACEHOLDER,
                BUDGET_PLACEHOLDER,
                BUDGET_USER_PLACEHOLDER,
            }:
                entries.append("placeholder:" + str(block["text"]))
            elif kind == "tool_result":
                inner = block.get("content")
                for part in inner if isinstance(inner, list) else []:
                    if isinstance(part, dict) and part.get("type") == "image":
                        entries.append("tool-image:" + decode_anthropic_image(part)[0])
                    elif (
                        isinstance(part, dict)
                        and part.get("type") == "text"
                        and (str(part.get("text")) in {TOO_LARGE_PLACEHOLDER})
                    ):
                        entries.append("tool-placeholder:" + str(part["text"]))
        if entries:
            signature.append(tuple(entries))
    return signature


########## 场景 1：user 贴图撞上 provider 单图兜底


@pytest.mark.probe_env(
    models=[VISION_SPEC], provider_extra={"image_max_bytes": SMALL_IMAGE_CAP}
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_user_image_over_provider_cap_becomes_too_large_placeholder(
    probe: Probe,
) -> None:
    """超过 provider 单图上限的**用户贴图**：原文本不动 + 追加 too_large 占位。

    覆盖点：``drop_placeholder`` 的 user + too_large 分流（与 tool 同文——"图过大"
    对两种角色语义相同），以及链上引用不被投影改动。
    """
    probe.register(VISION_MODEL, Turn.of(text="not attached"))
    session = await probe.session(model=VISION_MODEL)
    data = png_padded(200, tint=0xA1)
    ref = (await probe.driver_required.http.upload_media(session.session_id, data))[
        "media"
    ]

    await session.send("look at this", media=[ref])
    result = await session.watch.expect(["turn_result", "error"], within=30)
    assert result.type == "turn_result" and result.data["subtype"] == "success", (
        result.data
    )

    body = probe.context(VISION_MODEL, 0).body
    users = [m for m in messages_of(body) if m.get("role") == "user"]
    assert len(users) == 1, body
    blocks = blocks_of(users[0])
    assert [block["type"] for block in blocks] == ["text", "text"], blocks
    assert blocks[0]["text"] == "look at this", blocks
    assert blocks[1]["text"] == TOO_LARGE_PLACEHOLDER, blocks
    assert "image_url" not in json.dumps(body), "超限图不该发射 image part"

    # 链上引用原样保留（投影只影响请求，不动历史；记录里省略 null 字段）。
    record = [m for m in probe.history(session).messages() if m["role"] == "user"][0]
    assert [item["id"] for item in record["media"]] == [ref["id"]], record


########## 场景 2：计数规则启用但没有超出


@pytest.mark.probe_env(models=[VISION_SPEC], images=NO_EXCESS_IMAGES)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_count_rule_without_excess_keeps_every_image(probe: Probe) -> None:
    """``max_images=4`` 且恰好 4 张：一张都不丢（超出才算驱逐）。

    覆盖点：计数规则的"未超出"分支——阈值开启不等于"总是丢到阈值以下"。
    """
    probe.register(VISION_MODEL, Turn.of(text="all four"))
    session = await probe.session(model=VISION_MODEL)
    http = probe.driver_required.http
    refs = [
        (await http.upload_media(session.session_id, png(2, 2, tint=tint)))["media"]
        for tint in (0xB1, 0xB2, 0xB3, 0xB4)
    ]
    assert len({ref["id"] for ref in refs}) == 4, refs

    await session.send("four images", media=refs)
    result = await session.watch.expect(["turn_result", "error"], within=30)
    assert result.type == "turn_result" and result.data["subtype"] == "success", (
        result.data
    )

    body = probe.context(VISION_MODEL, 0).body
    parts = [
        block
        for message in messages_of(body)
        for block in blocks_of(message)
        if block.get("type") == "image_url"
    ]
    assert len(parts) == 4, body
    assert media_shape(body) == [
        ("image:image/png", "image:image/png", "image:image/png", "image:image/png")
    ], media_shape(body)
    assert not any(
        placeholder in json.dumps(body)
        for placeholder in (
            TOO_LARGE_PLACEHOLDER,
            BUDGET_PLACEHOLDER,
            BUDGET_USER_PLACEHOLDER,
        )
    ), body


########## 场景 3：字节规则可以丢掉全部


@pytest.mark.probe_env(models=[VISION_SPEC], images=ALL_DROP_IMAGES)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_byte_rule_drops_every_image_when_the_target_is_unreachable(
    probe: Probe,
) -> None:
    """预算 250 B + 巨大量子：目标释放量够不着 → 全部丢弃（用户文案"仍在会话中"）。

    覆盖点：字节规则的"释放量覆盖不了目标"分支（走完全部候选仍不够释放量）与
    user 侧 budget 占位文案——被驱逐的贴图仍可在会话里找到。
    """
    probe.register(VISION_MODEL, Turn.of(text="none attached"))
    session = await probe.session(model=VISION_MODEL)
    http = probe.driver_required.http
    datas = [png(2, 2, tint=tint) for tint in (0xC1, 0xC2, 0xC3, 0xC4)]
    refs = [
        (await http.upload_media(session.session_id, data))["media"] for data in datas
    ]

    await session.send("all of them", media=refs)
    result = await session.watch.expect(["turn_result", "error"], within=30)
    assert result.type == "turn_result" and result.data["subtype"] == "success", (
        result.data
    )

    body = probe.context(VISION_MODEL, 0).body
    assert "image_url" not in json.dumps(body), "字节规则应当丢掉全部图"
    users = [m for m in messages_of(body) if m.get("role") == "user"]
    assert len(users) == 1, body
    texts = text_blocks(users[0])
    assert texts[0] == "all of them", texts
    assert texts[1:] == [BUDGET_USER_PLACEHOLDER] * 4, texts

    # 投影不改链：四条引用与四个对象都还在（"仍在会话中"是字面事实）。
    record = [m for m in probe.history(session).messages() if m["role"] == "user"][0]
    assert [ref["id"] for ref in record["media"]] == [ref["id"] for ref in refs]
    for data in datas:
        assert (
            media_dir(probe, session.session_id) / sha256(data)
        ).read_bytes() == data


########## 场景 4：同一张图在一条请求里出现两次


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_repeated_reference_is_sent_twice_with_identical_bytes(
    probe: Probe,
) -> None:
    """同一条消息引用同一张图两次：两个 image part **逐字节相同**、都在。

    引用重复不是去重理由（少发一张就是另一张图消失了）；两次发射的字节必须由
    同一份媒体对象解码而来，而不是某一次取到空。
    """
    probe.register(VISION_MODEL, Turn.of(text="twice"))
    session = await probe.session(model=VISION_MODEL)
    data = png(3, 2, tint=0xD1)
    ref = (await probe.driver_required.http.upload_media(session.session_id, data))[
        "media"
    ]

    await session.send("same picture twice", media=[ref, ref])
    result = await session.watch.expect(["turn_result", "error"], within=30)
    assert result.type == "turn_result" and result.data["subtype"] == "success", (
        result.data
    )

    body = probe.context(VISION_MODEL, 0).body
    parts = [
        block
        for message in messages_of(body)
        for block in blocks_of(message)
        if block.get("type") == "image_url"
    ]
    assert len(parts) == 2, body
    payloads = [decode_openai_image(part) for part in parts]
    assert payloads[0] == payloads[1] == ("image/png", data), payloads


########## 场景 4b：cache_control 的落点（永不落在图片 part 上）


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_cache_control_never_lands_on_an_image_part(probe: Probe) -> None:
    """末位是图片时标记回退到前面最后一个非图片 part；纯图消息一个标记都不打。

    视觉 token 内联在序列里，``cache_control`` 落在图片上会让缓存前缀变短；纯图
    消息没有任何非图片 part，于是本次不标记（而不是造一个空 text part 出来）。
    """
    probe.register(VISION_MODEL, Turn.of(text="with text"), Turn.of(text="only image"))
    session = await probe.session(model=VISION_MODEL)
    http = probe.driver_required.http
    with_text = png(2, 2, tint=0xF1)
    ref = (await http.upload_media(session.session_id, with_text))["media"]
    only_image = png(2, 2, tint=0xF2)
    second = (await http.upload_media(session.session_id, only_image))["media"]

    await session.send("text first", media=[ref])
    first = await session.watch.expect(["turn_result", "error"], within=30)
    assert first.type == "turn_result" and first.data["subtype"] == "success", (
        first.data
    )

    await session.send("", media=[second])
    second_turn = await session.watch.expect(["turn_result", "error"], within=30)
    assert (
        second_turn.type == "turn_result" and second_turn.data["subtype"] == "success"
    ), second_turn.data

    marked = [
        block
        for message in messages_of(probe.context(VISION_MODEL, 0).body)
        for block in blocks_of(message)
        if "cache_control" in block
    ]
    assert [block["type"] for block in marked] == ["text"], marked
    assert marked[0]["text"] == "text first", marked

    # 纯图消息（最后一个请求的末条消息）没有非图片 part → 本次不标记。
    last_messages = messages_of(probe.context(VISION_MODEL, 1).body)
    last_blocks = blocks_of(last_messages[-1])
    assert [block["type"] for block in last_blocks] == ["image_url"], last_blocks
    assert not any("cache_control" in block for block in last_blocks), last_blocks


def _assert_tool_image_reference(probe: Probe, session: Session, data: bytes) -> None:
    history = probe.history(session)
    [result] = [record for record in history.messages() if record["role"] == "tool"]
    assert [media["id"] for media in result["media"]] == [sha256(data)]
    assert base64.b64encode(data) not in history.path.read_bytes()


########## 场景 5：Anthropic 缺省 inline（图在 tool_result 内）


@pytest.mark.probe_env(models=[VISION_SPEC], provider_extra={"protocol": "anthropic"})
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_anthropic_inline_keeps_the_image_inside_the_tool_result(
    probe: Probe,
) -> None:
    """Anthropic 缺省投递形态：``tool_result.content`` = [信封文本, image block]。

    覆盖点：Anthropic 序列化的 inline 分支（图留在原消息）与 image block 形状
    （``source.type=base64`` + ``media_type``），以及"没有被丢弃的位不追加占位"。
    """
    data = png(4, 3, tint=0xE1)
    write_workspace_file(probe, "inline.png", data)
    probe.register(
        VISION_MODEL,
        # 真实形态：模型先说一句再调工具（assistant 消息里 text 块与 tool_use 块并存）。
        Turn.of(
            text="let me look",
            tool_calls=[ToolCall("ReadImage", {"path": "inline.png"})],
        ),
        Turn.of(text="seen inline"),
    )
    session = await probe.session(model=VISION_MODEL, tools=["ReadImage"])
    result = await session.chat("read it inline")
    assert result.data["subtype"] == "success", result.data

    body = probe.context(VISION_MODEL, 1).body
    results = [
        block for message in messages_of(body) for block in tool_result_blocks(message)
    ]
    assert len(results) == 1, body
    inner = results[0]["content"]
    assert isinstance(inner, list), inner
    assert [part["type"] for part in inner] == ["text", "image"], inner
    assert inner[0]["text"].startswith("[image: "), inner
    mime, payload = decode_anthropic_image(inner[1])
    assert (mime, payload) == ("image/png", data), inner[1]
    # inline 形态没有段后引导消息。
    assert FOLLOWUP_GUIDE not in json.dumps(body), body
    _assert_tool_image_reference(probe, session, data)


########## 场景 6：Anthropic followup（图搬到段后 user 消息）


@pytest.mark.probe_env(
    models=[VISION_SPEC],
    provider_extra={"protocol": "anthropic", "image_delivery": "followup"},
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_anthropic_followup_moves_images_after_the_tool_segment(
    probe: Probe,
) -> None:
    """``followup``：tool_result 只留文本，图片汇总进段后一条 user 消息。

    覆盖点：followup 的三步——工具段结束时的 flush、待追加图片的累积、以及"工具结果
    里的图片位不发射 image block"。
    """
    data = png(4, 3, tint=0xE2)
    write_workspace_file(probe, "followup.png", data)
    probe.register(
        VISION_MODEL,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "followup.png"})]),
        Turn.of(text="seen later"),
    )
    session = await probe.session(model=VISION_MODEL, tools=["ReadImage"])
    result = await session.chat("read it with followup")
    assert result.data["subtype"] == "success", result.data

    body = probe.context(VISION_MODEL, 1).body
    results = [
        block for message in messages_of(body) for block in tool_result_blocks(message)
    ]
    assert len(results) == 1, body
    assert isinstance(results[0]["content"], str), results[0]
    assert results[0]["content"].startswith("[image: "), results[0]

    followups = [
        message
        for message in messages_of(body)
        if any(FOLLOWUP_GUIDE == text for text in text_blocks(message))
    ]
    assert len(followups) == 1, body
    # 段后 user 消息与 tool_result 用户消息同角色 → 复用合并路径：一条消息里
    # 先是工具结果，然后才是引导文案与图片块。
    blocks = blocks_of(followups[0])
    assert [block["type"] for block in blocks] == ["tool_result", "text", "image"], (
        blocks
    )
    assert blocks[1]["text"] == FOLLOWUP_GUIDE, blocks
    mime, payload = decode_anthropic_image(blocks[2])
    assert (mime, payload) == ("image/png", data), blocks[2]
    _assert_tool_image_reference(probe, session, data)


########## 场景 7：Anthropic 两种角色的占位文案


@pytest.mark.probe_env(
    models=[VISION_SPEC],
    provider_extra={"protocol": "anthropic", "image_max_bytes": SMALL_IMAGE_CAP},
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_anthropic_placeholders_are_text_blocks_for_both_roles(
    probe: Probe,
) -> None:
    """超 provider 上限的图：tool 位的占位在 tool_result 数组里，user 位的在消息里。

    覆盖点：Anthropic 序列化里"被丢弃的位 → 追加 text block"的两条路径（tool 与原文本
    组成数组、user 直接追加），且空原文之外的块一个都不能少。
    """
    big = png_padded(200, tint=0xE3)
    write_workspace_file(probe, "big-tool.png", big)
    probe.register(
        VISION_MODEL,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "big-tool.png"})]),
        Turn.of(text="nothing attached"),
    )
    session = await probe.session(model=VISION_MODEL, tools=["ReadImage"])
    ref = (await probe.driver_required.http.upload_media(session.session_id, big))[
        "media"
    ]

    await session.send("here is a picture", media=[ref])
    await session.watch.expect("tool_call_result", within=30)
    result = await session.watch.expect(["turn_result", "error"], within=30)
    assert result.type == "turn_result" and result.data["subtype"] == "success", (
        result.data
    )

    body = probe.context(VISION_MODEL, 1).body
    assert not [
        block
        for message in messages_of(body)
        for block in blocks_of(message)
        if block.get("type") in {"image", "image_url"}
    ], "两张图都超过 provider 上限，请求里不该有 image block"
    results = [
        block for message in messages_of(body) for block in tool_result_blocks(message)
    ]
    assert len(results) == 1, body
    inner = results[0]["content"]
    assert [part["type"] for part in inner] == ["text", "text"], inner
    assert inner[1]["text"] == TOO_LARGE_PLACEHOLDER, inner

    user_texts = [
        text
        for message in messages_of(body)
        if not tool_result_blocks(message)
        for text in text_blocks(message)
    ]
    assert "here is a picture" in user_texts, user_texts
    assert user_texts.count(TOO_LARGE_PLACEHOLDER) == 1, user_texts
