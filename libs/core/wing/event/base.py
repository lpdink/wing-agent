# wing/event/base.py — 基类、辅助 Schema、路由目标、通用系统事件

"""
WingEvent 基类与基础设施。

所有事件均继承 WingEvent 基类，通过 type 字段区分。
EventTarget 由 EventBus emit 时注入，Gateway 据此转发。
"""

from __future__ import annotations

import uuid
from datetime import datetime
from typing import ClassVar, Literal

from pydantic import BaseModel, Field, PrivateAttr

from wing.schema import ChainNode

# 线格式刻意复用持久 schema 的记录类型：tag_meta 的"值对象"在存储与协议里是
# 同一个事实（改它 = 同时改 metadata.json 与 HTTP 响应），复制一份只会漂移。
# 分层允许（L2 同层），且 store 不认识事件层，无环。
from wing.store import TagMeta


# ============================================================
# 路由目标 — EventBus emit 时注入，Gateway 据此转发
# ============================================================


class EventTarget(BaseModel):
    """事件路由目标，由 EventBus.emit() 根据路由表计算并注入到事件中。

    scope:
      - "global"：发给所有 ws（如配置变更、全局通知）
      - "session"：发给订阅了该 session_id 的所有 client（EventBus 内部转换为 "client" + client_ids）
      - "client"：发给指定 client_ids 的 ws（投递者直接指定）

    投递者设置 scope="session" + event.session_id → EventBus 查路由表 →
    计算出 client_ids → 输出 scope="client" + client_ids 供 Gateway 转发。
    收件人按客户端进入路由表的次序排列。退订最后一个会话时移出表，下次订阅时重新入表。

    Gateway 只看到 "global" 或 "client" + client_ids，不感知 session_id。
    """

    scope: Literal["global", "session", "client"]
    client_ids: list[str] = Field(default_factory=list)


# ============================================================
# 辅助 Schema — 需要复用的结构化字段
# ============================================================


# Session 运行时状态（后端为唯一事实源）：inactive（在磁盘、未 resume）/ idle（已 resume、空闲）/
# working（正在处理 turn）/ waiting（有工具阻塞在 feedback waiter，等待用户反馈）。
SessionStatus = Literal["inactive", "idle", "working", "waiting"]

#: 「还会再产生轮次」的状态（``idle`` 已收口、``inactive`` 不在内存）。
#: 值域与 ``SessionStatus`` 同处声明：判「它还会不会再动」的地方共用这一份，不各写一份字面量。
BUSY_STATES: frozenset[SessionStatus] = frozenset({"working", "waiting"})


class SessionInfo(BaseModel):
    """用于会话列表/详情中的 session 摘要信息。

    tags：会话级结构化标签（``metadata.tags`` 的投影；插入序，无标签为空
    列表）。列表端点携带它是"标签过滤"这类跨会话能力的素材。
    tag_meta：每个标签的记录（``metadata.tag_meta`` 的投影；键集 ⊆ ``tags``，
    无记录为空字典）——当前只有 ``added_at`` 打标时间（本地 naive ISO），
    前端据此做「后 pin 的排在更前面」这类**前端语义**的排序。

    created_at：创建时刻（本地 naive ISO，无时区偏移，与 ``last_interaction``
    同口径）。来自 ``metadata.creation.created_at``；无创建记录的会话为 None。
    客户端按不透明可选字符串携带（零消费），不做时间解析。

    model_id / model_name / provider_name / model_display_name：会话的生效模型
    四件套（口径与 ``/api/session/info`` / :class:`AgentInfo` 一致）。列表带上它
    是「跨会话选一个接着干」这类能力的素材——用户先看列表就知道每个会话在跑
    什么模型，不必逐会话拉 info（N+1）。未加载的会话按 resume 链解析盘上记录
    （见 ``wing.session.model_binding``）：解析不到的降级路径下各字段为 None /
    缺省，展示层自行回落（展示名 → 调用名 → 引用词）。身份仍是 ``model_id``，
    展示名只是素材。

    parent_session_id：创建者会话 id（血缘：谁创建了我）。根会话（用户直接创建）为 None。
    **弱引用**：不保证父会话当前可解析（幽灵父由展示层降级为根），也不参与任何门禁。

    last_turn_end / last_turn_subtype：最近一次收口轮次的结束时刻（本地 naive
    ISO）与该轮 subtype（``success`` / ``error_during_execution`` /
    ``error_max_turns``）。来自 ``metadata``（**冷读磁盘**）——未加载 / 已逐出的
    会话同样有值，这是「已完成」收件箱跨设备、跨重启的事实源。还没有收口过的
    会话为 None（永不伪装成已完成）；中断不写字段（见
    ``SessionMetadata.last_turn_end``）。
    """

    id: str
    name: str | None = None
    created_at: datetime | None = None
    template_name: str | None = None
    workspace: str | None = None
    parent_session_id: str | None = None
    last_interaction: str | None = None
    last_turn_end: str | None = None
    last_turn_subtype: str | None = None
    status: SessionStatus = "inactive"
    tags: list[str] = Field(default_factory=list)
    tag_meta: dict[str, TagMeta] = Field(default_factory=dict)
    model_id: str | None = None
    model_name: str | None = None
    provider_name: str | None = None
    model_display_name: str | None = None


class AgentInfo(BaseModel):
    """创建 agent 的完整配置，用于 Activate 时前端恢复 UI 状态。

    skills/rules 携带的是**已加载**的技能名/规则文件路径（非配置 pattern），
    前端据此渲染加载概览（如 "loaded N skills, M rules"）；
    配置 pattern 等细节经 /skills 按需拉取（SessionInfo.skills_info）。

    model_id 是模型的**引用词**（∈ 配置声明的 id 空间）——一切请求 / 协议 /
    metadata 引用它；未命中时任何修改动作都必须报错而非回落。降级路径下可为
    None（记录里的 id 已从配置删除，且调用名也不在声明中）。

    model_name / provider_name 是**运行期事实**（同源同刻）：model_name 是发给
    上游的调用名（也是前端展示的回落素材），provider_name 是承载它的 provider
    （展示分组维度）。provider 不再是引用词——同名模型跨 provider 时前端以
    model_id 消歧。

    model_display_name 是 model_name 在配置声明里的展示名（前端展示层的
    唯一素材；未声明 / 空串 = None，前端回落 model_name）。展示名不是身份：
    任何匹配 / 变更仍以 model_id 为准。
    """

    model_name: str
    model_id: str | None = None
    system_prompt: str | None = None
    tools: list[str] = Field(default_factory=list)
    skills: list[str] = Field(default_factory=list)
    rules: list[str] = Field(default_factory=list)
    workspace: str | None = None
    provider_name: str | None = None
    model_display_name: str | None = None


class CommandInfo(BaseModel):
    """魔术命令元信息，用于 HTTP GET /api/commands 端点。"""

    name: str
    aliases: list[str] = Field(default_factory=list)
    description: str = ""
    params: str = ""


# ============================================================
# Session stream recovery metadata
# ============================================================


class StreamCursor(BaseModel):
    """Opaque position in one gateway/session/generation stream."""

    epoch: str = Field(min_length=1)
    session_id: str = Field(min_length=1)
    generation: int = Field(ge=0)
    seq: int = Field(ge=0)


# ============================================================
# 基类
# ============================================================


class WingEvent(ChainNode):
    """所有事件的基类。

    事件与 Message 共享链拓扑（ChainNode：uuid/parent_uuid），可混合进入
    TrackedList 活跃链——history.jsonl 的记录级判别靠 role 字段
    （Message 的 role ∈ user/assistant/tool/system，事件恒为 "event"）。

    - created_at：本地 naive datetime（``datetime.now()``，无时区偏移），人类可读，
      前端可反序列化。序列化为无偏移的 ISO 串，与 ``last_interaction`` 同一时间口径。
    - type：子类必须覆盖为 Literal 字面量。
    - session_id：可选，某些事件在 session 创建前没有关联 session。
    - request_id：始终存在（自动生成 UUID），前端请求可覆写。
                  即使不是 RPC 响应，也始终存在，方便日志串联。
    - target：EventTarget，由 EventBus emit 时注入，Gateway 据此转发。
              传输路由元数据，不落盘（落盘记录在序列化时剥离）。
    - persist：是否持久化进 history.jsonl。ClassVar——不是 pydantic 字段，
      因此绝不进序列化（无 `Field(exclude=True)` 被子类重声明击穿的陷阱）。
      判据两条同时成立：**是事实**（读回来仍成立，非一次性信号）**且无
      Message 孪生**。true —— 完整产生时即时落盘进链（diff/ask/interrupted
      等权威记录）；false —— 只广播，不落盘、不缓冲（流式 delta 等瞬态内容
      由轮提交的 Message 记录承载，未提交内容由 accumulator 投影取得）。
      基类默认 True；需要不落盘的子类声明 `persist: ClassVar[bool] = False`。
      约束：ClassVar 不能按实例覆盖——全仓库无运行时 `persist=` 赋值/构造
      传参（已 grep 确认），代价今天为零；将来若需按实例覆盖，改回字段并在
      wire_dump / _to_record 显式排除。
    - disk_exclude：落盘记录排除的字段名（wire 帧与直播仍携带）。用于
      `result` 这类"只服务直播、落盘即孪生"的字段。ClassVar，不进序列化。
    """

    role: Literal["event"] = "event"
    created_at: datetime = Field(default_factory=lambda: datetime.now())
    type: str
    session_id: str | None = None
    request_id: str = Field(default_factory=lambda: uuid.uuid4().hex)
    target: EventTarget | None = None
    cursor: StreamCursor | None = None
    baseline_cursor: StreamCursor | None = None
    bootstrap_id: str | None = None
    fallback_reason: str | None = None
    _wire_payload: str | None = PrivateAttr(default=None)
    persist: ClassVar[bool] = True
    disk_exclude: ClassVar[frozenset[str]] = frozenset()


# ============================================================
# 通用系统事件
# ============================================================


class ErrorEvent(WingEvent):
    """错误事件，替代分散的 status_code 字段。

    成功事件不携带 status_code，失败事件走 ErrorEvent。
    SDK 的主 Promise 只由业务事件 resolve，由 ErrorEvent reject。
    """

    type: Literal["error"] = "error"
    status_code: int = 500
    message: str = ""
    error_code: str | None = None
    detail: str | None = None


class DeliveredEvent(WingEvent):
    """表示某个请求已被后端接受并投递到 agent / handler。

    所有 sendMessage / sendSteer 调用，后端都会立即回复此事件。
    SDK 的 Promise 解析策略：
    - sendMessage / sendSteer：DeliveredEvent resolve 主 Promise（仅确认送达）。
    - magic command：DeliveredEvent 仅表示送达，主 Promise 由后续特定事件 resolve。
    - ErrorEvent：reject 主 Promise。

    时序契约：**输入校验（空正文、UTF-8、媒体引用、``request_id``、waiter 准入、
    发送方 id、命令展开）与已知状态（会话正在拆解）都在本事件之前** —— 被拒的输入
    只有 ``error``（同一 ``request_id``），不会有 ``delivered``；同一个 ``request_id``
    不会两者兼得。``delivered`` 之后仍可能到来的失败只剩 I/O 失败（元数据落盘 /
    审计写入），别再往里加会在 ack 之后才失败的校验。
    """

    type: Literal["delivered"] = "delivered"
    persist: ClassVar[bool] = False


class NoticeEvent(WingEvent):
    """一次性通知——提醒，不表示错误、不表示 turn 结束。

    与 ErrorEvent 的语义边界：ErrorEvent 是「真错误」（前端据此终结 turn、
    渲染错误单元、必要时终端通知）；NoticeEvent 只提醒（如"LLM 调用失败，
    N 秒后重试"），turn 仍在进行，前端 MUST NOT 终结它。因此重试通知不再
    复用 ErrorEvent——那会让前端把"会自愈的重试"误判为"这一轮已经结束"。

    不落盘（persist=False）：一次性信号，读回来不再成立，也无 Message 孪生
    可能承载它；广播完即弃，不进 history.jsonl、不进 resume 重放。

    字段只服务展示；需要持久化的业务事实一律走别的（落盘）事件。
    """

    type: Literal["notice"] = "notice"
    persist: ClassVar[bool] = False
    level: Literal["info", "warning", "error"] = "info"
    message: str = ""
    # 廉价结构化字段（重试通知用；其它通知可留空）
    attempt: int | None = None
    max_attempts: int | None = None
    retry_in_s: float | None = None
