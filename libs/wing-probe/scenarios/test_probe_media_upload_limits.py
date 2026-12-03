"""上传端点的尺寸与元数据边界（``images.max_bytes`` / ``name`` / 收包顺序）。

被守的语义：

- **人类可读尺寸在两条通道上是同一份口径**：``format_size`` 的 KiB 形态
  （``N.N KB``）与进位形态（``1024.0 KB`` → ``1.0 MB``）同时出现在工具信封与
  上传拒绝文案里——同一个数值不该有两套写法，也不该有"1024.0 KB"这种单位内溢出；
- **不看声明只看真实字节**：``Content-Length`` 缺席（chunked 收包）时预检无从判断，
  字节闸门必须按真实字节兜底——声明值是优化，不是判据；
- **``name`` 是展示素材但有条数上限**：超限 400（在构造引用之前），恰好等于上限时
  照常入库；上限按**字符**计（CJK 名合法），不是字节；
- **拒绝零副作用**：三种拒绝路径都不在会话媒体目录里留对象。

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
    write_workspace_file,
)
from wing_probe import DriverHttpError, Probe, ToolCall, Turn

# ── 模型与配置 ────────────────────────────────────────────────────

VISION_MODEL = "probe/media-limit-vision"

VISION_SPEC = {
    "name": VISION_MODEL,
    "display_name": "Limit Vision",
    "description": "declares vision capability",
    "capabilities": {"vision": True},
}

#: KiB 量级的上限：2500 B 的图超限（"2.4 KB"），1200 B 的图合法（"1.2 KB"）。
KIB_LIMIT_IMAGES = {"max_bytes": 1500}

#: 上限与载荷都落在 [1024 KiB, 1 MiB) 区间：`format_size` 的 KiB 数值会进位到
#: 1024.0，必须改用 MB 表达（同一数值的两个单位不能同时出现）。
CARRY_LIMIT_IMAGES = {"max_bytes": 1_048_000}
CARRY_PAYLOAD_BYTES = 1_048_570

#: 名称上限（字符数；`MediaRef.name` 与上传闸门共用同一常量）。
NAME_MAX_CHARS = 255

#: 裸 socket 场景读响应的上限（拒绝发生在收包之前，响应应当是毫秒级）。
RAW_WAIT_SECONDS = 10.0


########## 场景 1：KiB 形态与进位形态


@pytest.mark.probe_env(models=[VISION_SPEC], images=KIB_LIMIT_IMAGES)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_kilobyte_sizes_are_reported_on_both_sides_of_the_limit(
    probe: Probe,
) -> None:
    """同一个 KiB 量级的数值：工具信封写 ``1.2 KB``、拒绝文案写 ``2.4 KB``。

    覆盖点：``format_size`` 的 KiB 分支（此前只有 ``N bytes`` 与 ``N.N MB`` 两个
    区间被覆盖，中间整整一段没有场景）。
    """
    small = png_padded(1200, tint=0x81)
    big = png_padded(2500, tint=0x82)
    write_workspace_file(probe, "small.png", small)

    probe.register(
        VISION_MODEL,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "small.png"})]),
        Turn.of(text="small one read"),
    )
    session = await probe.session(model=VISION_MODEL, tools=["ReadImage"])
    result = await session.chat("read the small image")
    assert result.data["subtype"] == "success", result.data

    event = session.watch.events("tool_call_result", where={"tool_name": "ReadImage"})[
        0
    ]
    assert event.data["tool_success"] is True, event.data
    envelope = str(event.data["tool_result"])
    assert "| 1.2 KB |" in envelope, envelope
    assert "bytes |" not in envelope, envelope

    with pytest.raises(DriverHttpError) as failure:
        await probe.driver_required.http.upload_media(session.session_id, big)
    call = failure.value.call
    assert call.status == 400, call.render()
    assert (call.response or {}).get("detail") == (
        "image too large: 2.4 KB exceeds the 1.5 KB per-image limit "
        "(config images.max_bytes)"
    ), call.render()
    # 拒绝没有留下对象（上一轮 ReadImage 已经入库的对象还在，仅此一份）。
    assert object_names(probe, session.session_id) == [sha256(small)]


@pytest.mark.probe_env(models=[VISION_SPEC], images=CARRY_LIMIT_IMAGES)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_sizes_that_round_to_1024_kb_are_reported_in_megabytes(
    probe: Probe,
) -> None:
    """``1 048 570 B`` 四舍五入到 1024.0 KB → 文案改用 ``1.0 MB``（单位内不溢出）。

    覆盖点：``format_size`` 的进位分支——KB 数值进位到 1024.0 时不写
    "1024.0 KB"（同一单位内数值恒 < 1024），而是换成 MB 表达同一数值。
    """
    session = await probe.session(model=VISION_MODEL)
    payload = png_padded(CARRY_PAYLOAD_BYTES, tint=0x83)
    with pytest.raises(DriverHttpError) as failure:
        await probe.driver_required.http.upload_media(session.session_id, payload)
    call = failure.value.call
    assert call.status == 400, call.render()
    detail = str((call.response or {}).get("detail", ""))
    assert detail == (
        "image too large: 1.0 MB exceeds the 1023.4 KB per-image limit "
        "(config images.max_bytes)"
    ), detail
    assert "1024.0 KB" not in detail, detail
    assert not media_dir(probe, session.session_id).exists()


########## 场景 2：没有 Content-Length 时按真实字节兜底


async def raw_chunked_upload(
    probe: Probe, session_id: str, data: bytes, *, name: str | None = None
) -> tuple[int, str]:
    """裸 socket 发一个 **chunked** 上传（不带 ``Content-Length``，body 只能边收边判）。

    这是"真实字节兜底"的唯一观测面：声明值缺席 ⇒ ``Content-Length`` 预检无从判断，
    超限只能由收包之后的字节闸门拒绝。
    """
    assert probe.env.port is not None, "网关还没起来"
    endpoint = urlsplit(probe.env.gateway_url)
    host = endpoint.hostname or "127.0.0.1"
    port = endpoint.port or probe.env.port
    query = f"session_id={session_id}" + (f"&name={name}" if name else "")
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

    覆盖点：``preflight_body_size`` 的"没有 Content-Length"分支与字节闸门的
    ``len(data) > max_bytes`` 分支（此前只有**声明值**超限的路径被覆盖）。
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
