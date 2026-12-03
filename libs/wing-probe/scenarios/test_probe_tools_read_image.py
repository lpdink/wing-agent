"""ReadImage 工具场景：能力门禁文案与读图失败面。

被守的语义（`tools/builtin/read_image.py`）：

- **能力门禁在任何文件 I/O 之前**：模型未声明 ``capabilities: {vision: true}`` 时直接
  拒绝（给不存在的路径也只得到门禁文案——"No file was read" 是字面事实），文案给出
  可照抄的 config.yaml 片段，并在同 provider 内存在 vision 模型时点名"换模型"；
- **失败面**逐类独立且可自纠：缺文件 / 目录 / 空文件 / 不是支持的图片（附 ``sips``
  转换命令）/ 头部损坏（报出格式名）/ Apple CgBI 变体（归因准确，不误报"损坏"）/
  权限被拒（reason_of 的原因串）；
- 错误一律 `ToolError`（`tool_success=false`），不逃逸成异常。

断言面：事件时间线（`tool_call_result` 的模型可见回执 + success 标记）。
"""

from __future__ import annotations

import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
VISION_MODEL = "probe/tools-read-image-vision"
TEXT_MODEL = "probe/tools-read-image-text"

VISION_SPEC = {"name": VISION_MODEL, "capabilities": {"vision": True}}
TEXT_SPEC = {"name": TEXT_MODEL, "capabilities": {"vision": False}}

#: 支持格式清单（协议常量：`media/facts.py` 的 SUPPORTED_IMAGE_FORMATS）。
SUPPORTED = "gif/jpeg/png/webp"

#: 一个合法的 1x1 PNG 头（只用来证明"坏文件"分支确实按内容判定）。
PNG_SIG = b"\x89PNG\r\n\x1a\n"
#: IHDR 声明存在但文件被截断（尺寸解析必失败、且不是 CgBI 变体）。
CORRUPT_PNG = PNG_SIG + b"\x00\x00\x00\x0dIHDR\x00\x00"
#: Apple CgBI 变体（签名后紧跟 CgBI chunk：IHDR 在偏移 28，标准解析必失败）。
CGBI_PNG = PNG_SIG + b"\x00\x00\x00\x10CgBI\x00\x00\x00\x00IHDR\x00\x00\x00\x10"


def _result(session: Session, call_id: str) -> Event:
    matches = [
        event
        for event in session.watch.events(type="tool_call_result")
        if event.data["tool_call_id"] == call_id
    ]
    assert len(matches) == 1, [event.data for event in matches]
    return matches[0]


def _error(session: Session, call_id: str) -> str:
    result = _result(session, call_id)
    assert result.data["tool_success"] is False, result.data
    return str(result.data["tool_result"])


def _no_vision_lines(model: str) -> list[str]:
    """门禁文案的公共前缀（模型名 + 未读文件 + 可照抄的 config 片段）。"""
    return [
        f"ReadImage: model '{model}' does not declare vision capability — "
        "images cannot be attached. No file was read.",
        f"To enable it, declare vision for '{model}' in config.yaml, e.g.:",
        "  providers:",
        "    - name: probe",
        "      models:",
        f'        - name: "{model}"',
        "          capabilities: {vision: true}",
    ]


@pytest.mark.probe_env(models=[TEXT_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_image_gate_rejects_before_touching_the_file(probe: Probe) -> None:
    """无视觉能力：不 stat / 不读文件，文案给出 config 片段且没有"换模型"建议。

    WHEN 一个只声明了文本能力的模型对**不存在**的路径调用 ReadImage
    THEN 回执是门禁文案（不是 ``No such file``——门禁先于 I/O），逐字包含模型名与
    可照抄的 ``capabilities: {vision: true}`` 片段；provider 里没有别的 vision 模型，
    因此不带"Alternatively, switch to …"这一行。
    """
    probe.register(
        TEXT_MODEL,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "never-there.png"})]),
        Turn.of(text="rejected"),
    )
    session = await probe.session(model=TEXT_MODEL, tools=["ReadImage"])
    await session.chat("look at this image")

    text = _error(session, _only_call_id(session))
    assert text == "\n".join(_no_vision_lines(TEXT_MODEL)), text
    assert "No such file" not in text, text
    assert "Alternatively" not in text, text
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[TEXT_MODEL, VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_image_gate_points_at_a_vision_sibling(probe: Probe) -> None:
    """同 provider 里有 vision 模型时，门禁文案点名"换模型"这条出路。

    WHEN 同一个 provider 声明了文本模型（**裸字符串**形态）与一个 vision 模型，
    文本模型调用 ReadImage
    THEN 文案在 config 片段之后追加 ``Alternatively, switch to a model that declares
    vision (e.g. '<vision model>' in provider 'probe')``——扫描向后兼容字符串声明。
    """
    probe.register(
        TEXT_MODEL,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "pic.png"})]),
        Turn.of(text="rejected"),
    )
    session = await probe.session(model=TEXT_MODEL, tools=["ReadImage"])
    await session.chat("look at this image")

    text = _error(session, _only_call_id(session))
    expected = _no_vision_lines(TEXT_MODEL) + [
        "Alternatively, switch to a model that declares vision "
        f"(e.g. '{VISION_MODEL}' in provider 'probe')."
    ]
    assert text == "\n".join(expected), text


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_image_failure_modes_are_self_correcting(probe: Probe) -> None:
    """六个失败面：缺文件 / 目录 / 空文件 / 非图片 / 头部损坏 / CgBI 变体 / 权限被拒。

    WHEN vision 会话对七种坏输入各调一次 ReadImage
    THEN 每条回执都给出"下一步怎么做"：缺文件与目录用 reason_of 的原因串、空文件报
    ``empty file (0 bytes)``、非图片附 ``sips`` 转换命令与支持格式清单、头部损坏报
    ``truncated or corrupt`` 且点名格式、CgBI 变体**不**被误报成损坏（准确归因）、
    权限被拒报 ``Permission denied``。
    """
    probe.register(
        VISION_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("ReadImage", {"path": "nope.png"}, id="i_missing"),
                ToolCall("ReadImage", {"path": "adir"}, id="i_dir"),
                ToolCall("ReadImage", {"path": "empty.png"}, id="i_empty"),
                ToolCall("ReadImage", {"path": "text.txt"}, id="i_not_image"),
                ToolCall("ReadImage", {"path": "corrupt.png"}, id="i_corrupt"),
                ToolCall("ReadImage", {"path": "cgbi.png"}, id="i_cgbi"),
                ToolCall("ReadImage", {"path": "locked.png"}, id="i_locked"),
            ]
        ),
        Turn.of(text="all failed"),
    )

    (probe.workspace / "adir").mkdir()
    (probe.workspace / "empty.png").write_bytes(b"")
    (probe.workspace / "text.txt").write_text(
        "plain text, not an image\n", encoding="utf-8"
    )
    (probe.workspace / "corrupt.png").write_bytes(CORRUPT_PNG)
    (probe.workspace / "cgbi.png").write_bytes(CGBI_PNG)
    locked = probe.workspace / "locked.png"
    locked.write_bytes(PNG_SIG + b"\x00" * 8)
    locked.chmod(0o000)

    session = await probe.session(model=VISION_MODEL, tools=["ReadImage"])
    await session.chat("try to read images")

    root = str(probe.workspace)
    assert _error(session, "i_missing") == f"ReadImage: {root}/nope.png: No such file"
    assert _error(session, "i_dir") == f"ReadImage: {root}/adir: Is a directory"
    assert _error(session, "i_empty") == (
        f"ReadImage: {root}/empty.png: empty file (0 bytes)"
    )
    assert _error(session, "i_not_image") == (
        f"ReadImage: {root}/text.txt: not a supported image ({SUPPORTED} expected; "
        "detected from file content, not from the extension). "
        f"Convert it first, e.g.: sips -s format png {root}/text.txt "
        f"--out {root}/text.txt.png"
    )
    assert _error(session, "i_corrupt") == (
        f"ReadImage: {root}/corrupt.png: image header is truncated or corrupt "
        "(cannot parse png dimensions)"
    )
    assert _error(session, "i_cgbi") == (
        f"ReadImage: {root}/cgbi.png: Apple CgBI PNG variant — dimensions cannot be "
        "read by this tool (non-standard layout: the CgBI chunk precedes IHDR). "
        f"Convert it first, e.g.: sips -s format png {root}/cgbi.png "
        f"--out {root}/cgbi.png.png"
    )
    assert _error(session, "i_locked") == (
        f"ReadImage: {root}/locked.png: Permission denied"
    )
    session.watch.assert_never("error")
    locked.chmod(0o600)


def _only_call_id(session: Session) -> str:
    """单调用轮次里那唯一的 tool_call_id（剧本里只发了一个）。"""
    calls = session.watch.events(type="tool_call")
    assert len(calls) == 1, [event.data for event in calls]
    return str(calls[0].data["tool_call_id"])
