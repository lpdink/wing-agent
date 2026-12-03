"""ReadImage 的失败面与能力门禁文案（真网关 + 假 Provider，公开协议取证）。

被守的语义：

- **失败一律 ``ToolError``**（``tool_success=false`` + 面向"下一步怎么做"的文案），
  不是异常逃逸、不是空结果：文件不存在 / 权限不足 / 是目录 / 空文件 / 非支持格式 /
  头部截断 / CgBI 变体 / 入库失败；
- **归因必须准确**：CgBI 变体不能说成"损坏"，非图片不能说成"尺寸不可解析"——
  三种失败对应三种不同的下一步动作（换路径 / 换文件 / 转换格式）；
- **入库失败不给假成功信封**：媒体字节写不进会话目录时工具必须失败（引用无法兑现）；
- **门禁文案的三种形态**：单 provider 且同 provider 内有 vision 兄弟模型 → 给出
  "换模型"建议；同 provider 无兄弟 → 只给开启方法；同名模型被多个 provider 声明 →
  不指认归属（中性占位 + Note 说明），避免把模型引向错误的配置位置。

断言只锚定两个取证面：**事件时间线**（``tool_call_result`` 的 success / 文案 /
``tool_media``）与**文件系统**（响应之后会话媒体目录的状态）。
"""

from __future__ import annotations

import os
from pathlib import Path
from typing import Any

import pytest

from _probe_media_images import (
    cgbi_png,
    media_dir,
    object_names,
    png,
    png_short_header,
    write_workspace_file,
)
from wing_probe import Probe, ToolCall, Turn

# ── 模型与配置 ────────────────────────────────────────────────────

VISION_MODEL = "probe/read-image-errors-vision"
TEXT_MODEL = "probe/read-image-errors-text"
SIBLING_MODEL = "probe/read-image-errors-sibling"

VISION_SPEC: dict[str, Any] = {
    "name": VISION_MODEL,
    "display_name": "Errors Vision",
    "description": "declares vision capability",
    "capabilities": {"vision": True},
}
TEXT_SPEC: dict[str, Any] = {
    "name": TEXT_MODEL,
    "display_name": "Errors Text",
    "capabilities": {"vision": False},
}
SIBLING_SPEC: dict[str, Any] = {
    "name": SIBLING_MODEL,
    "display_name": "Errors Sibling",
    "capabilities": {"vision": True},
}

#: 中性 provider 占位（`read_image._UNKNOWN_PROVIDER`）——带尖括号，不是合法 provider 名。
UNKNOWN_PROVIDER = "<your-provider>"


########## 取证助手


def read_image_results(session: Any, probe: Probe) -> dict[str, Any]:
    """一次 turn 里每个 ReadImage 调用的结果，按工具入参 ``path`` 索引。"""
    events = session.watch.events("tool_call_result", where={"tool_name": "ReadImage"})
    calls = session.watch.events("tool_call", where={"tool_name": "ReadImage"})
    by_call_id = {
        event.data["tool_call_id"]: str(event.data["tool_args"]["path"])
        for event in calls
    }
    return {
        by_call_id[event.data["tool_call_id"]]: event
        for event in events
        if event.data["tool_call_id"] in by_call_id
    }


def failure_message(event: Any) -> str:
    assert event.data["tool_success"] is False, event.data
    assert event.data["tool_media"] == [], event.data
    return str(event.data["tool_result"])


def expected_path(probe: Probe, name: str) -> str:
    """工具信封里的解析后路径（相对路径按会话 workspace 解析）。"""
    return str(Path(probe.workspace) / name)


########## 场景 1：文件系统层面的四种失败


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_missing_directory_and_empty_targets_are_reported(probe: Probe) -> None:
    """不存在 / 是目录 / 空文件：三条原因串各自可辨，且零媒体写入。

    覆盖点：``os.stat`` 失败（``reason_of`` 的 ``No such file``）、stat 成功后
    的目录判定、零字节判定——三者都在**读字节之前**，所以媒体目录不出现。
    """
    (probe.workspace / "a-directory").mkdir()
    write_workspace_file(probe, "empty.png", b"")

    cases = [
        ("missing.png", "No such file"),
        ("a-directory", "Is a directory"),
        ("empty.png", "empty file (0 bytes)"),
    ]
    probe.register(
        VISION_MODEL,
        Turn.of(
            tool_calls=[ToolCall("ReadImage", {"path": name}) for name, _ in cases]
        ),
        Turn.of(text="all failed"),
    )
    session = await probe.session(model=VISION_MODEL, tools=["ReadImage"])
    result = await session.chat("try three bad targets")
    assert result.data["subtype"] == "success", result.data

    results = read_image_results(session, probe)
    assert len(results) == len(cases), results
    for name, reason in cases:
        event = results[name]
        message = failure_message(event)
        assert message == f"ReadImage: {expected_path(probe, name)}: {reason}", message

    assert not media_dir(probe, session.session_id).exists(), (
        "读失败路径在会话媒体目录里留下了痕迹"
    )


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_unreadable_file_reports_permission_denied(probe: Probe) -> None:
    """无读权限的合法图片：stat 通得过、``open`` 失败 → ``Permission denied``。

    覆盖点：stat 与 open 是两段独立的 OSError 处理（stat 成功不代表能读）；
    open 失败同样在解析 / 入库之前，媒体目录不出现。
    """
    if not hasattr(os, "geteuid") or os.geteuid() == 0:
        pytest.skip("root / 无权限位的平台：本场景靠去掉文件的读权限注入 open 失败")

    path = write_workspace_file(probe, "locked.png", png(2, 2, tint=0x51))
    path.chmod(0o000)
    probe.register(
        VISION_MODEL,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "locked.png"})]),
        Turn.of(text="denied"),
    )
    session = await probe.session(model=VISION_MODEL, tools=["ReadImage"])
    try:
        result = await session.chat("read the locked file")
        assert result.data["subtype"] == "success", result.data
        message = failure_message(read_image_results(session, probe)["locked.png"])
        assert message == (
            f"ReadImage: {expected_path(probe, 'locked.png')}: Permission denied"
        ), message
        assert not media_dir(probe, session.session_id).exists()
    finally:
        path.chmod(0o600)


########## 场景 2：内容层面的三种失败（归因各不相同）


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_content_failures_are_attributed_separately(probe: Probe) -> None:
    """非图片 / 头部截断 / CgBI 变体：三句文案互不相同，各自指向正确的下一步。

    覆盖点：``sniff_image_mime`` 返回 None 的分支（"不是受支持的图片"）、
    ``image_dimensions`` 返回 None 之后的**两条分流**（CgBI 与非 CgBI）——
    CgBI 是合法可显示的 Apple 变体，报"损坏"会误导模型去换文件。
    """
    write_workspace_file(probe, "notes.png", b"just some text, not an image")
    write_workspace_file(probe, "truncated.png", png_short_header())
    write_workspace_file(probe, "apple.png", cgbi_png())

    probe.register(
        VISION_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("ReadImage", {"path": name})
                for name in ("notes.png", "truncated.png", "apple.png")
            ]
        ),
        Turn.of(text="three attributions"),
    )
    session = await probe.session(model=VISION_MODEL, tools=["ReadImage"])
    result = await session.chat("read three broken images")
    assert result.data["subtype"] == "success", result.data

    results = read_image_results(session, probe)
    unsupported = failure_message(results["notes.png"])
    assert "not a supported image (gif/jpeg/png/webp expected; detected from file " in (
        unsupported
    ), unsupported
    assert "sips -s format png" in unsupported, unsupported

    truncated = failure_message(results["truncated.png"])
    assert "image header is truncated or corrupt" in truncated, truncated
    assert "cannot parse png dimensions" in truncated, truncated

    cgbi = failure_message(results["apple.png"])
    assert "Apple CgBI PNG variant" in cgbi, cgbi
    assert "the CgBI chunk precedes IHDR" in cgbi, cgbi
    assert "corrupt" not in cgbi, cgbi
    # 三句文案互不相同（归因分流真的生效，而不是同一句模板）。
    assert len({unsupported, truncated, cgbi}) == 3

    assert not media_dir(probe, session.session_id).exists(), (
        "内容失败路径在会话媒体目录里留下了痕迹"
    )


########## 场景 3：入库失败不给假成功信封


@pytest.mark.probe_env(models=[VISION_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_persist_failure_fails_the_tool_and_recovers(probe: Probe) -> None:
    """媒体目录被占成普通文件 → 入库失败 → ToolError；清掉后同一图照常入库。

    覆盖点：``media.write`` 抛 OSError 的分支（引用无法兑现时明确失败，而不是
    返回一个"看起来成功"的信封——后续请求只会看到占位文本）。
    """
    first = png(2, 2, tint=0x61)
    second = png(3, 2, tint=0x62)
    write_workspace_file(probe, "first.png", first)
    write_workspace_file(probe, "second.png", second)

    probe.register(
        VISION_MODEL,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "first.png"})]),
        Turn.of(text="first ok"),
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "second.png"})]),
        Turn.of(text="second failed"),
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "second.png"})]),
        Turn.of(text="second ok"),
    )
    session = await probe.session(model=VISION_MODEL, tools=["ReadImage"])
    await session.chat("read the first image")
    first_ref = session.watch.events(
        "tool_call_result", where={"tool_name": "ReadImage"}
    )[0].data["tool_media"][0]
    assert object_names(probe, session.session_id) == [first_ref["id"]], (
        "第一张图应当入库"
    )

    # 把媒体目录换成普通文件：写入路径上的 mkdir 报 ENOTDIR（与权限无关，跨平台确定）。
    media = media_dir(probe, session.session_id)
    backup = probe.env.session_dir(session.session_id) / "media-backup"
    media.rename(backup)
    media.write_bytes(b"not a directory")
    try:
        await session.chat("read the second image")
        message = failure_message(read_image_results(session, probe)["second.png"])
        assert "failed to persist image bytes" in message, message
        assert "Not a directory" in message, message
    finally:
        media.unlink()
        backup.rename(media)

    # 存储恢复后同一份字节照常入库（会话没被弄坏）。
    await session.chat("read it again")
    last = session.watch.events("tool_call_result", where={"tool_name": "ReadImage"})[
        -1
    ]
    assert last.data["tool_success"] is True, last.data
    second_ref = last.data["tool_media"][0]
    assert second_ref["bytes"] == len(second), second_ref
    assert object_names(probe, session.session_id) == sorted(
        [first_ref["id"], second_ref["id"]]
    ), "失败的那次不该留下对象，成功的那次必须落一个"
    session.watch.assert_never("error")


########## 场景 4：门禁文案的三种形态


@pytest.mark.probe_env(models=[TEXT_SPEC, SIBLING_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_no_vision_message_suggests_a_sibling_vision_model(
    probe: Probe,
) -> None:
    """单 provider 内有 vision 兄弟模型：文案点名它，且 provider 名是真的。

    覆盖点：``_vision_sibling`` 的遍历（跳过字符串形态的声明项 + 命中第一个
    vision 兄弟）与建议行本身。
    """
    write_workspace_file(probe, "pic.png", png(2, 2, tint=0x71))
    probe.register(
        TEXT_MODEL,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "pic.png"})]),
        Turn.of(text="text only"),
    )
    session = await probe.session(model=TEXT_MODEL, tools=["ReadImage"])
    result = await session.chat("look at pic.png")
    assert result.data["subtype"] == "success", result.data

    message = failure_message(read_image_results(session, probe)["pic.png"])
    assert f"model '{TEXT_MODEL}' does not declare vision capability" in message
    assert "No file was read." in message, message
    assert "capabilities: {vision: true}" in message, message
    assert (
        f"Alternatively, switch to a model that declares vision (e.g. "
        f"'{SIBLING_MODEL}' in provider 'probe')."
    ) in message, message
    assert UNKNOWN_PROVIDER not in message, message
    assert not media_dir(probe, session.session_id).exists()


@pytest.mark.probe_env(
    models=[{"id": "errors-p1", "name": TEXT_MODEL, "capabilities": {"vision": False}}],
    extra_providers=[
        {"name": "probe2", "models": [{"id": "errors-p2", "name": TEXT_MODEL}]}
    ],
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_no_vision_message_refuses_to_guess_a_provider(probe: Probe) -> None:
    """同名调用名被两个 provider 声明：不指认归属，用中性占位 + Note 说明。

    覆盖点：``_matching_providers`` 的"多个 provider 声明了该模型"分支——点名
    一个错的配置位置会把模型引向无效操作，所以宁可不给位置。
    """
    write_workspace_file(probe, "pic.png", png(2, 2, tint=0x72))
    probe.register(
        TEXT_MODEL,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "pic.png"})]),
        Turn.of(text="text only"),
    )
    session = await probe.session(model="errors-p1", tools=["ReadImage"])
    result = await session.chat("look at pic.png")
    assert result.data["subtype"] == "success", result.data

    message = failure_message(read_image_results(session, probe)["pic.png"])
    assert f"    - name: {UNKNOWN_PROVIDER}" in message, message
    assert (
        f"Note: '{TEXT_MODEL}' is declared by several providers — "
        f"{UNKNOWN_PROVIDER} above stands for the provider this session actually uses."
    ) in message, message
    assert "Alternatively, switch to a model that declares vision" not in message, (
        "归属不确定时不该给「换模型」建议"
    )


@pytest.mark.probe_env(models=[TEXT_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_no_vision_message_without_a_sibling_only_shows_the_config_edit(
    probe: Probe,
) -> None:
    """provider 内没有 vision 兄弟模型：只给开启方法，不编造"换哪个模型"。

    覆盖点：``_vision_sibling`` 找不到候选时的分支（建议行整条不发射）——同
    provider 的另一条声明也不带 vision 时，"换模型"是个空建议。
    """
    write_workspace_file(probe, "pic.png", png(2, 2, tint=0x73))
    probe.register(
        TEXT_MODEL,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "pic.png"})]),
        Turn.of(text="text only"),
    )
    session = await probe.session(model=TEXT_MODEL, tools=["ReadImage"])
    result = await session.chat("look at pic.png")
    assert result.data["subtype"] == "success", result.data

    message = failure_message(read_image_results(session, probe)["pic.png"])
    assert f"model '{TEXT_MODEL}' does not declare vision capability" in message
    assert "capabilities: {vision: true}" in message, message
    assert "Alternatively, switch to a model that declares vision" not in message, (
        message
    )
    assert UNKNOWN_PROVIDER not in message, message
