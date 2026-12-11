"""跨语言 wire 契约 fixture：真实 Python 序列化生成 + freshness / 值形态门禁。

事故背景：#343 起会话列表 ``created_at`` 首次填非 null 值（naive 本地 ISO 串），
Rust 镜像声明 ``DateTime<Utc>``（要求时区偏移）→ 整个列表响应解码失败。所有既有
测试层恰好都绕开新值形态（手写 fixture 全 null / 带偏移）。本文件是根因防线：

- fixture **只能**来自真实协议序列化产物——生成直接走生产代码路径：HTTP 响应 =
  FastAPI 的真实渲染链（``jsonable_encoder`` → ``JSONResponse``）；列表快照 /
  changed / reset 帧 = 真实 ``SessionListWatch``（subscribe / _send_changes /
  _reset_subscription，捕获式假 WS）；事件帧 = ``json.dumps(wire_dump(event))``
  （``gateway/server.py`` 同款表达式，``wire_dump`` 是生产函数）。序列化表达式
  漂移（exclude 集合、渲染参数等）会直接改变生成产物 → freshness 门禁红。
- freshness 门禁：committed fixture 逐字节 == 当前序列化产物。Python 协议形状漂移
  （改字段 / 改时间口径）立刻红，而不是等 Rust 客户端在生产里解码失败。
- 值形态纪律：关键可空字段必须有**非 null 样本**（恒 null 会掩盖类型分歧），
  时间串必须是 naive 本地 ISO（仓库 wire 口径，见 ``_session_epoch`` /
  ``TagMeta.added_at``）；同时保留 legacy null 行，反映真实值分布。

消费方：``crates/wing-api-client/tests/wire_contract.rs``（HTTP 列表面）与
``crates/wing/tests/wire_contract.rs``（WS 事件面，TUI 真实解码路径）。
重新生成：``uv run python libs/core/tests/test_wire_contract_fixtures.py``。

确定性：时间 / uuid / request_id 全用固定字面量；宿主时区钉 UTC——
``session_sort_time`` 对 naive 串按宿主本地时区折算 epoch，不钉则跨机器字节漂移。
值全 ASCII，规避 ensure_ascii 差异。
"""

from __future__ import annotations

import json
import os
import time
from collections.abc import Generator, Iterator
from contextlib import contextmanager
from datetime import datetime
from typing import cast

import pytest
from _support import REPO_ROOT
from fastapi.encoders import jsonable_encoder
from pydantic import BaseModel
from starlette.responses import JSONResponse
from starlette.websockets import WebSocket
from wing.event import (
    AskEvent,
    AskOption,
    AskQuestion,
    ErrorEvent,
    NoticeEvent,
    SessionInfo,
    SessionStateChangedEvent,
    TextEvent,
    TurnResultEvent,
    wire_dump,
)
from wing.gateway.protocol import SessionListResponse, SessionListSnapshot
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

API_FIXTURE = REPO_ROOT / "crates/wing-api-client/tests/fixtures/session_list_wire.json"
EVENTS_FIXTURE = REPO_ROOT / "crates/wing/tests/fixtures/wire_events.json"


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


def _http_body(model: BaseModel) -> str:
    """FastAPI response_model 的真实渲染链（路由未设 exclude_* 旗标，取缺省）。"""
    return bytes(JSONResponse(content=jsonable_encoder(model)).body).decode()


def _subscribed_watch() -> tuple[
    SessionListWatch, WebSocket, SessionListSnapshot, list[tuple[str, str]]
]:
    """真实 SessionListWatch + 捕获式 send：列表帧走生产编码路径，不手抄表达式。"""
    sent: list[tuple[str, str]] = []

    def send(ws: WebSocket, type_: str, payload: str) -> bool:
        sent.append((type_, payload))
        return True

    watch = SessionListWatch(read_row=lambda session_id: None, send=send)
    ws = cast("WebSocket", object())
    watch.attach(ws)
    snapshot = watch.subscribe(ws, 1, lambda: [_active_info(), _legacy_info()])
    return watch, ws, snapshot, sent


def session_list_payloads() -> dict[str, str]:
    """HTTP 面：列表响应与订阅快照（快照取真实 subscribe 的返回值）。"""
    _, _, snapshot, _ = _subscribed_watch()
    response = SessionListResponse(sessions=[_active_info(), _legacy_info()])
    return {
        "list_response": _http_body(response),
        "snapshot": _http_body(snapshot),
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
                ).model_dump(by_alias=True, exclude_none=True)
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
    watch, ws, _, sent = _subscribed_watch()
    upsert = [_list_row(_active_info())]
    assert watch._send_changes(ws, upsert, [_LEGACY_SESSION], True)
    assert watch._send_changes(ws, upsert, [_LEGACY_SESSION], False)
    watch._reset_subscription(ws)
    frames.extend(payload for _, payload in sent)
    return frames


def _render(value: object) -> str:
    return json.dumps(value, indent=2, ensure_ascii=True) + "\n"


def _assert_naive(value: str, where: str) -> None:
    parsed = datetime.fromisoformat(value)
    assert parsed.tzinfo is None, (
        f"{where}: wire 时间口径是 naive 本地 ISO，got {value!r}"
    )


def test_fixtures_match_real_serialization() -> None:
    """freshness 门禁：committed fixture 必须逐字节等于当前真实序列化产物。"""
    expected = {
        API_FIXTURE: _render(session_list_payloads()),
        EVENTS_FIXTURE: _render(event_frames()),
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
        EVENTS_FIXTURE.write_text(_render(event_frames()))
    print(f"wrote {API_FIXTURE}")
    print(f"wrote {EVENTS_FIXTURE}")
