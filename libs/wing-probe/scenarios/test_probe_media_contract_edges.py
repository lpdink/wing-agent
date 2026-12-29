"""媒体契约的跨通道边界：Read 的内容识别、字节读失败降级、读端点、单图上限热更。

被守的语义：

- **Read 按内容分流**：图片作为附件、文本照常分页，其余二进制拒绝；
- **读取失败绝不打断请求**：媒体对象在盘上但读不出来（权限 / 损坏）时，请求降级为
  UNAVAILABLE 占位文本，轮次照常收口、对象不被删除（"任何对上下文的操作都不删字节"）；
- **读端点信任字节而不信任 id**：对象字节嗅不出格式时回落 ``application/octet-stream``
  （其余缓存头照常）——内容寻址的 id 是文件名，mime 只能现场嗅探；
- **单图上限是热更旋钮**：``providers[].image_max_bytes`` 必须为正数（0 被设置在
  校验期拒绝且不写盘）；合法值改小后**下一次请求立刻**按新阈值降级为占位。

断言只锚定三个取证面：**工具结果文本**（模型可见文案）、**假 Provider 请求留档**
（image part / 占位）、**HTTP 响应**（状态 + 头）。
"""

from __future__ import annotations

import hashlib
import json
import os
from collections.abc import Mapping
from typing import Any

import pytest

from _probe_media_images import (
    media_dir,
    png,
    write_workspace_file,
)
from wing_probe import Probe, ToolCall, Turn

# ── 模型与配置 ────────────────────────────────────────────────────

VISION_MODEL = "probe/media-edge-vision"

VISION_SPEC: dict[str, Any] = {
    "name": VISION_MODEL,
    "display_name": "Edge Vision",
    "description": "declares vision capability",
    "capabilities": {"vision": True},
}

# ── 协议常量（冻结字符串） ──

TOO_LARGE_PLACEHOLDER = "(image omitted: exceeds this provider's per-image size limit)"
UNAVAILABLE_PLACEHOLDER = (
    "(image unavailable: stored image bytes could not be read; "
    "re-read the file to attach it again)"
)
NON_IMAGE_CAP = 100


########## 取证助手


def openai_image_parts(body: Mapping[str, Any]) -> list[dict[str, Any]]:
    return [
        block
        for message in body["messages"]
        if isinstance(message, dict)
        for block in (message.get("content") or [])
        if isinstance(block, dict) and block.get("type") == "image_url"
    ]


def openai_texts(body: Mapping[str, Any]) -> list[str]:
    return [
        str(block.get("text", ""))
        for message in body["messages"]
        if isinstance(message, dict)
        for block in (message.get("content") or [])
        if isinstance(block, dict) and block.get("type") == "text"
    ]


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_routes_concurrent_calls_by_content(probe: Probe) -> None:
    """同一批调用里按内容分流，只有图片写入媒体库并进入请求。"""
    images = {
        "real.png": png(2, 2, tint=0x11),
        "photo.bin": png(2, 2, tint=0x12),
        # 合法的 GIF 尺寸头可不含 NUL，不能进入文本分支。
        "no-extension": b"GIF89a\x01\x01\x02\x01",
    }
    for name, data in images.items():
        write_workspace_file(probe, name, data)
    write_workspace_file(probe, "note.png", b"first\nsecond\n")
    binary = {"mystery.png": "image/png", "blob.bin": "application/octet-stream"}
    for name in binary:
        write_workspace_file(probe, name, b"\x00\x01\x02not really an image")
    names = [*images, "note.png", *binary]
    probe.register(
        VISION_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Read",
                    {"path": name, "offset": -1, "limit": 1, "line_numbers": True},
                    id=f"call-{i}",
                )
                for i, name in enumerate(names)
            ]
        ),
        Turn.of(text="done"),
    )
    session = await probe.session(model=VISION_MODEL, tools=["Read"])
    result = await session.chat("read the files")
    assert result.data["subtype"] == "success", result.data
    entries = (await probe.driver_required.http.list_tools())["tools"]
    readers = [
        entry
        for entry in entries
        if entry["namespace"] == "default" and entry["name"].startswith("Read")
    ]
    assert [entry["llm_name"] for entry in readers] == ["Read"]
    assert "PNG" in readers[0]["description"] and "offset" in readers[0]["description"]
    assert probe.context(VISION_MODEL, 0).tool_names == ["Read"]
    events = session.watch.events("tool_call_result", where={"tool_name": "Read"})
    assert len(events) == len(names)
    by_id = {event.data["tool_call_id"]: event.data for event in events}
    for i, name in enumerate(names):
        event = by_id[f"call-{i}"]
        assert event["tool_success"] is (name not in binary), event
        message = event["tool_result"]
        if name in images:
            (ref,) = event["tool_media"]
            assert (
                ref["name"] == name
                and ref["id"] == hashlib.sha256(images[name]).hexdigest()
            )
            assert message.startswith(f"[image: {probe.workspace / name} | "), message
        else:
            assert event["tool_media"] == [], event
            if name in binary:
                assert (
                    message
                    == f"read_file: {probe.workspace / name}: Binary file ({binary[name]})"
                )
            else:
                assert "| lines 2-2/2 | utf-8 |" in message and message.endswith(
                    "\n2→second"
                )
    directory = media_dir(probe, session.session_id)
    assert {obj.read_bytes() for obj in directory.iterdir()} == set(images.values())
    assert len(openai_image_parts(probe.context(VISION_MODEL, 1).body)) == len(images)
    session.history.assert_tool_pairing()


########## 场景 2：媒体对象读不出来 → 占位文本（请求不失败）


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_unreadable_media_object_degrades_to_placeholder(probe: Probe) -> None:
    """对象在盘上但读不出来（权限）：请求降级 UNAVAILABLE 占位，对象不被删除。

    覆盖点：``SessionStore.read_media`` 的 I/O 失败分支（WARN + None，绝不抛）
    与序列化侧的 UNAVAILABLE 降级——存储故障不是轮次失败。
    """
    if not hasattr(os, "geteuid") or os.geteuid() == 0:
        pytest.skip("root / 无权限位的平台：本场景靠去掉媒体对象的读权限注入读失败")

    probe.register(VISION_MODEL, Turn.of(text="attached nothing"))
    session = await probe.session(model=VISION_MODEL)
    data = png(2, 2, tint=0x21)
    ref = (await probe.driver_required.http.upload_media(session.session_id, data))[
        "media"
    ]
    object_path = media_dir(probe, session.session_id) / ref["id"]
    object_path.chmod(0o000)
    try:
        await session.send("look at this", media=[ref])
        result = await session.watch.expect(["turn_result", "error"], within=30)
        assert result.type == "turn_result", result.data
        assert result.data["subtype"] == "success", result.data
        session.watch.assert_never("error")

        body = probe.context(VISION_MODEL, 0).body
        assert openai_image_parts(body) == [], body
        assert UNAVAILABLE_PLACEHOLDER in openai_texts(body), body
        # 对象还在（读失败不删字节），链上引用也在。
        assert object_path.exists()
        record = [
            message
            for message in probe.history(session).messages()
            if message["role"] == "user"
        ][0]
        assert [item["id"] for item in record["media"]] == [ref["id"]], record
    finally:
        object_path.chmod(0o600)


########## 场景 3：读端点的 mime 回落


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_endpoint_falls_back_to_octet_stream_for_unknown_bytes(
    probe: Probe,
) -> None:
    """盘上是嗅不出格式的字节：读端点回落 ``application/octet-stream``。

    覆盖点：读端点的 mime 回落——mime 只能由字节现得（不水合会话就拿不到
    MediaRef 的 mime），嗅不出就是"未知"，强缓存头与 nosniff 仍然要给。
    对象由场景直接摆进会话目录（内容寻址的读路径只认字节）。
    """
    probe.register(VISION_MODEL, Turn.of(text="octet stream served"))
    session = await probe.session(model=VISION_MODEL)
    payload = b"\x00\x01\x02opaque object, not an image"
    media_id = hashlib.sha256(payload).hexdigest()
    directory = media_dir(probe, session.session_id)
    directory.mkdir(parents=True, exist_ok=True)
    (directory / media_id).write_bytes(payload)

    call, body = await probe.driver_required.http.request_raw(
        "GET",
        "/api/session/media",
        params={"session_id": session.session_id, "media_id": media_id},
    )
    assert call.status == 200, call.render()
    assert body == payload
    headers = {key.lower(): value for key, value in call.response_headers.items()}
    assert headers["content-type"] == "application/octet-stream", headers
    assert headers["etag"] == f'"{media_id}"', headers
    assert headers["x-content-type-options"] == "nosniff", headers


########## 场景 4：单图上限是热更旋钮（0 被拒 + 改小立刻生效）


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_image_max_bytes_zero_is_rejected_and_a_smaller_value_applies(
    probe: Probe,
) -> None:
    """0 被设置在保存事务里拒绝（不写盘）；改成 100 后下一次请求立刻降级。

    覆盖点：``ProviderConfig.image_max_bytes`` 的"必须 > 0"校验，以及请求期
    投影**每次请求读配置**（热更旋钮，不需要重启网关）。
    """
    probe.register(VISION_MODEL, Turn.of(text="kept"), Turn.of(text="omitted"))
    session = await probe.session(model=VISION_MODEL)
    http = probe.driver_required.http
    data = png(2, 2, tint=0x31) + b"\x00" * 200  # 273 B：超 100、不超默认上限
    ref = (await http.upload_media(session.session_id, data))["media"]

    # ① 基线：图被发射（阈值未设置）。
    await session.send("first", media=[ref])
    first = await session.watch.expect(["turn_result", "error"], within=30)
    assert first.type == "turn_result" and first.data["subtype"] == "success", (
        first.data
    )
    assert len(openai_image_parts(probe.context(VISION_MODEL, 0).body)) == 1

    # ② 0 不合法：保存被拒、文件字节未变、会话不受影响。
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    document["providers"][0]["image_max_bytes"] = 0
    before = probe.env.config_path.read_bytes()
    rejected = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert rejected["ok"] is False, rejected
    problems = {problem["path"]: problem for problem in rejected["problems"]}
    assert "providers[0].image_max_bytes" in problems, rejected["problems"]
    assert (
        "image_max_bytes must be > 0 when set"
        in (problems["providers[0].image_max_bytes"]["message"])
    ), problems
    assert probe.env.config_path.read_bytes() == before, "校验失败却写了盘"

    # ③ 合法值 100：热更生效，下一次请求里图片位变成 too_large 占位。
    document["providers"][0]["image_max_bytes"] = NON_IMAGE_CAP
    accepted = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert accepted["ok"] is True, accepted
    assert "providers[0].image_max_bytes" in accepted["changed"], accepted["changed"]

    await session.send("second", media=[ref])
    second = await session.watch.expect(["turn_result", "error"], within=30)
    assert second.type == "turn_result" and second.data["subtype"] == "success", (
        second.data
    )
    body = probe.context(VISION_MODEL, 1).body
    assert openai_image_parts(body) == [], json.dumps(body)[:400]
    assert TOO_LARGE_PLACEHOLDER in openai_texts(body), openai_texts(body)


########## 场景 5：内存后端的媒体读写（上传端点 × 无本地文件）


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_memory_backend_media_roundtrip_leaves_no_local_files(
    probe: Probe,
) -> None:
    """``backend: memory`` 的会话：上传 → 读回 → 引用，全程不落盘。

    覆盖点：内存后端的媒体通道——内容寻址（同字节二次上传返回同一 id）、读端点
    从进程内桶回字节、引用可兑现；会话目录里**不会**出现 ``media/``（这条后端没有
    本地文件，``path`` 查询恒 None）。写侧"已存在即跳过"是幂等实现细节，外部观测
    与重写等价，这里不声称。
    """
    probe.register(VISION_MODEL, Turn.of(text="seen from memory"))
    session = await probe.session(model=VISION_MODEL, backend="memory")
    assert session.response.get("backend") == "memory", session.response
    http = probe.driver_required.http
    data = png(3, 2, tint=0x41)

    first = await http.upload_media(session.session_id, data, name="mem.png")
    second = await http.upload_media(session.session_id, data, name="mem.png")
    assert (
        first["media"]["id"]
        == second["media"]["id"]
        == hashlib.sha256(data).hexdigest()
    ), (first, second)

    call, body = await http.request_raw(
        "GET",
        "/api/session/media",
        params={"session_id": session.session_id, "media_id": first["media"]["id"]},
    )
    assert call.status == 200 and body == data, call.render()

    await session.send("look", media=[first["media"]])
    result = await session.watch.expect(["turn_result", "error"], within=30)
    assert result.type == "turn_result" and result.data["subtype"] == "success", (
        result.data
    )
    assert len(openai_image_parts(probe.context(VISION_MODEL, 0).body)) == 1

    # 内存后端没有本地文件：会话目录里不会出现 media/。
    assert not media_dir(probe, session.session_id).exists()
