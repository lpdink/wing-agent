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
- 覆盖面门禁（``test_every_broadcast_event_type_has_a_fixture_frame``）：
  ``wire_events.jsonl`` 的事件类型集合与 ``EVENT_TYPES`` 的可广播类型集合**互相
  包含**——新增事件类型不补帧 → 红，类型被删而帧还留着 → 同样红（唯一的豁免是
  ``llm_call_finished``，网关在 ``server.py:_on_event`` 里直接 return，永不下发）。
  没有这条，门禁会因为「下次只补了一半」而悄悄变窄。

边界：列表帧只钉**编码路径**（``_send_changes`` / ``_reset_subscription`` 的序列化）；
``_flush`` 的分批 / ``sub.visible`` 过滤 / archive 脏标记消费等**合并语义**由
``test_gateway_session_list.py`` 覆盖，不在本门禁内。

产物：``session_list_wire.json``（HTTP 会话列表 + 订阅快照）、
``aside_response_wire.json``（``POST /api/session/aside`` 的 200 响应体，**每个字段都
是非默认值**——那个镜像除 ``request_id`` 外全带 ``#[serde(default)]``，全默认样本挡不住
"Python 改名 → Rust 静默回默认"）、``session_info_wire.json``（``GET /api/session/info``
的 200 响应体，活跃行全字段非 null + 一条「还没收口过」的 legacy null 行——``last_turn_end``
/ ``last_turn_subtype`` 自 #230 起就在这条响应里，而 Rust 镜像没声明、serde 静默丢掉，
``wing wait`` 的 idle 出口因此把 error 会话报成 success：**这条响应体此前不在门禁里**）、
``session_status_wire.json``（``GET /api/session/status`` 的 200 响应体，4 个字段全
非默认值——同一个道理，那是 ``wing wait`` 1 Hz 轮询的解码目标）、
``session_create_wire.json``（``POST /api/session/create`` 的 200 响应体，**``title``
非 null**——同一条理由：``CreateSessionResponse.title`` 也带 ``#[serde(default)]``）、
``wire_events.jsonl``（WS 事件帧：``EVENT_TYPES`` 里的**全部**可广播类型 + 两个列表帧 +
旁路四型，一类型至少一帧）。

``memory_wire.json`` 的请求由 Python 协议模型序列化。响应取自真实 Memory router，
覆盖来源、搜索摘要、展开、空页、警告与错误。Rust 契约和 CLI loopback 用例读取该产物。

消费方：``crates/wing-api-client/tests/wire_contract.rs``（HTTP 列表面 + 旁路响应 +
``/api/session/info`` + 状态响应 + 创建响应）与 ``crates/wing/tests/wire_contract.rs``
（WS 事件面，TUI 真实解码路径）。
重新生成全部 fixture：在 ``WING_HOME`` 指定的隔离目录中准备合成 ``core/config.yaml``，
再运行 ``uv run python libs/core/tests/test_wire_contract_fixtures.py``。

确定性：时间 / uuid / request_id 全用固定字面量；宿主时区钉 UTC——
``session_sort_time`` 对 naive 串按宿主本地时区折算 epoch，不钉则跨机器字节漂移。
记忆样本含 Unicode，``_render`` 使用 ``ensure_ascii=True``。事件 fixture 用 jsonl（一帧一行）。
"""

from __future__ import annotations

import asyncio
import json
import os
import time
from collections.abc import Generator, Iterator
from contextlib import contextmanager
from datetime import datetime
from types import SimpleNamespace
from typing import TypedDict, cast
from unittest.mock import AsyncMock, Mock

import pytest
from _support import REPO_ROOT
from fastapi import FastAPI
from fastapi.testclient import TestClient
from pydantic import ValidationError
from starlette.websockets import WebSocket
from wing.agent.tool_executor import INTERRUPTED_RESULT
from wing.event import (
    ASIDE_DELTA_REASONING,
    ASIDE_DELTA_TEXT,
    EVENT_TYPES,
    AgentInfo,
    AskEvent,
    AskOption,
    AskQuestion,
    AskSettledEvent,
    AsideDeltaEvent,
    AsideDoneEvent,
    AsideFailedEvent,
    AsideStartedEvent,
    AssistantTurnEvent,
    BranchTargetInfo,
    BranchTargetsEvent,
    CompactDoneEvent,
    ContextStatsEvent,
    DeliveredEvent,
    DiffContentEvent,
    DoneEvent,
    ErrorEvent,
    InterruptedEvent,
    LLMCallMetricsEvent,
    NoticeEvent,
    PendingUserMessage,
    ReasoningEvent,
    SessionHistoryRefreshedEvent,
    SessionInfo,
    SessionInitEvent,
    SessionStateChangedEvent,
    SettingsChangedEvent,
    StreamCursor,
    SyncSessionEvent,
    TextEvent,
    ToolCallEvent,
    ToolCallResultEvent,
    ToolCallStreamEvent,
    ToolExecutionTiming,
    ToolExecutionTimingEvent,
    ToolResultTurnEvent,
    TurnResultEvent,
    TurnStartedEvent,
    UserMessageAcceptedEvent,
    UserMessageCommittedEvent,
    UserMessageQueuedEvent,
    UserMessagesDroppedEvent,
    wire_dump,
)
from wing.gateway.protocol import ConnectResponse
from wing.gateway.protocol.memory import (
    MemoryCreateRequest,
    MemoryListRequest,
    MemorySearchRequest,
    MemoryUpdateRequest,
)
from wing.gateway.protocol.session import AsideResponse, AsideUsage, SubscribeRequest
from wing.gateway.routes.memory import router as memory_router
from wing.gateway.routes.session import router as session_router
from wing.gateway.session_list import SessionListWatch, _list_row
from wing.memory.service import MemoryService
from wing.memory.types import (
    DEFAULT_LIMIT,
    Detail,
    Hit,
    MemoryBusy,
    MemoryKernel,
    MemorySchemaError,
    MemoryTraceReadOnly,
    MemoryUnavailable,
    MemoryWriteUnconfirmed,
    Page,
    Receipt,
    TraceState,
)
from wing.schema import (
    HistoryMessage,
    MediaRef,
    Message,
    TextBlock,
    ToolCall,
    ToolUseBlock,
)
from wing.session.session import serialize_message
from wing.store.models import SessionUsage, TagMeta

# 固定时间锚点：naive 本地（无偏移），微秒非零——生产 datetime.now() 的真实形态。
_CREATED = datetime(2026, 1, 2, 3, 4, 5, 123456)
_CREATED_ISO = "2026-01-02T03:04:05.123456"
_INTERACTED_ISO = "2026-01-02T04:05:06.789012"
_TAGGED_ISO = "2026-01-02T04:00:00.000001"
#: 最近一次**收口**轮次的结束时刻（`last_turn_end`；与 created_at 不同值，同口径）。
_TURN_END_ISO = "2026-01-02T05:06:07.123456"
_SESSION = "20260102-030405-a1b2c3d4"
_LEGACY_SESSION = "20251231-235959-ffffffff"
#: 另一个会话的 id（跨会话来源、父会话）：`origin_session_id` 指**发送方**会话。
_OTHER_SESSION = "20260101-000000-00000000"
_REQUEST = "req-contract-0001"
_ASIDE_REQUEST = "req-contract-aside-1"
_CLIENT = "contract-client"
_TOOL_CALL_ID = "tc-contract-1"
_STREAM_CURSOR = StreamCursor(
    epoch="gateway-epoch-contract",
    session_id=_SESSION,
    generation=2,
    seq=7,
)
#: 64 位小写 hex（`MediaRef.id` 是内容的 sha256）。值本身只要跨机器确定。
_MEDIA_ID = "5f2a" * 16


def _node_uuid(n: int) -> str:
    """固定链节点 uuid（`ChainNode` 的 uuid 默认是 None / uuid4，不钉住字节就会漂）。"""
    return f"c0de{n:028x}"


#: `tool_call_result.tool_media` 与快照 `pending_user_messages[].media` 的图片引用。
_MEDIA = MediaRef(
    id=_MEDIA_ID, mime="image/png", bytes=4096, width=640, height=480, name="shot.png"
)

API_FIXTURE = REPO_ROOT / "crates/wing-api-client/tests/fixtures/session_list_wire.json"
ASIDE_FIXTURE = (
    REPO_ROOT / "crates/wing-api-client/tests/fixtures/aside_response_wire.json"
)
INFO_FIXTURE = (
    REPO_ROOT / "crates/wing-api-client/tests/fixtures/session_info_wire.json"
)
STATUS_FIXTURE = (
    REPO_ROOT / "crates/wing-api-client/tests/fixtures/session_status_wire.json"
)
CREATE_FIXTURE = (
    REPO_ROOT / "crates/wing-api-client/tests/fixtures/session_create_wire.json"
)
MEMORY_FIXTURE = REPO_ROOT / "crates/wing-api-client/tests/fixtures/memory_wire.json"
EVENTS_FIXTURE = REPO_ROOT / "crates/wing/tests/fixtures/wire_events.jsonl"
RECOVERY_FIXTURE = REPO_ROOT / "crates/wing/tests/fixtures/session_recovery_wire.jsonl"
MEMORY_SETTINGS_FIXTURE = (
    REPO_ROOT / "crates/wing/tests/fixtures/memory_settings_wire.json"
)

#: 创建即带名用的标题。ASCII：本文件的值全 ASCII（规避 ensure_ascii 差异），
#: 但**非 null**——镜像的 `title` 带 `#[serde(default)]`，全 null 样本挡不住改名。
_CREATE_TITLE = "p-46 proposal title"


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
        parent_session_id=_OTHER_SESSION,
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


def _route_client(
    watch: SessionListWatch,
    ws: WebSocket,
    sessions: dict[str, object] | None = None,
) -> TestClient:
    """把真实 session 路由挂到最小 app，只替身数据源——真路由的 response_model
    渲染链因此被行使（路由级 exclude_* / by_alias 漂移会改 body），且无全量
    GatewayServer 的副作用（不建 runtime / 不起后台 / 不改日志）。

    ``sessions`` 是 ``/api/session/info`` 的取数替身（``runtime.get_session``）：
    会话对象由 :func:`_info_session` 造，属性就是 ``build_session_info`` 的投影输入。
    """
    rows = [_active_info(), _legacy_info()]
    by_id = sessions or {}
    server = SimpleNamespace(
        runtime=SimpleNamespace(
            list_sessions=lambda **kwargs: rows,
            get_session=lambda session_id: by_id.get(session_id),
            # 路由在 loop 上拍 live 快照再进线程池（见 routes/session.py:list_sessions）；
            # 这里的数据源本身就是固定两行，空快照即可。
            snapshot_live_sessions=lambda: {},
        ),
        clients={_CLIENT: ws},
        session_list=watch,
    )
    app = FastAPI()
    app.state.server = server
    app.include_router(session_router)
    return TestClient(app)


def _info_session(
    *,
    last_turn_end: str | None,
    last_turn_subtype: str | None,
) -> object:
    """``/api/session/info`` 的 session 替身（``build_session_info`` 只读这些属性）。

    活跃行的投影输入**全字段取非 null / 非默认值**（值形态纪律：恒 null / 全默认
    会掩盖类型分歧）；legacy 行把 ``last_turn_*`` 留 None——「还没收口过」是真实分布
    的另一半（旧 metadata 读出的会话）。
    """
    context_manager = SimpleNamespace(
        compactor=SimpleNamespace(keep_recent_tokens=12000),
        system_prompt=SimpleNamespace(content="you are the contract fixture"),
        get_resource_declarations=lambda: (["skill-a"], ["/tmp/contract-ws/rules.md"]),
        get_skills_info=lambda: "skill-a: contract fixture",
    )
    agent = SimpleNamespace(
        context_manager=context_manager,
        provider_name="qoder",
        model_display_name="Qwen4-Max",
        yolo=False,
        get_status=lambda: {
            "model": "qwen4-max",
            "api_url": "http://127.0.0.1:1/v1",
            "thinking": True,
            "reasoning_effort": "high",
            "tools": ["Bash", "Read"],
            "context_window_tokens": 128000,
            "total_tokens": 4321,
            "message_count": 7,
        },
    )
    return SimpleNamespace(
        agent=agent,
        model_id="qmodel_latest",
        template_name="default",
        session_name="contract-active",
        session_workspace="/tmp/contract-ws",
        parent_session_id="20260101-000000-00000000",
        last_turn_end=last_turn_end,
        last_turn_subtype=last_turn_subtype,
        status="idle",
        tags=["pin"],
        tag_meta={"pin": TagMeta(added_at=_TAGGED_ISO)},
        usage=SessionUsage(
            user_messages=4,
            human_messages=1,
            llm_calls=8,
            tool_calls=7,
            turns=3,
            prompt_tokens=123456,
            completion_tokens=7890,
            cached_tokens=65536,
            llm_time_ms=1234567,
            tool_time_ms=23456,
        ),
    )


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


def session_info_payloads() -> dict[str, str]:
    """HTTP 面：TestClient 打真路由 ``/api/session/info``，数据源替身给两条会话。

    这条响应体此前**不在**门禁里：``last_turn_end`` / ``last_turn_subtype`` 自 #230
    起就在 ``/api/session/info`` 上（``build_session_info`` 逐字段填），而 Rust 的
    ``SessionInfoResponse`` 没声明 → serde 静默丢掉，``wing wait`` 的 idle 出口只能
    编一个 ``success``（两个月无人发现）。活跃行给全字段非 null 的一行（含这两个字段、
    ``usage`` / ``tag_meta`` / ``skills_info`` / ``system_prompt`` 都非空），legacy 行
    给「还没收口过」的 null 形态——真实值分布的另一半。
    """
    watch, ws, _, _ = _make_watch()
    sessions = {
        _SESSION: _info_session(
            last_turn_end=_TURN_END_ISO,
            last_turn_subtype="error_during_execution",
        ),
        _LEGACY_SESSION: _info_session(
            last_turn_end=None,
            last_turn_subtype=None,
        ),
    }
    client = _route_client(watch, ws, sessions)
    active = client.get("/api/session/info", params={"session_id": _SESSION})
    assert active.status_code == 200, active.text
    legacy = client.get("/api/session/info", params={"session_id": _LEGACY_SESSION})
    assert legacy.status_code == 200, legacy.text
    return {
        "info_response": active.content.decode(),
        "info_response_legacy": legacy.content.decode(),
    }


def _ask_questions() -> list[dict]:
    """一次提问的 `questions` 载荷（`ask` 与 `ask_settled` 是同一轮次的两条记录）。"""
    return [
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
    ]


def event_frames() -> list[str]:
    """WS 下行帧：事件走 wire_dump，列表帧走真实 SessionListWatch 的编码路径。"""
    events = [
        TextEvent(
            content="hello from the gateway",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
            cursor=_STREAM_CURSOR,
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
            uuid=_node_uuid(1),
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
            uuid=_node_uuid(2),
            tool_call_id=_TOOL_CALL_ID,
            questions=_ask_questions(),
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
            reasoning_effort="high",
            yolo=False,
            title="contract session",
            agent="default",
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
        # 「输入被拒」的错误（`gateway/routes/ws.py` 的 `InvalidInputError` 分支）：
        # 400 + `error_code`。走 `send_ws_error` 直接下发（不经事件链），所以没有 uuid。
        ErrorEvent(
            status_code=400,
            message="feedback waiter is not active",
            error_code="feedback_waiter_inactive",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        # agent 兜底错误（`AgentEventSink.error()`）：落链后广播，所以带节点 uuid。
        ErrorEvent(
            uuid=_node_uuid(3),
            status_code=500,
            message="agent turn failed",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
    ]
    frames = [json.dumps(wire_dump(event)) for event in events]
    watch, ws, _, sent = _make_watch()
    asyncio.run(watch.subscribe(ws, 1, lambda: [_active_info(), _legacy_info()]))
    upsert = [_list_row(_active_info())]
    assert watch._send_changes(ws, upsert, [_LEGACY_SESSION], True)
    assert watch._send_changes(ws, upsert, [_LEGACY_SESSION], False)
    watch._reset_subscription(ws)
    frames.extend(payload for _, payload in sent)
    # 旁路（`/btw`）四帧：与 Rust 镜像同一批落（见 `aside_frames` 的说明）。
    frames.extend(aside_frames())
    frames.extend(dream_frames())
    # 其余 25 个可广播事件类型：门禁覆盖面本身由下面那条穷尽性断言钉住。
    frames.extend(remaining_event_frames())
    return frames


def recovery_frames() -> list[str]:
    """Recovery protocol frames from real Python models and ``wire_dump``."""
    baseline = StreamCursor(
        epoch="gateway-epoch-contract",
        session_id=_SESSION,
        generation=2,
        seq=7,
    )
    bootstrap_id = "bootstrap-contract-1"
    sync = SyncSessionEvent(
        session_id=_SESSION,
        pending_user_messages=[],
        status="idle",
        baseline_cursor=baseline,
        bootstrap_id=bootstrap_id,
        fallback_reason="evicted",
        created_at=_CREATED,
        request_id=_REQUEST,
    )
    init = SessionInitEvent(
        uuid=_node_uuid(0x30),
        session_id=_SESSION,
        tools=["Bash"],
        model="qwen4-max",
        cwd="/tmp/contract-ws",
        baseline_cursor=baseline,
        bootstrap_id=bootstrap_id,
        created_at=_CREATED,
        request_id=_REQUEST,
    )
    completion = SessionInitEvent(
        uuid=_node_uuid(0x31),
        session_id=_SESSION,
        tools=["Bash"],
        model="qwen4-max",
        cwd="/tmp/contract-ws",
        baseline_cursor=baseline,
        recovery_complete=True,
        created_at=_CREATED,
        request_id=_REQUEST,
    )
    stats = ContextStatsEvent(
        session_id=_SESSION,
        message_count=7,
        total_tokens=123,
        context_window_tokens=32768,
        baseline_cursor=baseline,
        bootstrap_id=bootstrap_id,
        created_at=_CREATED,
        request_id=_REQUEST,
    )
    connect = ConnectResponse(
        client_id=_CLIENT,
        session_list_token="list-token",
        session_list_watch=1,
        event_epoch=baseline.epoch,
    )
    subscribe = SubscribeRequest(
        session_id=_SESSION,
        replay=True,
        after=baseline,
    )
    return [
        json.dumps(
            {"kind": "connect", "payload": connect.model_dump(exclude_none=True)}
        ),
        json.dumps(
            {
                "kind": "subscribe",
                "payload": subscribe.model_dump(mode="json", exclude_none=True),
            }
        ),
        json.dumps({"kind": "event", "payload": wire_dump(sync)}),
        json.dumps({"kind": "event", "payload": wire_dump(init)}),
        json.dumps({"kind": "event", "payload": wire_dump(completion)}),
        json.dumps({"kind": "event", "payload": wire_dump(stats)}),
        json.dumps(
            {
                "kind": "event",
                "payload": wire_dump(
                    TextEvent(
                        content="replayed",
                        session_id=_SESSION,
                        request_id=_REQUEST,
                        cursor=StreamCursor(
                            epoch=baseline.epoch,
                            session_id=_SESSION,
                            generation=baseline.generation,
                            seq=8,
                        ),
                        created_at=_CREATED,
                    )
                ),
            }
        ),
    ]


def _tool_history_messages() -> list[HistoryMessage]:
    calls = Message(
        role="assistant",
        content_blocks=[
            ToolUseBlock(id="tc-history-a", name="Read", input={"path": "a.txt"}),
            ToolUseBlock(
                id="tc-history-b",
                name="TodoWrite",
                input={"todos": [{"content": "check the result", "status": "pending"}]},
            ),
            ToolUseBlock(id="tc-history-c", name="Read", input={"path": "c.txt"}),
        ],
        uuid=_node_uuid(0x24),
    )
    results = [
        Message(
            role="tool",
            content="fixture tool output",
            tool_call_id=call_id,
            tool_success=success,
            uuid=_node_uuid(node),
        )
        for call_id, success, node in (
            ("tc-history-b", False, 0x25),
            ("tc-history-a", True, 0x26),
            ("tc-history-c", None, 0x27),
        )
    ]
    return [serialize_message(message) for message in (calls, *results)]


def remaining_event_frames() -> list[str]:
    """其余 25 个可广播事件类型的帧——门禁覆盖 10/35 → 35/35。

    与 `aside_frames()` 同一纪律：每帧走生产表达式 `json.dumps(wire_dump(event))`、
    字段取**非默认值**（全默认样本挡不住「Python 改名 → Rust 静默回默认」）、时间 /
    uuid / request_id 用固定字面量（freshness 门禁逐字节比对）。加上 `event_frames()`
    里既有的 6 条，`EVENT_TYPES` 里的**全部**可广播类型都在 fixture 里有一帧，
    `test_every_broadcast_event_type_has_a_fixture_frame` 双向钉住这件事（新增事件
    类型不补帧 → 红；类型被删而帧还留着 → 同样红）。

    这里不放「活网关抓的帧」：`sync_session` 线上实测 1–2 MB，塞进来会把 fixture 从
    几 KB 变成 MB 级、也破坏字节确定性；键集门禁与样本大小无关，样本是构造值。

    带 `uuid` 的帧是**落链事件**（`persist=True`）：网关先 `append_event` 再广播，
    那次 append 就是节点 uuid 的铸造点（瞬时事件没有）。Rust 侧不消费节点身份，
    所以这些 `uuid` 在 `crates/wing/tests/wire_contract.rs` 的 `unconsumed_keys()`
    里是写下来的决定。
    """
    tool_history = _tool_history_messages()
    events = [
        # ---- base ----
        # transport ack：只有事件元数据（无 session 载荷）。
        DeliveredEvent(created_at=_CREATED, request_id=_REQUEST, session_id=_SESSION),
        # ---- react ----
        ReasoningEvent(
            content="looking at the fixture",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        ToolCallEvent(
            tool_name="Bash",
            tool_args={"command": "ls -la", "timeout": 120},
            tool_call_id=_TOOL_CALL_ID,
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        ToolCallStreamEvent(
            tool_call_id=_TOOL_CALL_ID,
            tool_name="Bash",
            args_fragment='{"command": "ls',
            is_final=True,
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        ToolExecutionTimingEvent(
            tool_call_id=_TOOL_CALL_ID,
            timing=ToolExecutionTiming(
                elapsed_ms=1200, running=False, timeout_secs=120.0
            ),
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        ToolCallResultEvent(
            tool_name="Bash",
            tool_args={"command": "ls -la"},
            tool_call_id=_TOOL_CALL_ID,
            tool_result="total 0\n",
            tool_success=True,
            model="qwen4-max",
            tool_media=[_MEDIA.model_dump(mode="json")],
            duration_ms=1200,
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        LLMCallMetricsEvent(
            model="qwen4-max",
            provider="qoder",
            prompt_tokens=1200,
            completion_tokens=340,
            cached_tokens=900,
            first_chunk_rt_ms=120.5,
            tokens_per_sec=33.5,
            stop_reason="tool_use",
            duration_ms=1234,
            cache_expected_tokens=1000,
            cache_verdict="hit",
            cache_diverged="skills:pdf-tools",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        # 一次 ask 轮次的收场记录（与上面 `ask` 帧同 tool_call_id / 同 questions）。
        AskSettledEvent(
            uuid=_node_uuid(0x16),
            tool_call_id=_TOOL_CALL_ID,
            questions=_ask_questions(),
            state="answered",
            answer="yes",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        DoneEvent(
            uuid=_node_uuid(0x14),
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        TurnStartedEvent(
            uuid=_node_uuid(0x13),
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        UserMessageAcceptedEvent(
            uuid=_node_uuid(0x15),
            content="hello from the gateway",
            origin_request_id=_REQUEST,
            sender="user",
            origin_session_id=_OTHER_SESSION,
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        UserMessageQueuedEvent(
            origin_request_id=_REQUEST,
            content="queued while the turn runs",
            media=[_MEDIA],
            sender="agent",
            origin_session_id=_OTHER_SESSION,
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        UserMessageCommittedEvent(
            message_uuid=_node_uuid(0x20),
            ts=_CREATED_ISO,
            origin_request_ids=[_REQUEST],
            content="hello from the gateway",
            media=[_MEDIA],
            sender="user",
            origin_session_id=_OTHER_SESSION,
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        UserMessagesDroppedEvent(
            origin_request_ids=[_REQUEST],
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        DiffContentEvent(
            uuid=_node_uuid(0x17),
            path="a.py",
            old_text="old line\n",
            new_text="new line\n",
            old_start_line=10,
            new_start_line=10,
            tool_call_id=_TOOL_CALL_ID,
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        AssistantTurnEvent(
            uuid=_node_uuid(0x21),
            content_blocks=[
                {"type": "thinking", "thinking": "weighing the options"},
                {"type": "text", "text": "hello from the gateway"},
                {
                    "type": "tool_use",
                    "id": _TOOL_CALL_ID,
                    "name": "Bash",
                    "input": {"command": "ls -la"},
                },
            ],
            ts=_CREATED_ISO,
            model="qwen4-max",
            stop_reason="tool_use",
            usage={"input_tokens": 1200, "output_tokens": 340},
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        ToolResultTurnEvent(
            uuid=_node_uuid(0x22),
            tool_use_id=_TOOL_CALL_ID,
            tool_name="Bash",
            content="permission denied",
            is_error=True,
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        *(
            ToolResultTurnEvent.from_execution(
                ToolCall(id=_TOOL_CALL_ID, name=name, arguments={}),
                content,
                False,
                _SESSION,
                interrupted=True,
            ).model_copy(
                update={
                    "uuid": _node_uuid(uuid),
                    "created_at": _CREATED,
                    "request_id": _REQUEST,
                }
            )
            for uuid, name, content in (
                (0x41, "Bash", INTERRUPTED_RESULT),
                (
                    0x42,
                    "Write",
                    f"{INTERRUPTED_RESULT}\nCheck the file before retrying.",
                ),
            )
        ),
        # ---- state_change ----
        # 订阅快照（turn 在飞、全字段非 null）与主动历史刷新（空闲、无在飞投影）
        # 共用 `_SessionSnapshot` 投影，两帧是同一形状的两半真实分布。
        SyncSessionEvent(
            session_id=_SESSION,
            created_at=_CREATED,
            request_id=_REQUEST,
            messages=[
                serialize_message(
                    Message(
                        role="user",
                        content="hello from the fixture",
                        uuid=_node_uuid(0x10),
                        tool_success=False,
                    )
                ),
                *tool_history,
            ],
            # 未提交 assistant 投影走同一个 `serialize_message`——`uncommitted_message()`
            # 从不给这条 Message 赋 uuid，所以真帧是嵌套的 `"uuid": null`。
            uncommitted=serialize_message(
                Message(
                    role="assistant",
                    content_blocks=[TextBlock(text="partial answer")],
                )
            ),
            uncommitted_tools=[
                {
                    "tool_call_id": _TOOL_CALL_ID,
                    "tool_name": "Bash",
                    "args_fragment": '{"command":',
                }
            ],
            # 活跃链上的事实事件节点（`get_active_events` 的投影 = wire_dump）。
            events=[
                wire_dump(
                    DiffContentEvent(
                        uuid=_node_uuid(0x1A),
                        path="a.py",
                        old_text="old line\n",
                        new_text="new line\n",
                        old_start_line=10,
                        new_start_line=10,
                        tool_call_id=_TOOL_CALL_ID,
                        created_at=_CREATED,
                        request_id=_REQUEST,
                        session_id=_SESSION,
                    )
                )
            ],
            pending_user_messages=[
                PendingUserMessage(
                    origin_request_id=_REQUEST,
                    content="queued while the turn runs",
                    media=[_MEDIA],
                    sender="user",
                    origin_session_id=_SESSION,
                )
            ],
            status="working",
            turn_started_at=_CREATED_ISO,
            tool_execution_timings={
                _TOOL_CALL_ID: ToolExecutionTiming(
                    elapsed_ms=1200, running=False, timeout_secs=120.0
                )
            },
            agent=_agent_info(),
            name="contract session",
            draft="half-typed draft",
            usage=SessionUsage(
                user_messages=3,
                human_messages=2,
                llm_calls=4,
                tool_calls=5,
                turns=2,
                prompt_tokens=1200,
                completion_tokens=340,
                cached_tokens=900,
                llm_time_ms=5600,
                tool_time_ms=780,
            ),
        ),
        SessionHistoryRefreshedEvent(
            session_id=_SESSION,
            created_at=_CREATED,
            request_id=_REQUEST,
            messages=[
                serialize_message(
                    Message(
                        role="assistant",
                        content_blocks=[TextBlock(text="done")],
                        uuid=_node_uuid(0x12),
                    )
                ),
                *tool_history,
            ],
            uncommitted=None,
            uncommitted_tools=[],
            events=[],
            pending_user_messages=[],
            status="idle",
            turn_started_at=None,
            tool_execution_timings={},
            agent=_agent_info(),
            name="contract session",
            draft=None,
            usage=SessionUsage(
                user_messages=1,
                human_messages=1,
                llm_calls=1,
                tool_calls=0,
                turns=1,
                prompt_tokens=300,
                completion_tokens=40,
                cached_tokens=200,
                llm_time_ms=1200,
                tool_time_ms=0,
            ),
        ),
        InterruptedEvent(
            uuid=_node_uuid(0x18),
            dropped_request_ids=[_REQUEST],
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        CompactDoneEvent(
            uuid=_node_uuid(0x19),
            original_tokens=400000,
            compressed_tokens=12000,
            model="qwen4-max",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        SettingsChangedEvent(
            changed=["gateway.port", "providers.qoder.models"],
            restart_required=["gateway.port"],
            setup_mode_exited=True,
            fingerprint="fp-contract-1",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        SessionInitEvent(
            uuid=_node_uuid(0x23),
            tools=["Bash", "Read", "Edit"],
            model="qwen4-max",
            permission_mode="bypassPermissions",
            cwd="/tmp/contract-ws",
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        # ---- query_response ----
        ContextStatsEvent(
            message_count=12,
            total_tokens=3456,
            context_window_tokens=500000,
            system_prompt_parts=["base", "append"],
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
        BranchTargetsEvent(
            targets=[
                BranchTargetInfo(
                    uuid=_node_uuid(0x24),
                    content="hello from the fixture",
                    role="user",
                ),
                BranchTargetInfo(
                    uuid=_node_uuid(0x25),
                    content="another rewind point",
                    role="assistant",
                ),
            ],
            created_at=_CREATED,
            request_id=_REQUEST,
            session_id=_SESSION,
        ),
    ]
    return [json.dumps(wire_dump(event)) for event in events]


def _agent_info() -> AgentInfo:
    """全字段非 null 的 `AgentInfo`（快照的 `agent` 键）。"""
    return AgentInfo(
        model_name="qwen4-max",
        model_id="qmodel_latest",
        system_prompt="You are wing.",
        tools=["Bash", "Read", "Edit"],
        skills=["pdf-tools"],
        rules=["AGENTS.md"],
        workspace="/tmp/contract-ws",
        provider_name="qoder",
        model_display_name="Qwen4-Max",
    )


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


def dream_frames() -> list[str]:
    from wing.aside import PURPOSE_DREAM

    class EventMetadata(TypedDict):
        created_at: datetime
        request_id: str
        session_id: str

    meta: EventMetadata = {
        "created_at": _CREATED,
        "request_id": "req-contract-dream",
        "session_id": _SESSION,
    }
    return [
        json.dumps(wire_dump(event))
        for event in (
            AsideStartedEvent(purpose=PURPOSE_DREAM, **meta),
            AsideDeltaEvent(
                purpose=PURPOSE_DREAM, kind=ASIDE_DELTA_TEXT, content="[]", **meta
            ),
            AsideDoneEvent(
                purpose=PURPOSE_DREAM, content="[]", model="qwen4-max", **meta
            ),
            AsideFailedEvent(
                purpose=PURPOSE_DREAM, message="model returned no text", **meta
            ),
        )
    ]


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


def session_status_payload() -> dict[str, str]:
    """`GET /api/session/status` 的 200 响应体（真实路由 + 真实 `response_model`）。

    数据源替身只给 `require_session` 要查的那**一个**会话对象（4 个属性）——
    路由自己不做任何投影，所以响应形状就是 `SessionStatusResponse` 的序列化。

    **每个字段都取非默认值**：`last_turn_*` 带 `#[serde(default)]`（缺省 = `None`
    语义合法），Python 侧改名 / 改类型会让它们静默落回 `None` 而测试全绿——全默认的
    样本挡不住这件事；`status` 在两端都是**必填**（改名 / 改类型在解码处就红）。
    `last_turn_end` 用 naive 本地 ISO 字面量（仓库 wire 口径，与 `created_at` /
    `last_interaction` 同款），全 ASCII。
    """
    session = SimpleNamespace(
        session_id=_SESSION,
        status="idle",
        last_turn_end=_TURN_END_ISO,
        last_turn_subtype="error_during_execution",
    )

    def get_session(session_id: str) -> SimpleNamespace:
        assert session_id == _SESSION, session_id
        return session

    server = SimpleNamespace(runtime=SimpleNamespace(get_session=get_session))
    app = FastAPI()
    app.state.server = server
    app.include_router(session_router)
    resp = TestClient(app).get("/api/session/status", params={"session_id": _SESSION})
    assert resp.status_code == 200, resp.text
    return {"status_response": resp.content.decode()}


def _create_route_client() -> TestClient:
    """只替身 `runtime.create_session` 的最小 app——`/api/session/create` 走**真路由**的
    `response_model` 渲染链（路由级 exclude_* / by_alias 漂移会改 body）。"""
    session = SimpleNamespace(
        session_id=_SESSION,
        template_name="default",
        session_workspace="/tmp/contract-ws",
        parent_session_id=None,
        session_name=_CREATE_TITLE,
        store=SimpleNamespace(name="file"),
    )
    server = SimpleNamespace(
        runtime=SimpleNamespace(create_session=lambda **kwargs: session),
    )
    app = FastAPI()
    app.state.server = server
    app.include_router(session_router)
    return TestClient(app)


def create_response_payload() -> dict[str, str]:
    """`POST /api/session/create` 的 200 响应体（真路由真实序列化）。

    `title` **必须是非 null 样本**：那个镜像带 `#[serde(default)]`，Python 侧改名 /
    改类型会让 Rust 静默落回 `None`（"网关没记录标题"）而测试全绿。响应里没有时间戳
    之类的非确定字段（`CreateSessionResponse` 只有 id / 模板 / workspace / backend /
    父 id / 标题），所以这份样本逐字节确定。
    """
    client = _create_route_client()
    created = client.post("/api/session/create", json={"title": _CREATE_TITLE})
    assert created.status_code == 200, created.text
    return {"create_response": created.content.decode()}


def memory_settings_node_payload() -> str:
    from wing.config import build_catalog
    from wing.gateway.projection import build_settings_node

    memory = next(node for node in build_catalog().children if node.key == "memory")
    return build_settings_node(memory).model_dump_json(indent=2) + "\n"


def memory_payloads() -> dict[str, object]:
    summary = "归档优先读 history.jsonl"
    content = "Read the plain history first.\n    Preserve indentation.\n"
    created = Receipt(id=418, source="explicit", ts=f"{_CREATED_ISO}Z")
    origin = {
        "session_id": _SESSION,
        "model_name": "model-a",
        "workspace": "/tmp/fixture",
    }
    dream = Receipt(
        id=1842,
        source="dream",
        ts=f"{_CREATED_ISO}Z",
        updated_at=f"{_INTERACTED_ISO}Z",
        message_uuid=_node_uuid(0x28),
        **origin,
    )
    trace = Receipt(
        id=9_007_199_254_740_993,
        source="trace",
        ts=f"{_INTERACTED_ISO}+08:00",
        session_id=_OTHER_SESSION,
        message_uuid=_node_uuid(0x29),
    )
    warning = "History indexing is still catching up."
    requests = {
        "create_human": MemoryCreateRequest(summary=summary, content=content),
        "create_agent": MemoryCreateRequest.model_validate(
            {"summary": summary, "content": content, "origin": origin}
        ),
        "create_agent_without_workspace": MemoryCreateRequest.model_validate(
            {
                "summary": summary,
                "content": content,
                "origin": {"session_id": _SESSION, "model_name": "model-a"},
            }
        ),
        "list_default": MemoryListRequest(),
        "list_filtered": MemoryListRequest(
            sources=["explicit", "dream"],
            workspace="/tmp/fixture",
            limit=1,
            offset=100,
        ),
        "search_text": MemorySearchRequest(text="归档"),
        "search_filtered": MemorySearchRequest(
            text="history.jsonl",
            sources=["trace"],
            session_id=_OTHER_SESSION,
            model_name="model-a",
            message_uuid=trace.message_uuid,
            since=f"{_CREATED_ISO}+08:00",
            until=f"{_INTERACTED_ISO}+08:00",
            limit=2,
            offset=0,
        ),
        "update_summary": MemoryUpdateRequest(summary=summary),
        "update_content": MemoryUpdateRequest(content=content),
    }
    explicit_hit = Hit(**created.model_dump(), summary=summary)
    dream_hit = Hit(**dream.model_dump(), summary="Check the gzip archive")
    trace_hit = Hit(**trace.model_dump(), summary="Bash · failed · gzip")
    payloads: dict[str, object] = {
        key: body.model_dump(mode="json", exclude_unset=True)
        for key, body in requests.items()
    }
    memory = SimpleNamespace(
        create=AsyncMock(),
        browse=AsyncMock(),
        get=AsyncMock(),
        update=AsyncMock(),
        delete=AsyncMock(),
    )
    runtime = SimpleNamespace(memory=memory)
    app = FastAPI()
    app.state.server = SimpleNamespace(runtime=runtime)
    app.include_router(memory_router)
    client = TestClient(app, follow_redirects=False)

    def capture(
        method: str, path: str, status: int, request: str | None = None
    ) -> object:
        response = client.request(
            method,
            f"/api/memory{path}",
            json=payloads[request] if request is not None else None,
        )
        assert response.status_code == status, response.text
        return response.json()

    memory.create.return_value = created
    payloads["created_human"] = capture("POST", "", 201, "create_human")
    memory.create.return_value = Receipt(
        id=419, source="explicit", ts=created.ts, **origin
    )
    payloads["created_agent"] = capture("POST", "", 201, "create_agent")
    memory.create.return_value = memory.create.return_value.model_copy(
        update={"workspace": None}
    )
    capture("POST", "", 201, "create_agent_without_workspace")

    memory.browse.return_value = Page(items=[])
    payloads["empty_page"] = capture("POST", "/list", 200, "list_default")
    memory.browse.return_value = Page(items=[], warnings=[warning])
    payloads["warned_empty_page"] = capture("POST", "/search", 200, "search_filtered")
    memory.browse.return_value = Page(items=[dream_hit], next_offset=101)
    payloads["list_page"] = capture("POST", "/list", 200, "list_filtered")
    memory.browse.return_value = Page(
        items=[explicit_hit, dream_hit, trace_hit], warnings=[warning]
    )
    payloads["search_page"] = capture("POST", "/search", 200, "search_text")

    memory.get.return_value = Detail(**explicit_hit.model_dump(), content=content)
    payloads["explicit_detail"] = capture("GET", f"/{created.id}", 200)
    trace_detail = Detail(
        **trace.model_dump(),
        content="Bash · failed\n$ gzip -t history.jsonl.gz",
        segment=2,
        warnings=[warning],
    )
    for key, value in (
        ("trace_detail", trace.ts),
        ("trace_local_time_detail", _INTERACTED_ISO),
        ("trace_unknown_time_detail", None),
    ):
        memory.get.return_value = trace_detail.model_copy(update={"ts": value})
        payloads[key] = capture("GET", f"/{trace.id}", 200)
    memory.update.return_value = dream
    capture("PATCH", f"/{dream.id}", 200, "update_summary")
    payloads["updated_dream"] = capture("PATCH", f"/{dream.id}", 200, "update_content")
    memory.delete.return_value = created.id
    payloads["deleted"] = capture("DELETE", f"/{created.id}", 200)

    kernel = Mock(spec=MemoryKernel)
    runtime.memory = MemoryService(kernel)
    kernel.get.return_value = None
    kernel.trace_state.return_value = TraceState(False, False)
    payloads["not_found"] = capture("GET", f"/{created.id}", 404)
    kernel.trace_state.return_value = TraceState(True, True)
    payloads["not_found_with_paused_trace"] = capture("GET", f"/{trace.id}", 404)
    kernel.update.side_effect = MemoryTraceReadOnly
    payloads["trace_read_only"] = capture(
        "PATCH", f"/{trace.id}", 409, "update_content"
    )
    for key, error, status in (
        ("busy", MemoryBusy, 503),
        ("schema_error", MemorySchemaError, 503),
        ("write_unconfirmed", MemoryWriteUnconfirmed, 503),
        ("timed_out", TimeoutError, 504),
        ("unavailable", MemoryUnavailable, 503),
    ):
        kernel.create.side_effect = error
        payloads[key] = capture("POST", "", status, "create_human")
    return payloads


@pytest.mark.parametrize(
    "model, body, field",
    [
        (MemoryCreateRequest, {"summary": 1, "content": "text"}, "summary"),
        (MemoryCreateRequest, {"summary": "note", "content": None}, "content"),
        (
            MemoryCreateRequest,
            {"summary": "note", "content": "text", "origin": None},
            "origin",
        ),
        (
            MemoryCreateRequest,
            {"summary": "note", "content": "text", "source": "trace"},
            "source",
        ),
        (MemoryListRequest, {"id": 3}, "id"),
        (MemoryListRequest, {"text": "note"}, "text"),
        (MemoryListRequest, {"limit": None}, "limit"),
        (MemoryListRequest, {"limit": "5"}, "limit"),
        (MemoryListRequest, {"limit": True}, "limit"),
        (MemoryListRequest, {"limit": 5.0}, "limit"),
        (MemoryListRequest, {"offset": False}, "offset"),
        (MemoryListRequest, {"sources": "trace"}, "sources"),
        (MemoryListRequest, {"sources": [1]}, "sources"),
        (MemoryListRequest, {"workspace": None}, "workspace"),
        (MemorySearchRequest, {}, "text"),
        (MemorySearchRequest, {"text": None}, "text"),
        (MemorySearchRequest, {"text": []}, "text"),
        (MemoryUpdateRequest, {"content": None}, "content"),
        (MemoryUpdateRequest, {"id": 3}, "id"),
    ],
)
def test_memory_request_shape_is_strict(model, body, field) -> None:
    with pytest.raises(ValidationError) as exc:
        model.model_validate(body)
    assert exc.value.errors()[0]["loc"][0] == field


@pytest.mark.parametrize(
    "origin",
    [
        {"session_id": _SESSION},
        {"session_id": _SESSION, "model_name": 1},
        {"session_id": _SESSION, "model_name": "model-a", "workspace": None},
        {"session_id": _SESSION, "model_name": "model-a", "source": "trace"},
    ],
)
def test_memory_origin_is_strict(origin: dict[str, object]) -> None:
    with pytest.raises(ValidationError):
        MemoryCreateRequest.model_validate(
            {"summary": "note", "content": "text", "origin": origin}
        )


def test_memory_schema_describes_omission_without_null() -> None:
    for model, required in (
        (MemoryCreateRequest, {"summary", "content"}),
        (MemoryListRequest, set()),
        (MemorySearchRequest, {"text"}),
        (MemoryUpdateRequest, set()),
    ):
        schema = model.model_json_schema()
        assert set(schema.get("required", [])) == required
        assert '"type": "null"' not in json.dumps(schema)
        assert '"default"' not in json.dumps(schema)
    assert MemoryListRequest().model_dump(exclude_unset=True) == {}


def test_memory_business_validation_belongs_to_service() -> None:
    assert MemoryCreateRequest(summary="", content="").origin is None
    assert MemoryListRequest(limit=0).limit == 0
    assert MemoryListRequest(sources=["unknown"]).sources == ["unknown"]
    assert (
        MemorySearchRequest(text="", limit=DEFAULT_LIMIT + 100).limit
        == DEFAULT_LIMIT + 100
    )
    assert MemoryUpdateRequest().model_dump(exclude_unset=True) == {}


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
        INFO_FIXTURE: _render(session_info_payloads()),
        STATUS_FIXTURE: _render(session_status_payload()),
        CREATE_FIXTURE: _render(create_response_payload()),
        MEMORY_FIXTURE: _render(memory_payloads()),
        EVENTS_FIXTURE: _render_jsonl(event_frames()),
        MEMORY_SETTINGS_FIXTURE: memory_settings_node_payload(),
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


def test_info_response_carries_non_null_last_turn_and_a_legacy_null() -> None:
    """值形态纪律：``last_turn_*`` / ``usage`` / ``tag_meta`` / ``skills_info`` /
    ``system_prompt`` 都必须有非 null 样本，legacy 行保留「还没收口过」的 null 形态。

    这两个字段是 #230（2026-10-16）加的：活跃行的非 null 样本缺了，「Python 一直在发、
    Rust 从来没镜像」就会继续无人知道（今天就是）。
    """
    payloads = session_info_payloads()
    active = json.loads(payloads["info_response"])
    legacy = json.loads(payloads["info_response_legacy"])
    for key in (
        "last_turn_end",
        "last_turn_subtype",
        "usage",
        "tag_meta",
        "skills_info",
        "system_prompt",
    ):
        assert active[key] is not None, (
            f"/api/session/info 必须带非 null 的 {key} 样本（恒 null 会掩盖类型分歧）"
        )
    _assert_naive(active["last_turn_end"], "SessionInfoResponse.last_turn_end")
    assert active["last_turn_end"] == _TURN_END_ISO
    # 非默认值：success 是「默认」那一档，error_* 才是这条门禁存在的理由。
    assert active["last_turn_subtype"] == "error_during_execution"
    assert active["usage"]["prompt_tokens"] > 0
    assert active["tag_meta"]["pin"]["added_at"] == _TAGGED_ISO
    assert legacy["last_turn_end"] is None
    assert legacy["last_turn_subtype"] is None


def test_session_status_wire_shape_is_the_four_light_fields() -> None:
    """轻量端点的 wire 形状：**恰好** 4 个键 + `last_turn_*` 非 null + naive ISO。

    键集断言是「轻量」这件事本身的门禁：谁把 `system_prompt` / `context_stats`
    之类的快照字段加回来，`/api/session/info` 那 130 s 的账就跟着回来了。
    """
    body = json.loads(session_status_payload()["status_response"])
    assert set(body) == {
        "session_id",
        "status",
        "last_turn_end",
        "last_turn_subtype",
    }, sorted(body)
    assert body["session_id"] == _SESSION
    assert body["status"] == "idle"
    assert body["last_turn_subtype"] == "error_during_execution"
    assert body["last_turn_end"] == _TURN_END_ISO
    _assert_naive(body["last_turn_end"], "SessionStatusResponse.last_turn_end")


def test_create_response_carries_a_non_null_title() -> None:
    """值形态纪律：创建响应的 ``title`` 必须是**非 null** 样本。

    那个镜像带 ``#[serde(default)]``：恒 null 的样本挡不住"Python 改名 / 改类型 →
    Rust 静默回落 None"，而 None 在调用方眼里正是"网关没记录标题"。
    """
    body = json.loads(create_response_payload()["create_response"])
    assert body["title"] == _CREATE_TITLE, body
    assert body["session_id"] == _SESSION
    assert body["backend"] == "file"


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


#: 网关唯一不下发的事件类型：`gateway/server.py:606` 的 `_on_event` 直接 `return`
#: （进程内的 stop-reason 信号，随 usage 帧走，永不上线）。
_NEVER_BROADCAST: frozenset[str] = frozenset({"llm_call_finished"})
#: 连接作用域的列表更新：不在 `EVENT_TYPES` 里（无事件元数据、无 session 归属）。
_LIST_FRAME_TYPES: frozenset[str] = frozenset(
    {"session_list_changed", "session_list_reset"}
)


def test_every_broadcast_event_type_has_a_fixture_frame() -> None:
    """门禁的覆盖面本身是门禁：fixture 的 type 集合与可广播事件类型集合互相包含。

    双向写——`broadcast ⊆ fixture` 挡住「新增事件类型不补帧」，`fixture ⊆ broadcast
    ∪ 列表帧` 挡住「事件类型删了帧还留着」（陈旧帧会让往返断言守着一个网关不再发的
    形状）。这是本门禁不会因为「下次只补了一半」而悄悄变窄的那一半。
    """
    fixture_types = {
        json.loads(line)["type"] for line in EVENTS_FIXTURE.read_text().splitlines()
    }
    broadcast = set(EVENT_TYPES) - _NEVER_BROADCAST
    missing = broadcast - fixture_types
    assert not missing, (
        f"这些可广播事件类型没有契约帧：{sorted(missing)}——"
        "在 event_frames() / remaining_event_frames() 里补一帧真实序列化并重新生成"
    )
    stale = fixture_types - broadcast - _LIST_FRAME_TYPES
    assert not stale, f"fixture 里有网关不再广播的事件类型：{sorted(stale)}"


if __name__ == "__main__":
    with _utc_wire_clock():
        API_FIXTURE.write_text(_render(session_list_payloads()))
        ASIDE_FIXTURE.write_text(_render(aside_response_payload()))
        INFO_FIXTURE.write_text(_render(session_info_payloads()))
        STATUS_FIXTURE.write_text(_render(session_status_payload()))
        CREATE_FIXTURE.write_text(_render(create_response_payload()))
        MEMORY_FIXTURE.write_text(_render(memory_payloads()))
        EVENTS_FIXTURE.write_text(_render_jsonl(event_frames()))
        RECOVERY_FIXTURE.write_text(_render_jsonl(recovery_frames()))
    print(f"wrote {API_FIXTURE}")
    print(f"wrote {ASIDE_FIXTURE}")
    print(f"wrote {INFO_FIXTURE}")
    print(f"wrote {STATUS_FIXTURE}")
    print(f"wrote {CREATE_FIXTURE}")
    print(f"wrote {MEMORY_FIXTURE}")
    print(f"wrote {EVENTS_FIXTURE}")
    print(f"wrote {RECOVERY_FIXTURE}")
    MEMORY_SETTINGS_FIXTURE.write_text(memory_settings_node_payload(), encoding="utf-8")
    print(f"wrote {MEMORY_SETTINGS_FIXTURE}")
