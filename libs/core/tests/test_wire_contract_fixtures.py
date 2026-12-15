"""跨语言 wire 契约 fixture：真实 Python 序列化生成 + freshness / 值形态门禁。

事故背景：#343 起会话列表 ``created_at`` 首次填非 null 值（naive 本地 ISO 串），
Rust 镜像声明 ``DateTime<Utc>``（要求时区偏移）→ 整个列表响应解码失败。所有既有
测试层恰好都绕开新值形态（手写 fixture 全 null / 带偏移）。本文件是根因防线：

- fixture **只能**来自真实协议序列化产物——生成直接走生产代码路径：
  HTTP 列表 / 订阅快照 = ``TestClient`` 打**真路由**（``/api/session/list`` 与
  ``/api/session/list/subscribe``，真实 ``response_model`` 渲染链；只把数据源
  ``runtime.list_sessions`` 换成固定两行替身）；changed / reset 帧 = 真实
  ``SessionListWatch`` 的编码路径（``_send_changes`` / ``_reset_subscription``，
  捕获式假 WS）；事件帧 = ``json.dumps(wire_dump(event))``（``gateway/server.py``
  同款表达式，``wire_dump`` 是生产函数）；ask questions = ``AskQuestion.to_wire``
  （与 bash / ask_user 两个产出方共用同一实现）。路由级渲染参数（``response_model_
  exclude_*`` / ``by_alias``）或序列化表达式漂移会直接改变生成产物 → freshness 红。
- freshness 门禁：committed fixture 逐字节 == 当前序列化产物。Python 协议形状漂移
  （改字段 / 改时间口径）立刻红，而不是等 Rust 客户端在生产里解码失败。
- 值形态纪律：关键可空字段必须有**非 null 样本**（恒 null 会掩盖类型分歧），
  时间串必须是 naive 本地 ISO（仓库 wire 口径，见 ``_session_epoch`` /
  ``TagMeta.added_at``）；同时保留 legacy null 行，反映真实值分布。

边界：列表帧只钉**编码路径**（``_send_changes`` / ``_reset_subscription`` 的序列化）；
``_flush`` 的分批 / ``sub.visible`` 过滤 / archive 脏标记消费等**合并语义**由
``test_gateway_session_list.py`` 覆盖，不在本门禁内。

四份产物：``session_list_wire.json``（HTTP 会话列表 + 订阅快照）、
``aside_response_wire.json``（``POST /api/session/aside`` 的 200 响应体，**每个字段都
是非默认值**——那个镜像除 ``request_id`` 外全带 ``#[serde(default)]``，全默认样本挡不住
"Python 改名 → Rust 静默回默认"）、``session_find_wire.json``（``GET
/api/session/find`` 的 200 响应体，同样**每个字段都是非默认值**，并钉住 ``snippet``
的中文 UTF-8 round-trip）、``wire_events.jsonl``（WS 事件帧，含旁路四型）。

消费方：``crates/wing-api-client/tests/wire_contract.rs``（HTTP 列表面 + 旁路响应 +
内容检索响应）与 ``crates/wing/tests/wire_contract.rs``（WS 事件面，TUI 真实解码路径）。
重新生成：``uv run python libs/core/tests/test_wire_contract_fixtures.py``。

确定性：时间 / uuid / request_id 全用固定字面量；宿主时区钉 UTC——
``session_sort_time`` 对 naive 串按宿主本地时区折算 epoch，不钉则跨机器字节漂移。
值全 ASCII，规避 ensure_ascii 差异。事件 fixture 用 jsonl（一帧一行原始 wire JSON），
重新生成的 diff 一眼可读。
"""

from __future__ import annotations

import json
import os
import time
from collections.abc import Generator, Iterator
from contextlib import contextmanager
from datetime import datetime
from types import SimpleNamespace
from typing import cast

import pytest
from _support import REPO_ROOT
from fastapi import FastAPI
from fastapi.testclient import TestClient
from starlette.websockets import WebSocket
from wing.event import (
    ASIDE_DELTA_REASONING,
    ASIDE_DELTA_TEXT,
    AskEvent,
    AskOption,
    AskQuestion,
    AsideDeltaEvent,
    AsideDoneEvent,
    AsideFailedEvent,
    AsideStartedEvent,
    ErrorEvent,
    NoticeEvent,
    SessionInfo,
    SessionStateChangedEvent,
    TextEvent,
    TurnResultEvent,
    wire_dump,
)
from wing.gateway.protocol.session import AsideResponse, AsideUsage
from wing.gateway.routes.session import router as session_router
from wing.gateway.session_list import SessionListWatch, _list_row
from wing.store.models import TagMeta

# 固定时间锚点：naive 本地（无偏移），微秒非零——生产 datetime.now() 的真实形态。
_CREATED = datetime(2026, 1, 2, 3, 4, 5, 123456)
_CREATED_ISO = "2026-01-02T03:04:05.123456"
_INTERACTED_ISO = "2026-01-02T04:05:06.789012"
_TAGGED_ISO = "2026-01-02T04:00:00.000001"
_SESSION = "20260102-030405-a1b2c3d4"
_LEGACY_SESSION = "20251231-235959-ffffffff"
_REQUEST = "req-contract-0001"
_ASIDE_REQUEST = "req-contract-aside-1"
_CLIENT = "contract-client"

API_FIXTURE = REPO_ROOT / "crates/wing-api-client/tests/fixtures/session_list_wire.json"
ASIDE_FIXTURE = (
    REPO_ROOT / "crates/wing-api-client/tests/fixtures/aside_response_wire.json"
)
FIND_FIXTURE = (
    REPO_ROOT / "crates/wing-api-client/tests/fixtures/session_find_wire.json"
)
EVENTS_FIXTURE = REPO_ROOT / "crates/wing/tests/fixtures/wire_events.jsonl"


@contextmanager
def _utc_wire_clock() -> Generator[None]:
    """钉宿主时区为 UTC：sort_time 按本地时区折算，fixture 必须跨机器字节确定。"""
    previous = os.environ.get("TZ")
    os.environ["TZ"] = "UTC"
    time.tzset()
    try:
        yield
    finally:
        if previous is None:
            os.environ.pop("TZ", None)
        else:
            os.environ["TZ"] = previous
        time.tzset()


@pytest.fixture(autouse=True)
def _pinned_clock() -> Iterator[None]:
    with _utc_wire_clock():
        yield


def _active_info() -> SessionInfo:
    """全字段非 null 的活跃行（#343 后的主流形态）。"""
    return SessionInfo(
        id=_SESSION,
        name="contract-active",
        created_at=_CREATED,
        template_name="default",
        workspace="/tmp/contract-ws",
        parent_session_id="20260101-000000-00000000",
        last_interaction=_INTERACTED_ISO,
        last_turn_end=_INTERACTED_ISO,
        last_turn_subtype="success",
        status="idle",
        tags=["pin"],
        tag_meta={"pin": TagMeta(added_at=_TAGGED_ISO)},
        model_id="qmodel_latest",
        model_name="qwen4-max",
        provider_name="qoder",
        model_display_name="Qwen4-Max",
    )


def _legacy_info() -> SessionInfo:
    """legacy 冷会话：无 creation 记录 → created_at 为 None（真实分布的另一半）。"""
    return SessionInfo(id=_LEGACY_SESSION, name="legacy-no-creation")


def _make_watch() -> tuple[SessionListWatch, WebSocket, str, list[tuple[str, str]]]:
    """真实 SessionListWatch + 捕获式 send：列表帧走生产编码路径，不手抄表达式。"""
    sent: list[tuple[str, str]] = []

    def send(ws: WebSocket, type_: str, payload: str) -> bool:
        sent.append((type_, payload))
        return True

    watch = SessionListWatch(read_row=lambda session_id: None, send=send)
    ws = cast("WebSocket", object())
    token = watch.attach(ws)
    return watch, ws, token, sent


def _route_client(watch: SessionListWatch, ws: WebSocket) -> TestClient:
    """把真实 session 路由挂到最小 app，只替身数据源——真路由的 response_model
    渲染链因此被行使（路由级 exclude_* / by_alias 漂移会改 body），且无全量
    GatewayServer 的副作用（不建 runtime / 不起后台 / 不改日志）。"""
    rows = [_active_info(), _legacy_info()]
    server = SimpleNamespace(
        runtime=SimpleNamespace(list_sessions=lambda **kwargs: rows),
        clients={_CLIENT: ws},
        session_list=watch,
    )
    app = FastAPI()
    app.state.server = server
    app.include_router(session_router)
    return TestClient(app)


def session_list_payloads() -> dict[str, str]:
    """HTTP 面：TestClient 打真路由（list + subscribe），数据源替身返回固定两行。"""
    watch, ws, token, _ = _make_watch()
    client = _route_client(watch, ws)
    listed = client.get("/api/session/list")
    assert listed.status_code == 200, listed.text
    subscribed = client.post(
        "/api/session/list/subscribe",
        json={"generation": 1, "token": token},
        headers={"X-Client-Id": _CLIENT},
    )
    assert subscribed.status_code == 200, subscribed.text
    return {
        "list_response": listed.content.decode(),
        "snapshot": subscribed.content.decode(),
    }


def event_frames() -> list[str]:
    """WS 下行帧：事件走 wire_dump，列表帧走真实 SessionListWatch 的编码路径。"""
    events = [
        TextEvent(
            content="hello from the gateway",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        NoticeEvent(
            level="warning",
            message="LLM call failed, retrying",
            attempt=2,
            max_attempts=5,
            retry_in_s=1.5,
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        TurnResultEvent(
            uuid="c0de0000000000000000000000000001",
            subtype="success",
            is_error=False,
            result="done",
            num_turns=3,
            duration_ms=1234,
            usage={"input_tokens": 120, "output_tokens": 45},
            errors=[],
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        AskEvent(
            tool_call_id="tc-contract-1",
            questions=[
                AskQuestion(
                    id="q1",
                    header="Confirm",
                    question="Proceed with the risky command?",
                    multi_select=False,
                    options=[
                        AskOption(label="yes"),
                        AskOption(label="no", description="abort the command"),
                    ],
                ).to_wire()
            ],
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        SessionStateChangedEvent(
            model="qwen4-max",
            model_id="qmodel_latest",
            provider_name="qoder",
            model_display_name="Qwen4-Max",
            thinking=True,
            yolo=False,
            title="contract session",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        # 全局事件（无 session_id）：wire_dump 剥顶层 null → 键缺席形态。
        ErrorEvent(
            status_code=500,
            message="gateway-level failure",
            created_at=_CREATED,
            request_id=_REQUEST,
        ),
    ]
    frames = [json.dumps(wire_dump(event)) for event in events]
    watch, ws, _, sent = _make_watch()
    watch.subscribe(ws, 1, lambda: [_active_info(), _legacy_info()])
    upsert = [_list_row(_active_info())]
    assert watch._send_changes(ws, upsert, [_LEGACY_SESSION], True)
    assert watch._send_changes(ws, upsert, [_LEGACY_SESSION], False)
    watch._reset_subscription(ws)
    frames.extend(payload for _, payload in sent)
    # 旁路（`/btw`）四帧：与 Rust 镜像同一批落（见 `aside_frames` 的说明）。
    frames.extend(aside_frames())
    return frames


def aside_frames() -> list[str]:
    """旁路调用（`/btw`）的五条下行帧（同一生产序列化路径）。

    两条 `aside_delta`：一条正文、一条 reasoning —— 卡片在答案到达前只显示最近两行
    thinking，所以 reasoning 的 wire 形态必须被跨语言门禁看到（不是只有单测）。

    已接进 `event_frames()`（``frames.extend(aside_frames())``）：Rust 镜像
    （`crates/wing/src/protocol/events.rs` 的四个 `aside_*` 变体）与本 fixture 必须**同一批
    落**。`crates/wing/tests/wire_contract.rs` 要求 fixture 里每一帧都解码成已知变体，
    `test_aside_frames_are_wired_once_rust_declares_them` 则直接读 Rust 源码，一旦一边
    声明了变体而另一边没跟上立刻红。下面两条 `test_aside_frames_*` 钉住**完整 wire 形状**
    （含一条全字段非 null 的 `aside_done`）。
    """
    events = [
        AsideStartedEvent(
            purpose="btw",
            created_at=_CREATED,
            request_id=_ASIDE_REQUEST,
            session_id=_SESSION,
        ),
        AsideDeltaEvent(
            purpose="btw",
            kind=ASIDE_DELTA_TEXT,
            content="because the fixture is stale",
            created_at=_CREATED,
            request_id=_ASIDE_REQUEST,
            session_id=_SESSION,
        ),
        # reasoning 增量：全字段非 null 的形态（`kind` 是这条帧存在的理由）。
        AsideDeltaEvent(
            purpose="btw",
            kind=ASIDE_DELTA_REASONING,
            content="the fixture is generated",
            created_at=_CREATED,
            request_id=_ASIDE_REQUEST,
            session_id=_SESSION,
        ),
        # 全字段非 null 的终局样本（值形态纪律：恒 null 会掩盖类型分歧）。
        AsideDoneEvent(
            purpose="btw",
            content="because the fixture is stale",
            reasoning_content="the fixture is generated",
            stop_reason="end_turn",
            prompt_tokens=1200,
            completion_tokens=80,
            cached_tokens=1000,
            tools_ignored=["Bash"],
            cache_expected_tokens=1000,
            cache_verdict="hit",
            duration_ms=1234,
            model="qwen4-max",
            created_at=_CREATED,
            request_id=_ASIDE_REQUEST,
            session_id=_SESSION,
        ),
        # 失败帧：可空字段缺席（`wire_dump` 剥顶层 null）是真实分布的另一半。
        AsideFailedEvent(
            purpose="btw",
            message="model returned no text",
            created_at=_CREATED,
            request_id=_ASIDE_REQUEST,
            session_id=_SESSION,
        ),
    ]
    return [json.dumps(wire_dump(event)) for event in events]


def aside_response_payload() -> dict[str, str]:
    """`POST /api/session/aside` 的 200 响应体（真实 `AsideResponse` 序列化）。

    **每个字段都取非默认值**：这个镜像除 `request_id` 外全带 `#[serde(default)]`，
    Python 侧改名 / 改类型会让 Rust 静默落回默认值（卡片显示 `(no answer)`）而测试全
    绿——一个全默认值的样本挡不住这件事。`model_dump(mode="json")` 与 FastAPI 的
    `response_model` 渲染同一条路径（无别名、无 exclude）。

    形状与 `session_list_payloads()` 一致（`{键: 响应体字符串}`）：`_render` 因此产出
    同一形态的 JSON 文件，Rust 侧共用一个 `payload(key)` 读法。
    """
    response = AsideResponse(
        ok=True,
        request_id=_ASIDE_REQUEST,
        content="because the fixture is stale",
        stop_reason="end_turn",
        tools_ignored=["Bash"],
        usage=AsideUsage(prompt_tokens=1200, completion_tokens=80, cached_tokens=1000),
        cache_expected_tokens=1000,
        cache_verdict="hit",
        duration_ms=1234,
    )
    return {
        "aside_response": json.dumps(
            response.model_dump(mode="json"), ensure_ascii=True
        )
    }


def session_find_payloads() -> dict[str, str]:
    """`GET /api/session/find` 的 200 响应体（真路由的 `response_model` 渲染链）。

    **每个字段都取非默认值**：一条命中带**中文片段**（`snippet` 是唯一的自由文本
    字段，也是跨语言 UTF-8 round-trip 的钉子）、一份 `truncated=true`、`scanned`
    七个数全填、两种 `status`（活跃 / `inactive`）与一条 `name=null`（无名会话）。
    数据源换成固定样本，路由 / 渲染 / 序列化都是生产路径。

    「值全 ASCII」与中文不冲突：外层 `_render` 是 ``ensure_ascii=True``，所以 fixture
    文件本身仍是纯 ASCII；内层 body 字符串里是真 UTF-8 中文（Starlette 的
    `JSONResponse` 是 ``ensure_ascii=False`` 吐原始字节）——Rust 解码后应拿到同一个
    汉字，这正是要钉的那条缝。
    """
    scanned = {
        "sessions": 12,
        "sessions_total": 260,
        "matches": 5000,
        "matched_sessions": 42,
        "skipped_lines": 3,
        "unreadable": 2,
        "bytes": 204194605,
        "elapsed_ms": 202,
    }
    hits = [
        {
            "session_id": _SESSION,
            "name": "contract-active",
            "status": "idle",
            "ts": _INTERACTED_ISO,
            "role": "assistant",
            "count": 3,
            "snippet": "…这个模型在 socksio 重试时才暴露…",
        },
        {
            "session_id": _LEGACY_SESSION,
            "name": None,
            "status": "inactive",
            "ts": _CREATED_ISO,
            "role": "user",
            "count": 1,
            "snippet": "socksio retry logic",
        },
    ]
    server = SimpleNamespace(
        runtime=SimpleNamespace(
            find_sessions=lambda *args, **kwargs: {
                "truncated": True,
                "scanned": scanned,
                "hits": hits,
            }
        )
    )
    app = FastAPI()
    app.state.server = server
    app.include_router(session_router)
    response = TestClient(app).get(
        "/api/session/find", params={"q": "socksio", "limit": 7}
    )
    assert response.status_code == 200, response.text
    return {"find_response": response.content.decode()}


def _render(value: object) -> str:
    return json.dumps(value, indent=2, ensure_ascii=True) + "\n"


def _render_jsonl(frames: list[str]) -> str:
    return "\n".join(frames) + "\n"


def _assert_naive(value: str, where: str) -> None:
    parsed = datetime.fromisoformat(value)
    assert parsed.tzinfo is None, (
        f"{where}: wire 时间口径是 naive 本地 ISO，got {value!r}"
    )


def test_fixtures_match_real_serialization() -> None:
    """freshness 门禁：committed fixture 必须逐字节等于当前真实序列化产物。"""
    expected = {
        API_FIXTURE: _render(session_list_payloads()),
        ASIDE_FIXTURE: _render(aside_response_payload()),
        FIND_FIXTURE: _render(session_find_payloads()),
        EVENTS_FIXTURE: _render_jsonl(event_frames()),
    }
    for path, content in expected.items():
        assert path.read_text() == content, (
            f"{path} 与真实 Python 序列化产物漂移——协议形状变了就同步 Rust 镜像与契约断言，"
            "然后重新生成：uv run python libs/core/tests/test_wire_contract_fixtures.py"
        )


def test_list_rows_carry_non_null_naive_created_at() -> None:
    """值形态纪律：非 null 样本必须在场（恒 null 掩盖类型分歧），legacy null 也保留。"""
    payloads = session_list_payloads()
    rows = []
    for key in ("list_response", "snapshot"):
        rows.extend(json.loads(payloads[key])["sessions"])
    created = [row["created_at"] for row in rows]
    assert _CREATED_ISO in created, (
        "列表行必须有非 null created_at 样本（#343 后的主流形态）"
    )
    assert None in created, "legacy 无 creation 记录的 null 行同样是真实分布"
    for row in rows:
        if row["created_at"] is not None:
            _assert_naive(row["created_at"], "SessionInfo.created_at")
        for key in ("last_interaction", "last_turn_end"):
            if row[key] is not None:
                _assert_naive(row[key], f"SessionInfo.{key}")
        for meta in row["tag_meta"].values():
            if meta["added_at"] is not None:
                _assert_naive(meta["added_at"], "TagMeta.added_at")
    active = next(row for row in rows if row["id"] == _SESSION)
    assert active["last_interaction"] == _INTERACTED_ISO
    assert active["last_turn_end"] == _INTERACTED_ISO
    assert active["tag_meta"]["pin"]["added_at"] == _TAGGED_ISO


def test_find_rows_carry_non_default_values_and_a_chinese_snippet() -> None:
    """值形态纪律：内容检索的每个字段都有**非默认**样本（全默认挡不住改名）。

    中文片段是刻意的：内层 body 里是真 UTF-8（`JSONResponse` 不转义），Rust 解码
    后必须拿到同一个汉字——这条缝正是跨语言契约门要钉的东西。
    """
    body = json.loads(session_find_payloads()["find_response"])
    assert body["query"] == "socksio"
    assert body["limit"] == 7
    assert body["truncated"] is True
    assert body["scanned"] == {
        "sessions": 12,
        "sessions_total": 260,
        "matches": 5000,
        "matched_sessions": 42,
        "skipped_lines": 3,
        "unreadable": 2,
        "bytes": 204194605,
        "elapsed_ms": 202,
    }
    assert len(body["hits"]) == 2
    active, legacy = body["hits"]
    assert active["session_id"] == _SESSION
    assert active["name"] == "contract-active"
    assert active["status"] == "idle"
    assert active["ts"] == _INTERACTED_ISO
    assert active["role"] == "assistant"
    assert active["count"] == 3
    assert "模型" in active["snippet"], "中文片段必须在（唯一的自由文本字段）"
    assert legacy["name"] is None, "无名会话的 null 同样是真实分布"
    assert legacy["status"] == "inactive"
    assert legacy["role"] == "user"
    _assert_naive(active["ts"], "SessionFindHit.ts")
    _assert_naive(legacy["ts"], "SessionFindHit.ts")


def test_aside_frames_match_the_frozen_wire_shape() -> None:
    """旁路四帧的 wire 形状（字段集 / 值 / 空值剥除）——逐键对账，不靠抽样。

    这条门禁是跨语言接线（见 `aside_frames` 的说明）在 Python 侧的对应面：Rust 镜像
    落下来之前，形状漂移必须在这里变红。
    """
    decoded = list(map(json.loads, aside_frames()))
    assert {frame["type"] for frame in decoded} == {
        "aside_started",
        "aside_delta",
        "aside_done",
        "aside_failed",
    }
    deltas = [frame for frame in decoded if frame["type"] == "aside_delta"]
    assert len(deltas) == 2, "一条正文增量 + 一条 reasoning 增量"
    kinds = {frame["kind"] for frame in deltas}
    assert kinds == {ASIDE_DELTA_TEXT, ASIDE_DELTA_REASONING}, kinds
    frames = {frame["type"]: frame for frame in decoded}
    for frame in frames.values():
        # wire_dump 剥掉存储专用字段（role / parent_uuid / unzip_last_uuid）
        assert "role" not in frame and "parent_uuid" not in frame, frame
        assert frame["created_at"] == _CREATED_ISO
        assert frame["request_id"] == _ASIDE_REQUEST
        assert frame["session_id"] == _SESSION
        assert frame["purpose"] == "btw"

    assert set(frames["aside_started"]) == {
        "type",
        "purpose",
        "created_at",
        "request_id",
        "session_id",
    }
    for delta in deltas:
        # `kind` 必须在场（全字段非 null 的形态）：缺它就无法跨语言钉住分流。
        assert set(delta) == {
            "type",
            "purpose",
            "kind",
            "content",
            "created_at",
            "request_id",
            "session_id",
        }, delta
    assert set(frames["aside_failed"]) == {
        "type",
        "purpose",
        "message",
        "created_at",
        "request_id",
        "session_id",
    }
    # 全字段非 null 的终局样本：每个键都必须在场（缺一个就说明字段被改名 / 掉了）。
    done = frames["aside_done"]
    assert set(done) == {
        "type",
        "purpose",
        "content",
        "reasoning_content",
        "stop_reason",
        "prompt_tokens",
        "completion_tokens",
        "cached_tokens",
        "tools_ignored",
        "cache_expected_tokens",
        "cache_verdict",
        "duration_ms",
        "model",
        "created_at",
        "request_id",
        "session_id",
    }, sorted(done)
    reasoning = next(
        frame for frame in deltas if frame["kind"] == ASIDE_DELTA_REASONING
    )
    assert reasoning["content"] == "the fixture is generated"
    text = next(frame for frame in deltas if frame["kind"] == ASIDE_DELTA_TEXT)
    assert text["content"] == "because the fixture is stale"
    assert done["tools_ignored"] == ["Bash"]
    assert done["cache_expected_tokens"] == 1000
    assert done["cache_verdict"] == "hit"
    assert done["duration_ms"] == 1234


def test_aside_frames_are_wired_once_rust_declares_them() -> None:
    """跨语言 fixture 的接线是**门禁**，不是记性。

    `aside_frames()` 已接进 `event_frames()`（`frames.extend(aside_frames())`）。这条用例把
    「两边必须同一批落」变成可执行断言：Rust 侧声明了 `aside_*` 变体而 fixture 里没有
    对应帧 → 红（提醒重新生成）；fixture 里有帧而 Rust 侧没声明 → Rust 门禁自己会红，
    这里也一并挡住。
    """
    events_rs = REPO_ROOT / "crates/wing/src/protocol/events.rs"
    if not events_rs.is_file():
        pytest.skip("rust crate absent")
    source = events_rs.read_text(encoding="utf-8")
    fixture_types = {
        json.loads(line)["type"] for line in EVENTS_FIXTURE.read_text().splitlines()
    }
    for type_name in ("aside_started", "aside_delta", "aside_done", "aside_failed"):
        declared = f'rename = "{type_name}"' in source
        wired = type_name in fixture_types
        assert declared == wired, (
            f"{type_name}: 跨语言契约两侧必须同一批落 "
            f"(rust_declared={declared}, in_fixture={wired})——"
            "要么把 aside_frames() 接进 event_frames() 并重新生成 fixture，"
            "要么把 Rust 变体撤掉"
        )


def test_aside_frames_are_broadcast_only() -> None:
    """四个旁路事件都不落盘：不进 history、不进 resume 重放（FACT_EVENTS）。"""
    from wing.event import EVENT_TYPES, FACT_EVENTS

    for type_name in (
        "aside_started",
        "aside_delta",
        "aside_done",
        "aside_failed",
    ):
        assert type_name in EVENT_TYPES
        assert type_name not in FACT_EVENTS
        assert EVENT_TYPES[type_name].persist is False


def test_event_frames_carry_non_null_naive_created_at() -> None:
    """事件元数据同口径；全局事件的 session_id 键缺席（wire_dump 剥 null）。"""
    frames = [json.loads(frame) for frame in event_frames()]
    for frame in frames:
        if frame["type"].startswith("session_list_"):
            continue  # 列表帧无事件元数据
        _assert_naive(frame["created_at"], f"{frame['type']}.created_at")
        assert frame["created_at"] == _CREATED_ISO
    error = next(frame for frame in frames if frame["type"] == "error")
    assert "session_id" not in error, "全局事件不带 session_id 键（顶层 null 被剥除）"


if __name__ == "__main__":
    with _utc_wire_clock():
        API_FIXTURE.write_text(_render(session_list_payloads()))
        ASIDE_FIXTURE.write_text(_render(aside_response_payload()))
        FIND_FIXTURE.write_text(_render(session_find_payloads()))
        EVENTS_FIXTURE.write_text(_render_jsonl(event_frames()))
    print(f"wrote {API_FIXTURE}")
    print(f"wrote {ASIDE_FIXTURE}")
    print(f"wrote {FIND_FIXTURE}")
    print(f"wrote {EVENTS_FIXTURE}")
