"""图片格式事实面：magic bytes 嗅探 + 头部尺寸解析（四种格式）。

被守的语义（两个公开入口共用同一份纯函数面）：

- **格式由内容判定，不看扩展名**：``POST /api/session/media`` 与 ``ReadImage``
  对同一份字节给出同一个 mime；把 JPEG 存成 ``.png`` 读出来仍然是 ``jpeg``；
- **尺寸只读头部**：PNG IHDR / GIF 逻辑屏 / JPEG SOFn 段扫描 / WebP 的
  VP8X·VP8L·VP8 三种 chunk——四个格式各自的真实宽高；
- **不认识的字节不是图片**：四种魔数之外一律 400 ``not a supported image``，且拒绝
  不落任何字节（媒体目录整个不存在）；
- **端到端 mime**：上传的 jpeg/gif/webp 引用进消息后，请求体 image part 的
  data URL 前缀必须是对应格式的 mime（写错会让上游 400），解码逐字节 == 上传字节。

断言只锚定三个取证面：**HTTP 响应**（状态 + detail 原文）、**假 Provider 请求留档**
（data URL 前缀与解码字节）、**文件系统**（媒体目录的落点与清单）。
"""

from __future__ import annotations

import base64
from collections.abc import Mapping
from typing import Any

import pytest

from _probe_media_images import (
    gif,
    jpeg,
    jpeg_soi_without_marker,
    media_dir,
    object_names,
    png,
    sha256,
    webp_vp8,
    webp_vp8l,
    webp_vp8x,
    write_workspace_file,
)
from wing_probe import DriverHttpError, Probe, ToolCall, Turn

# ── 模型（剧本按 model 名路由，场景之间零共享） ────────────────────

VISION_MODEL = "probe/media-format-vision"

VISION_SPEC: dict[str, Any] = {
    "name": VISION_MODEL,
    "display_name": "Format Vision",
    "description": "declares vision capability",
    "capabilities": {"vision": True},
}

#: mime 认不出（既不是 png/jpeg/gif/webp）的拒绝文案。
UNSUPPORTED_DETAIL = (
    "not a supported image (gif/jpeg/png/webp expected; "
    "detected from content, not from the file extension)"
)


########## 取证助手


def image_parts(message: Mapping[str, Any]) -> list[dict[str, Any]]:
    content = message.get("content")
    parts = content if isinstance(content, list) else []
    return [part for part in parts if part.get("type") == "image_url"]


def data_url(part: Mapping[str, Any]) -> tuple[str, bytes]:
    """image part → (mime, 解码后的字节)。"""
    url = str(part["image_url"]["url"])
    header, payload = url.split(",", 1)
    assert header.startswith("data:") and header.endswith(";base64"), header
    return header[len("data:") : -len(";base64")], base64.b64decode(payload)


def user_messages(request_body: Mapping[str, Any]) -> list[dict[str, Any]]:
    messages = request_body["messages"]
    assert isinstance(messages, list), request_body
    return [m for m in messages if isinstance(m, dict) and m.get("role") == "user"]


async def assert_rejected(
    probe: Probe, session_id: str, data: bytes, detail: str
) -> None:
    """上传被 400 拒绝，且 detail 逐字命中（文案漂移必须变红）。"""
    with pytest.raises(DriverHttpError) as failure:
        await probe.driver_required.http.upload_media(session_id, data)
    call = failure.value.call
    assert call.status == 400, call.render()
    assert (call.response or {}).get("detail") == detail, call.render()
    assert not media_dir(probe, session_id).exists(), (
        f"被拒绝的 {len(data)} 字节在媒体目录里留下了痕迹"
    )


########## 场景 1：四种格式的上传事实


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_upload_reports_true_facts_for_every_supported_format(
    probe: Probe,
) -> None:
    """PNG / JPEG / GIF / WebP 各上传一次：mime + 尺寸 + 字节数 + sha256 全对。

    覆盖点：`sniff_image_mime` 的四条判定（含 gif/jpeg/webp 三个此前无场景的臂）、
    `image_dimensions` 的四路分派、四个头部解析器的**正常路径**
    （PNG IHDR / GIF LSD / JPEG SOFn 段扫描 / WebP VP8X·VP8L·VP8）。
    """
    session = await probe.session(model=VISION_MODEL)
    http = probe.driver_required.http
    cases = [
        ("png", png(3, 2, tint=0x12), "image/png", 3, 2),
        ("jpeg", jpeg(640, 480), "image/jpeg", 640, 480),
        ("gif", gif(7, 5), "image/gif", 7, 5),
        ("webp-vp8x", webp_vp8x(400, 300), "image/webp", 400, 300),
        ("webp-vp8l", webp_vp8l(300, 200), "image/webp", 300, 200),
        ("webp-vp8", webp_vp8(320, 240), "image/webp", 320, 240),
    ]
    expected_objects: list[str] = []
    for label, data, mime, width, height in cases:
        response = await http.upload_media(
            session.session_id, data, name=f"{label}.bin"
        )
        media = response["media"]
        assert media == {
            "id": sha256(data),
            "mime": mime,
            "bytes": len(data),
            "width": width,
            "height": height,
            "name": f"{label}.bin",
        }, (label, response)
        expected_objects.append(media["id"])

    # 内容寻址：四种格式各一个对象，落点就是各自的 sha256。
    assert object_names(probe, session.session_id) == sorted(expected_objects)


########## 场景 2：畸形头 → "尺寸不可解析"（按格式归因）


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_unrecognized_bytes_are_rejected_as_unsupported(probe: Probe) -> None:
    """四种魔数之外（含 11 字节的伪 RIFF）：400 + "not a supported image"。

    覆盖点：`sniff_image_mime` 的 WebP 判定在 RIFF 前缀之后**必须两个条件都成立**
    ——11 字节的伪 RIFF（长度够不上 ``data[8:12]``）与 RIFF-but-WAVE 都走到否定臂：
    头对了也不能误判成 webp。
    """
    session = await probe.session(model=VISION_MODEL)
    for data in (
        b"RIFF" + b"\x00\x00\x00\x00" + b"WEB",  # 11 字节：RIFF 对但短
        b"RIFF" + b"\x00\x00\x00\x00" + b"WAVE",  # RIFF 但不是 WEBP
        b"not an image at all",
        jpeg_soi_without_marker(),
    ):
        await assert_rejected(probe, session.session_id, data, UNSUPPORTED_DETAIL)


########## 场景 4：ReadImage 按内容判格式（扩展名不参与）


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_image_detects_format_by_content_not_extension(probe: Probe) -> None:
    """三份"扩展名说谎"的图片：信封与 tool_media 的 mime 跟字节走。

    覆盖点：`sniff_image_mime` 三条臂 + `image_dimensions` 三路分派 +
    `image_mime_label` 的短名映射（信封里的 ``jpeg`` / ``gif`` / ``webp``）+ 工具
    侧的 ``name`` 取 basename。
    """
    files = [
        ("shot.png", jpeg(64, 48), "image/jpeg", "jpeg", 64, 48),
        ("anim.png", gif(12, 9), "image/gif", "gif", 12, 9),
        ("art.webp", webp_vp8x(40, 30), "image/webp", "webp", 40, 30),
    ]
    for name, data, _mime, _label, _width, _height in files:
        write_workspace_file(probe, name, data)

    probe.register(
        VISION_MODEL,
        Turn.of(
            tool_calls=[ToolCall("ReadImage", {"path": name}) for name, *_ in files]
        ),
        Turn.of(text="three formats"),
    )
    session = await probe.session(model=VISION_MODEL, tools=["ReadImage"])
    result = await session.chat("read all three")
    assert result.data["subtype"] == "success", result.data

    events = session.watch.events("tool_call_result", where={"tool_name": "ReadImage"})
    assert len(events) == len(files), [event.index for event in events]
    by_name = {event.data["tool_media"][0]["name"]: event for event in events}
    for name, data, mime, label, width, height in files:
        event = by_name[name]
        assert event.data["tool_success"] is True, event.data
        ref = event.data["tool_media"][0]
        assert ref == {
            "id": sha256(data),
            "mime": mime,
            "bytes": len(data),
            "width": width,
            "height": height,
            "name": name,
        }, (name, ref)
        envelope = str(event.data["tool_result"])
        assert f"| {label} {width}x{height} |" in envelope, envelope
        assert envelope.startswith("[image: ") and envelope.endswith("]"), envelope

    # 请求里三张图都在（followup 形态：段后一条 user 消息），字节不落 history。
    body = probe.context(VISION_MODEL, 1).body
    parts = [part for message in user_messages(body) for part in image_parts(message)]
    assert len(parts) == len(files), body
    history_raw = session.history.path.read_text(encoding="utf-8")
    assert "image_url" not in history_raw and "data:image" not in history_raw


########## 场景 5：端到端 mime（上传 → 引用 → 请求体）


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_uploaded_formats_keep_their_mime_in_the_model_request(
    probe: Probe,
) -> None:
    """jpeg/gif/webp 三条引用进同一条消息：请求体各自 ``data:<mime>;base64``。

    覆盖点：入口闸门的 mime 白名单对非 png 格式同样成立（写错 mime 会让上游
    400），以及序列化层按 ``MediaRef.mime`` 逐位发射（不是硬编码 png）。
    """
    probe.register(VISION_MODEL, Turn.of(text="all three seen"))
    session = await probe.session(model=VISION_MODEL)
    http = probe.driver_required.http
    uploads = [
        (await http.upload_media(session.session_id, data, name=name))["media"]
        for name, data in (
            ("photo.jpg", jpeg(64, 48)),
            ("sticker.gif", gif(12, 9)),
            ("canvas.webp", webp_vp8l(30, 20)),
        )
    ]

    await session.send("three at once", media=uploads)
    result = await session.watch.expect(["turn_result", "error"], within=30)
    assert result.type == "turn_result" and result.data["subtype"] == "success", (
        result.data
    )

    body = probe.context(VISION_MODEL, 0).body
    parts = [part for message in user_messages(body) for part in image_parts(message)]
    assert len(parts) == 3, body
    for part, ref in zip(parts, uploads, strict=True):
        mime, _payload = data_url(part)
        assert mime == ref["mime"], (mime, ref)

    # 逐字节：data URL 解码 == 会话目录里的对象（内容寻址 ⇒ id 即 sha256）。
    for part, ref in zip(parts, uploads, strict=True):
        _mime, payload = data_url(part)
        assert sha256(payload) == ref["id"], ref


########## 场景 6：同一格式的两条解析差异（fill bytes / standalone marker）
