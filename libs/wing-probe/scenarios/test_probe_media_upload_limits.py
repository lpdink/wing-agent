"""上传端点的尺寸与元数据边界（``images.max_bytes`` / ``images.max_edge`` / ``name`` / 收包顺序）。

被守的语义：

- **不看声明只看真实字节**：``Content-Length`` 缺席（chunked 收包）时预检无从判断，
  字节闸门必须按真实字节兜底——声明值是优化，不是判据；
- **长边是另一道闸门**：``images.max_edge`` 超限 400（与 ``ReadImage`` 同一口径），
  贴着上限的图照常入库——字节闸门管不到它（两张都是几百字节）；
- **``name`` 是展示素材但有条数上限**：超限 400（在构造引用之前），恰好等于上限时
  照常入库；上限按**字符**计（CJK 名合法），不是字节；
- **拒绝零副作用**：四条拒绝路径都不在会话媒体目录里留对象。

断言只锚定两个取证面：**HTTP 响应**（状态 + detail 原文）与**文件系统**（媒体目录
清单）。收包顺序场景用裸 socket，因为"没有 ``Content-Length``"这件事 httpx 表达不了。
"""

from __future__ import annotations


import asyncio
import contextlib
from urllib.parse import urlsplit

import pytest

from _probe_media_images import (
    media_dir,
    object_names,
    png,
    png_padded,
    sha256,
)
from wing_probe import DriverHttpError, Probe

# ── 模型与配置 ────────────────────────────────────────────────────

VISION_MODEL = "probe/media-limit-vision"

VISION_SPEC = {
    "name": VISION_MODEL,
    "display_name": "Limit Vision",
    "description": "declares vision capability",
    "capabilities": {"vision": True},
}

#: KiB 量级的上限：2500 B 的图超限，1200 B 的图合法。
KIB_LIMIT_IMAGES = {"max_bytes": 1500}

#: 名称上限（字符数；`MediaRef.name` 与上传闸门共用同一常量）。
NAME_MAX_CHARS = 255

#: 长边上限场景的旋钮值（刻意 ≠ 默认 8000）：`320x100` 在默认档下会放行，只有真读到
#: 配置才被拒——这是"生效的是配置值、不是硬编码"的判别面。
EDGE_LIMIT_IMAGES = {"max_edge": 300}

#: 裸 socket 场景读响应的上限（拒绝发生在收包之前，响应应当是毫秒级）。
RAW_WAIT_SECONDS = 10.0


########## 场景 1：不看声明，只看真实字节


async def raw_chunked_upload(
    probe: Probe, session_id: str, data: bytes
) -> tuple[int, str]:
    """裸 socket 发一个 **chunked** 上传（不带 ``Content-Length``，body 只能边收边判）。

    这是"真实字节兜底"的唯一观测面：声明值缺席 ⇒ ``Content-Length`` 预检无从判断，
    超限只能由收包之后的字节闸门拒绝。
    """
    assert probe.env.port is not None, "网关还没起来"
    endpoint = urlsplit(probe.env.gateway_url)
    host = endpoint.hostname or "127.0.0.1"
    port = endpoint.port or probe.env.port
    query = f"session_id={session_id}"
    reader, writer = await asyncio.open_connection(host, port)
    try:
        writer.write(
            (
                f"POST /api/session/media?{query} HTTP/1.1\r\n"
                f"Host: {host}:{port}\r\n"
                "Content-Type: application/octet-stream\r\n"
                "Transfer-Encoding: chunked\r\n"
                "Connection: close\r\n"
                "\r\n"
                f"{len(data):x}\r\n"
            ).encode()
            + data
            + b"\r\n0\r\n\r\n"
        )
        await writer.drain()
        raw = await asyncio.wait_for(reader.read(-1), timeout=RAW_WAIT_SECONDS)
    finally:
        writer.close()
        with contextlib.suppress(Exception):
            await writer.wait_closed()
    text = raw.decode("utf-8", errors="replace")
    assert text.startswith("HTTP/"), f"响应不是 HTTP 报文：{text!r}"
    return int(text.split(" ", 2)[1]), text


@pytest.mark.probe_env(models=[VISION_SPEC], images=KIB_LIMIT_IMAGES)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_oversize_body_without_content_length_is_caught_by_real_bytes(
    probe: Probe,
) -> None:
    """chunked 收包（无声明值）+ 超限字节 → 400「image too large」+ 零副作用。

    覆盖点：预检的"没有 Content-Length"分支与按**真实字节**判定的字节闸门
    （此前只有*声明值*超限的路径被覆盖）。
    """
    session = await probe.session(model=VISION_MODEL)
    too_big = png_padded(2500, tint=0x84)
    accepted = png_padded(1200, tint=0x85)

    status, text = await raw_chunked_upload(probe, session.session_id, too_big)
    assert status == 400, text
    assert "image too large" in text and "images.max_bytes" in text, text
    assert not media_dir(probe, session.session_id).exists(), (
        "按真实字节拒绝的路径在存储上留下了痕迹"
    )

    # 同一条通道上合法的 chunked 上传照常入库（收包逻辑本身没坏）。
    status_ok, text_ok = await raw_chunked_upload(probe, session.session_id, accepted)
    assert status_ok == 200, text_ok
    assert object_names(probe, session.session_id) == [sha256(accepted)]


########## 场景 3：name 的长度边界（按字符计）


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_name_length_boundary_is_counted_in_characters(probe: Probe) -> None:
    """``name`` 恰好 255 字符 → 入库；256 字符 → 400（在构造引用之前）。

    另外钉住"按字符不按字节"：200 个 CJK 字符（600 字节）是合法的展示名——
    上限若按字节计，这个显然正常的中文文件名会被误拒。
    """
    session = await probe.session(model=VISION_MODEL)
    http = probe.driver_required.http

    at_limit = "a" * NAME_MAX_CHARS
    first = await http.upload_media(
        session.session_id, png(2, 2, tint=0x91), name=at_limit
    )
    assert first["media"]["name"] == at_limit, first

    cjk = "图" * 200
    second = await http.upload_media(session.session_id, png(2, 2, tint=0x92), name=cjk)
    assert second["media"]["name"] == cjk, second

    with pytest.raises(DriverHttpError) as failure:
        await http.upload_media(
            session.session_id, png(2, 2, tint=0x93), name="b" * (NAME_MAX_CHARS + 1)
        )
    call = failure.value.call
    assert call.status == 400, call.render()
    assert (call.response or {}).get("detail") == (
        "image name too long: 256 characters exceeds the 255 character limit"
    ), call.render()

    # 三次请求只落下两个对象（第 256 个字符那次没有落盘）。
    assert object_names(probe, session.session_id) == sorted(
        [first["media"]["id"], second["media"]["id"]]
    )


########## 场景 4：长边边界（`images.max_edge`，与 ReadImage 同一道闸门）


@pytest.mark.probe_env(models=[VISION_SPEC], images=EDGE_LIMIT_IMAGES)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_upload_refuses_long_edge_above_the_configured_bound(
    probe: Probe,
) -> None:
    """``images.max_edge: 300``：320x100 → 400（detail 逐字），300x100 → 200 入库。

    注入值刻意 ≠ 默认 8000：``320x100`` 在默认档下会被放行，被拒就说明**线上生效
    的是配置里的值**。字节闸门在这里无关（两张都只有几百字节）——这是与
    ``ReadImage`` 同一个上限的 HTTP 入口（两处同口径，见 ``images.max_edge`` 的 notes）。
    """
    session = await probe.session(model=VISION_MODEL)
    http = probe.driver_required.http

    over = png(320, 100, tint=0x94)
    with pytest.raises(DriverHttpError) as failure:
        await http.upload_media(session.session_id, over)
    call = failure.value.call
    assert call.status == 400, call.render()
    assert (call.response or {}).get("detail") == (
        "image too large in pixels: 320x100 exceeds the 300 px long-edge limit "
        "(config images.max_edge)"
    ), call.render()
    assert not media_dir(probe, session.session_id).exists(), (
        "长边拒绝的路径在存储上留下了痕迹"
    )

    # 贴着上限的那张照常入库（边界是"严格大于"，闸门不误伤）。
    accepted = png(300, 100, tint=0x95)
    uploaded = await http.upload_media(session.session_id, accepted)
    assert uploaded["media"]["width"] == 300, uploaded
    assert object_names(probe, session.session_id) == [sha256(accepted)]
