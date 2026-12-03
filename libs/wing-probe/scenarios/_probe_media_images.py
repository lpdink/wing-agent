"""媒体场景共用的图片字节构造器与取证助手（只用 stdlib，不 import wing）。

四个格式的**合法头**与**故意畸形头**都按字节现场拼，不引 base64 常量：
被测解析器只读头部（PNG IHDR / GIF LSD / JPEG SOFn 段扫描 / WebP RIFF chunk），
所以"合法"不需要可解码的像素数据，畸形文件可以精确到某一个解析分支。

每条构造器的 docstring 说明它钉住解析器的哪一个判定（就是断言失败时的现场）。
"""

from __future__ import annotations

import hashlib
import struct
import zlib
from pathlib import Path
from typing import Any

from wing_probe import Probe

PNG_SIG = b"\x89PNG\r\n\x1a\n"


########## PNG


def png(width: int = 2, height: int = 2, *, tint: int = 0xE0) -> bytes:
    """合法的最小 PNG（8-bit RGB、真 IDAT/IEND 与 CRC）；`tint` 使不同场景互异。"""

    def chunk(tag: bytes, payload: bytes) -> bytes:
        body = tag + payload
        return (
            struct.pack(">I", len(payload)) + body + struct.pack(">I", zlib.crc32(body))
        )

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    pixels = bytes((tint, 0x40, 0x80))
    raw = b"".join(b"\x00" + pixels * max(width, 1) for _ in range(max(height, 1)))
    return (
        PNG_SIG
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(raw, 1))
        + chunk(b"IEND", b"")
    )


def png_zero_width() -> bytes:
    """PNG 头部合法但 IHDR 宽度为 0（`_png_dimensions` 的 `width <= 0` 分支）。"""
    ihdr = struct.pack(">IIBBBBB", 0, 4, 8, 2, 0, 0, 0)
    return PNG_SIG + struct.pack(">I", len(ihdr)) + b"IHDR" + ihdr


def png_short_header(length: int = 20) -> bytes:
    """签名 + IHDR 前缀，但整体短于 24 字节（`len(data) < 24` 分支）。"""
    return (PNG_SIG + struct.pack(">I", 13) + b"IHDR" + b"\x00" * 4)[:length]


def png_padded(size: int, *, tint: int = 0xCC) -> bytes:
    """合法 PNG 尾部补零到恰 ``size`` 字节（IEND 之后的尾随字节不参与解析）。

    尺寸门（``os.stat`` / 字节闸门）按声明与真实字节判定，内容只要"确实是图片"
    ——补零让尺寸精确可控，不必真造几 MiB 像素数据。
    """
    base = png(2, 2, tint=tint)
    assert size > len(base), f"{size} <= {len(base)}: no room to pad"
    return base + b"\x00" * (size - len(base))


def png_not_ihdr_first() -> bytes:
    """签名后第一个 chunk 不是 IHDR（`data[12:16] != b"IHDR"` 分支，非 CgBI）。"""
    return PNG_SIG + struct.pack(">I", 4) + b"sRGB" + b"\x00\x00\x00\x00" * 2


def cgbi_png() -> bytes:
    """Apple CgBI 变体 PNG 的字节特征：签名后紧跟 ``CgBI`` chunk（IHDR 在偏移 28）。"""
    return (
        PNG_SIG
        + struct.pack(">I", 4)
        + b"CgBI"
        + b"\x00\x00\x00\x00"
        + struct.pack(">I", 13)
        + b"IHDR"
        + struct.pack(">IIBBBBB", 3, 2, 8, 6, 0, 0, 0)
    )


########## GIF


def gif(width: int = 7, height: int = 5, *, version: bytes = b"GIF89a") -> bytes:
    """合法 GIF：`GIF87a`/`GIF89a` + logical screen descriptor（小端宽高）。"""
    return version + struct.pack("<HH", width, height) + b"\x00\x00\x00" + b";"


def gif_zero_height() -> bytes:
    """GIF 逻辑屏高度为 0（`height <= 0` 分支）。"""
    return b"GIF89a" + struct.pack("<HH", 9, 0) + b"\x00\x00\x00"


def gif_short() -> bytes:
    """GIF 魔数合法但短于 10 字节（`len(data) < 10` 分支）。"""
    return b"GIF87a" + b"\x01"


########## JPEG


def _jpeg_segment(marker: int, payload: bytes) -> bytes:
    """JPEG 段：``FF <marker> <len:2 BE> payload``（len 含自身的 2 字节）。"""
    return bytes((0xFF, marker)) + struct.pack(">H", len(payload) + 2) + payload


def jpeg(width: int = 640, height: int = 480, *, extras: bytes = b"") -> bytes:
    """合法 JPEG 头：SOI + APP0(JFIF) + SOF0（段扫描要跳过 APP0 才找到 SOF）。

    ``extras`` 插在 SOI 之后、APP0 之前——畸形场景用它制造"段间杂物"
    （fill bytes / standalone marker / SOS …）。
    """
    app0 = _jpeg_segment(0xE0, b"JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00")
    sof0 = _jpeg_segment(
        0xC0, b"\x08" + struct.pack(">HH", height, width) + b"\x01\x01\x11\x00"
    )
    return b"\xff\xd8" + extras + app0 + sof0 + b"\xff\xd9"


def jpeg_fill_bytes() -> bytes:
    """SOI 之后有填充 ``FF``（段间 fill bytes：marker 前允许重复 0xFF）。"""
    return jpeg(extras=b"\xff")


def jpeg_standalone_marker() -> bytes:
    """SOI 之后是 standalone marker（RST0 无长度字段）——不该被当作段头。"""
    return jpeg(extras=b"\xff\xd0")


def jpeg_soi_without_marker() -> bytes:
    """SOI 之后的字节不是 0xFF（`data[i] != 0xFF` 分支）。"""
    return b"\xff\xd8" + b"\x00\x00"


def jpeg_after_segment_not_marker() -> bytes:
    """SOI 的头三字节必然是 ``FF D8 FF``，所以 `data[i] != 0xFF` 只能在**段后**命中。

    这里 APP0 之后跟两个非标记字节：段扫描越过 APP0 后在偏移 20 处撞上 0x00。
    """
    return (
        b"\xff\xd8"
        + _jpeg_segment(0xE0, b"JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00")
        + b"\x00\x00"
    )


def jpeg_sos_first() -> bytes:
    """SOF 之前就遇到 SOS（`marker == 0xDA` 分支：之后不会再有 SOF）。"""
    return b"\xff\xd8" + _jpeg_segment(0xDA, b"\x01\x01\x00\x00\x3f\x00")


def jpeg_truncated_length() -> bytes:
    """段头被截断：只剩 ``FF <marker>``，长度字段放不下（`i + 4 > n` 分支）。"""
    return b"\xff\xd8\xff\xe0"


def jpeg_zero_segment_length() -> bytes:
    """段长度声明为 1（`seg_len < 2` 分支）。"""
    return b"\xff\xd8\xff\xe0\x00\x01" + b"\x00\x00"


def jpeg_segment_overrun() -> bytes:
    """段长度声明超出文件末尾（`i + 2 + seg_len > n` 分支）。"""
    return b"\xff\xd8" + b"\xff\xe0" + struct.pack(">H", 64) + b"\x00\x00\x00\x00"


def jpeg_sof_too_short() -> bytes:
    """SOF 段长度 < 7（读不出精度 / 高 / 宽：`seg_len < 7` 分支）。"""
    return b"\xff\xd8" + b"\xff\xc0" + struct.pack(">H", 6) + b"\x08\x00\x00\x00"


def jpeg_zero_height() -> bytes:
    """SOF 声明高度为 0（`height <= 0` 分支）。"""
    return jpeg(width=8, height=0)


def jpeg_only_app0() -> bytes:
    """只有 APP0、没有 SOF：段扫描走到文件末尾仍未命中（while 循环自然结束）。"""
    return b"\xff\xd8" + _jpeg_segment(
        0xE0, b"JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00"
    )


########## WebP


def _riff(fourcc: bytes, payload: bytes) -> bytes:
    """RIFF/WEBP 容器：``RIFF <size> WEBP`` + 一个 chunk（size 由 chunk 长度推出）。"""
    chunk = fourcc + struct.pack("<I", len(payload)) + payload
    return b"RIFF" + struct.pack("<I", len(chunk) + 4) + b"WEBP" + chunk


def webp_vp8x(width: int = 400, height: int = 300) -> bytes:
    """扩展画布：VP8X payload 里 24 位小端存 (w-1) / (h-1)。"""
    payload = b"\x00\x00\x00\x00" + _le24(width - 1) + _le24(height - 1)
    return _riff(b"VP8X", payload)


def webp_vp8l(width: int = 300, height: int = 200) -> bytes:
    """无损：payload = 签名 0x2F + 位打包的 (w-1) 14 位 + (h-1) 14 位。"""
    packed = _pack_vp8l(width - 1, height - 1)
    return _riff(b"VP8L", b"\x2f" + packed)


def webp_vp8(width: int = 320, height: int = 240) -> bytes:
    """有损：3 字节帧标签 + 起始码 9D 01 2A + 两字节宽高（各 14 位有效）。"""
    payload = b"\x30\x01\x00" + b"\x9d\x01\x2a" + struct.pack("<HH", width, height)
    return _riff(b"VP8 ", payload)


def webp_short_container() -> bytes:
    """RIFF/WEBP 头合法但只有 12 字节（`len(data) < 16` 分支）。"""
    return b"RIFF" + struct.pack("<I", 4) + b"WEBP"


def webp_unknown_chunk() -> bytes:
    """容器里是解析器不认识的 chunk（`fourcc` 都不匹配 → None）。"""
    return _riff(b"ALPH", b"\x00" * 8)


def webp_vp8x_short() -> bytes:
    """VP8X chunk 短于 30 字节（`len(data) < 30` 分支）。"""
    return _riff(b"VP8X", b"\x00" * 6)


def webp_vp8l_bad_signature() -> bytes:
    """VP8L payload 首字节不是 0x2F（`data[20] != 0x2F` 分支）。"""
    return _riff(b"VP8L", b"\x00" + _pack_vp8l(4, 4))


def webp_vp8l_short() -> bytes:
    """VP8L chunk 短于 25 字节（`len(data) < 25` 分支）。"""
    return _riff(b"VP8L", b"\x2f\x00")


def webp_vp8_bad_sync() -> bytes:
    """VP8 内缺少起始码 ``9D 01 2A``（`data[23:26] != …` 分支）。"""
    return _riff(b"VP8 ", b"\x30\x01\x00" + b"\x00\x00\x00" + struct.pack("<HH", 4, 4))


def webp_vp8_short() -> bytes:
    """VP8 帧头短于 30 字节（`len(data) < 30` 分支）。"""
    return _riff(b"VP8 ", b"\x30\x01\x00")


def webp_vp8_zero_width() -> bytes:
    """VP8 帧头宽高为 0（`width <= 0 or height <= 0` 分支）。"""
    return _riff(b"VP8 ", b"\x30\x01\x00" + b"\x9d\x01\x2a" + struct.pack("<HH", 0, 8))


def _le24(value: int) -> bytes:
    return struct.pack("<I", value)[:3]


def _pack_vp8l(width: int, height: int) -> bytes:
    """VP8L 的 14 + 14 位打包（与解析器逐位互逆，见 `_webp_dimensions`）。"""
    return bytes(
        (
            width & 0xFF,
            ((width >> 8) & 0x3F) | ((height & 0x03) << 6),
            (height >> 2) & 0xFF,
            (height >> 10) & 0x0F,
        )
    )


########## 取证助手


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def media_dir(probe: Probe, session_id: str) -> Path:
    """会话私有媒体目录（未写过对象时**不存在**）。"""
    return probe.env.session_dir(session_id) / "media"


def object_names(probe: Probe, session_id: str) -> list[str]:
    """媒体目录里的对象名清单（目录不存在 = 空清单）。"""
    directory = media_dir(probe, session_id)
    return [] if not directory.is_dir() else sorted(p.name for p in directory.iterdir())


def write_workspace_file(probe: Probe, name: str, data: bytes) -> Path:
    """把字节写进 probe workspace，返回绝对路径（工具按 workspace 解析相对路径）。"""
    path = probe.workspace / name
    path.write_bytes(data)
    return path


def content_parts(message: Any) -> list[dict[str, Any]]:
    """消息 content → part 列表（str 视为单个 text part；空串 → 空表）。"""
    content = message.get("content") if isinstance(message, dict) else None
    if isinstance(content, str):
        return [{"type": "text", "text": content}] if content else []
    parts = content if isinstance(content, list) else []
    return [part for part in parts if isinstance(part, dict)]
