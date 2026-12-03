"""会话端点的「输入问题」错误面：不存在 → 404，非法输入 → 400，绝不 500。

被守的语义（gateway/routes/session.py + session/manager.py + session/tags.py +
session/override.py）：

- **幽灵会话**在每个按 id 寻址的端点上是同一种 404（``session not found`` 或端点
  自己的固定文案），且**零副作用**：不建目录、不落 metadata、不进列表；
- **非法输入**是 400 而不是 500：孤立代理字符（合法 JSON / 非法 UTF-8）、超长标签、
  标签扩张超上限、不存在的后端名 / 模板名、workspace 指向文件、未知 rewind 目标；
- **订阅面**的两种拒绝：``X-Client-Id`` 指向没人认领的连接 → 400；列表订阅令牌不符
  → 403，而「连接在、但从不参与列表订阅」（工具宿主）→ 400 —— 三者都不泄漏列表数据；
- **create-or-adopt** 收养既有会话时忽略 ``parent_session_id``（血缘写一次），
  目录已存在时沿用磁盘目录名。
"""

from __future__ import annotations

import json
from typing import Any

import pytest

from wing_probe import DriverHttpError, Probe, Turn, ws_url
from wing_probe.toolhost import ToolHost

MODEL = "probe/error-surface"

pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]

GHOST = "ghost-session-id"

#: 令牌形状合法（32 位十六进制）但值不符——协议层先过形状，值由服务端比对。
WRONG_TOKEN = "0" * 32

#: 逐字字节体必须自带 JSON 内容类型（否则 FastAPI 按表单解析 → 422）。
JSON_HEADERS = {"content-type": "application/json"}


async def _post(probe: Probe, path: str, body: dict, **kwargs: Any) -> dict:
    return await probe.driver_required.http.request("POST", path, body=body, **kwargs)


async def _rejected(
    probe: Probe, path: str, body: dict, *, status: int, **kwargs: Any
) -> dict:
    """POST 一次并以给定状态码失败，返回响应体（dict）。"""
    with pytest.raises(DriverHttpError) as excinfo:
        await _post(probe, path, body, **kwargs)
    failure = excinfo.value
    assert failure.status == status, failure
    payload = failure.call.response
    assert isinstance(payload, dict), payload
    return payload


@pytest.mark.timeout(120)
async def test_ghost_session_is_the_same_404_everywhere(probe: Probe) -> None:
    """按 id 寻址的端点对幽灵会话一律 404，且不留任何痕迹。"""
    probe.register(MODEL, Turn.of(text="still alive"))
    session = await probe.session(model=MODEL)
    driver = probe.driver_required
    # 对照面：同一个网关对真 id 照常可用。
    assert (await session.info())["status"] == "idle"

    endpoints = (
        ("/api/session/resume", {"session_id": GHOST}, "session not found"),
        (
            "/api/session/fork",
            {"source_session_id": GHOST, "target_uuid": "any-uuid"},
            "session or uuid not found",
        ),
        ("/api/session/subscribe", {"session_id": GHOST}, "session not found"),
        ("/api/session/interrupt", {"session_id": GHOST}, "session not found"),
        ("/api/session/rewind", {"session_id": GHOST, "target_uuid": "current"}, None),
        ("/api/session/release", {"session_id": GHOST}, "session not found"),
        ("/api/session/compact", {"session_id": GHOST}, "session not found"),
        ("/api/session/tag", {"session_id": GHOST}, None),
        ("/api/session/update", {"session_id": GHOST, "title": "x"}, None),
        ("/api/session/archive", {"session_id": GHOST, "archived": True}, None),
        # 归档方向的「不存在」与恢复方向同价（同一个 LookupError 分支）。
        ("/api/session/archive", {"session_id": GHOST, "archived": False}, None),
        ("/api/session/send", {"session_id": GHOST, "content": "hi"}, None),
    )
    for path, body, detail in endpoints:
        payload = await _rejected(
            probe,
            path,
            body,
            status=404,
            headers={"x-client-id": driver.client_id},
        )
        assert payload["detail"], (path, payload)
        if detail is not None:
            assert payload["detail"] == detail, (path, payload)

    # 订阅面：X-Client-Id 指向没人认领的连接 → 400（与"会话不存在"分开报）。
    payload = await _rejected(
        probe,
        "/api/session/subscribe",
        {"session_id": GHOST},
        status=400,
        headers={"x-client-id": "ghost-client"},
    )
    assert payload["detail"] == "client not connected"

    # 零副作用：幽灵 id 不建目录，也不进列表。
    assert not (probe.env.sessions_path / GHOST).exists()
    assert GHOST not in {
        row["id"] for row in (await driver.http.list_sessions())["sessions"]
    }

    # 兜底：这一串失败没有把网关搞坏——真会话仍能跑完一轮。
    assert (await session.chat("after the storm")).data["result"] == "still alive"


@pytest.mark.timeout(120)
async def test_session_list_subscription_authz_surface(probe: Probe) -> None:
    """列表订阅：幽灵连接 400、错令牌 403、正确握手 200（三者都无数据泄漏）。"""
    payload = await _rejected(
        probe,
        "/api/session/list/subscribe",
        {"generation": 1, "token": WRONG_TOKEN},
        status=400,
        headers={"x-client-id": "ghost-client"},
    )
    assert payload["detail"] == "client not connected"

    # driver 的 WS 已注册进列表订阅表（真 token 未外露，故另开一条连接拿它）。
    from websockets.asyncio.client import connect as ws_connect

    async with ws_connect(ws_url(probe.env.gateway_url), proxy=None) as ws:
        hello = json.loads(await ws.recv())
        assert hello["session_list_watch"] == 1, hello
        headers = {"x-client-id": hello["client_id"]}

        payload = await _rejected(
            probe,
            "/api/session/list/subscribe",
            {"generation": 1, "token": WRONG_TOKEN},
            status=403,
            headers=headers,
        )
        assert payload["detail"] == "invalid session list subscription token"

        snapshot = await _post(
            probe,
            "/api/session/list/subscribe",
            {"generation": 1, "token": hello["session_list_token"]},
            headers=headers,
        )
        assert snapshot["generation"] == 1 and snapshot["seq"] == 0, snapshot
        assert isinstance(snapshot["sessions"], list), snapshot


@pytest.mark.timeout(120)
@pytest.mark.probe_env(
    auth={
        "enabled": True,
        "keys": [{"key": "admin-key"}, {"key": "tool-key", "role": "tool_runtime"}],
    },
    api_key="admin-key",
)
async def test_tool_host_can_not_watch_the_session_list(probe: Probe) -> None:
    """工具宿主连接在 ``server.clients`` 里，但不是列表订阅者 → 400（不是 403）。"""
    host = ToolHost(
        "list-watch-probe",
        probe.env.gateway_url,
        api_key="tool-key",
        started_at=probe.env.started_at,
    )
    host.add_tool("Noop", lambda **_: "ok")
    await host.start()
    try:
        payload = await _rejected(
            probe,
            "/api/session/list/subscribe",
            {"generation": 1, "token": WRONG_TOKEN},
            status=400,
            headers={"x-client-id": host.client_id},
        )
        assert payload["detail"] == "client is not connected for session list events"
    finally:
        await host.close()


@pytest.mark.timeout(120)
async def test_invalid_inputs_are_400_not_500(probe: Probe) -> None:
    """非法输入一律 400：可编码性 / 长度 / 上限 / 后端名 / 模板名 / 路径形态。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    await session.chat("seed")
    driver = probe.driver_required

    # ① workspace 指向一个文件（不是目录）：目录语义的显式拒绝，不是 500。
    a_file = probe.workspace / "not-a-dir.txt"
    a_file.write_text("x", encoding="utf-8")
    payload = await _rejected(
        probe,
        "/api/session/update",
        {"session_id": session.session_id, "workspace": str(a_file)},
        status=400,
    )
    assert payload["detail"] == f"workspace path is not a directory: {a_file.resolve()}"

    # ② rewind 指向链上不存在的 uuid。
    payload = await _rejected(
        probe,
        "/api/session/rewind",
        {"session_id": session.session_id, "target_uuid": "no-such-uuid"},
        status=400,
    )
    assert payload["detail"] == "uuid no-such-uuid not found"

    # ③ 创建期覆盖里的 model_id 未命中 id 空间。
    payload = await _rejected(
        probe,
        "/api/session/create",
        {"agent": {"model_id": "no-such-model-id"}},
        status=400,
    )
    assert "no-such-model-id" in payload["detail"]

    # ④ 存储后端名 / 模板名都不存在：两条不同来源的 ValueError → 400。
    payload = await _rejected(
        probe, "/api/session/create", {"backend": "no-such-backend"}, status=400
    )
    assert payload["detail"].startswith("Unknown storage backend 'no-such-backend'")
    payload = await _rejected(
        probe, "/api/session/create", {"template_name": "no-such-template"}, status=400
    )
    assert "no-such-template" in payload["detail"]
    assert "default" in payload["detail"], payload  # 可用模板清单（all_names）

    # ⑤ 标签：超长、扩张超上限。
    payload = await _rejected(
        probe,
        "/api/session/tag",
        {"session_id": session.session_id, "add": ["t" * 200]},
        status=400,
    )
    assert "too long" in payload["detail"], payload
    payload = await _rejected(
        probe,
        "/api/session/tag",
        {"session_id": session.session_id, "add": [f"tag-{i}" for i in range(80)]},
        status=400,
    )
    assert "too many tags" in payload["detail"], payload
    # 拒绝是原子的：一条都没落盘。
    metadata = session.history.metadata()
    assert metadata is not None
    assert metadata.get("tags") in (None, [], {})

    # ⑥ 非法 UTF-8（孤立代理字符）在三处闸门上都回 400：
    #    JSON 本身合法（\ud800 是合法转义），落盘 / 入请求体才会炸。
    surrogate = "\ud800"
    raw = json.dumps(
        {"session_id": session.session_id, "add": [surrogate]}, ensure_ascii=True
    ).encode("utf-8")
    with pytest.raises(DriverHttpError) as excinfo:
        await driver.http.request(
            "POST", "/api/session/tag", content=raw, headers=JSON_HEADERS
        )
    assert excinfo.value.status == 400, excinfo.value
    assert "must be UTF-8 encodable" in excinfo.value.call.response["detail"]

    for agent, offending in (
        ({"system_prompt": surrogate}, "system_prompt"),
        ({"tools": [surrogate]}, "tools[0]"),
    ):
        raw = json.dumps({"agent": agent}, ensure_ascii=True).encode("utf-8")
        with pytest.raises(DriverHttpError) as excinfo:
            await driver.http.request(
                "POST", "/api/session/create", content=raw, headers=JSON_HEADERS
            )
        failure = excinfo.value
        assert failure.status == 400, failure
        assert offending in failure.call.response["detail"], failure.call.response

    # ⑦ resume 的参数覆盖里 model_id 未命中 → 400（resume 的 ValueError 分支）。
    payload = await _rejected(
        probe,
        "/api/session/resume",
        {"session_id": session.session_id, "agent": {"model_id": "nope-model"}},
        status=400,
    )
    assert "nope-model" in payload["detail"]
    # 会话仍可用（失败发生在应用覆盖之前）。
    assert (await session.info())["status"] == "idle"


@pytest.mark.timeout(120)
async def test_create_or_adopt_keeps_the_first_lineage(probe: Probe) -> None:
    """create-or-adopt 收养既有会话时**忽略** parent_session_id（血缘写一次）。"""
    probe.register(MODEL, Turn.of(text="reply"))
    first = await probe.session(model=MODEL)
    await first.chat("seed")

    adopted = await _post(
        probe,
        "/api/session/create",
        {
            "session_id": first.session_id,
            "parent_session_id": "some-other-session",
        },
    )
    assert adopted["session_id"] == first.session_id, adopted
    assert adopted["parent_session_id"] is None, adopted
    # 收养不写盘、不改链：还是同一个会话（同一份历史，链上没有新记录）。
    metadata = first.history.metadata()
    assert metadata is not None
    assert metadata.get("parent_session_id") is None
    assert len(first.history.messages()) == 2, first.history.describe()


@pytest.mark.timeout(120)
async def test_claiming_an_id_whose_directory_already_exists(probe: Probe) -> None:
    """目录已存在（别名 / 残留）时认领沿用磁盘目录名，不另建一份。"""
    seeded = "seeded-empty-dir"
    (probe.env.sessions_path / seeded).mkdir(parents=True)

    created = await _post(probe, "/api/session/create", {"session_id": seeded})
    assert created["session_id"] == seeded, created
    assert created["backend"] == "file"
    # 空目录 =「会话正在被创建」的正常前奏：它还不是会话，但只能用这个名字。
    listing = await probe.driver_required.http.list_sessions()
    assert seeded not in {row["id"] for row in listing["sessions"]}
    assert (probe.env.sessions_path / seeded).is_dir()
