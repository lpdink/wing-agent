# wing/gateway/routes/session.py — Session HTTP 端点

"""Session 管理的 HTTP 端点。

Route handler 只做：参数验证 → 调 Runtime → 构造 HTTP 响应。
异常映射：LookupError → 404, ValueError → 400, RuntimeError → 400/500。
归档例外：SessionArchivedError **不是** LookupError（可行动的存在性结论），由
app 级 handler 单独映射 404 + error="session_archived"，提示"先恢复再使用"。
"""

from __future__ import annotations

import asyncio
import uuid
import weakref

from fastapi import APIRouter, Depends, HTTPException, Query, Request, Response
from starlette.websockets import WebSocket

from typing import TYPE_CHECKING, get_args

from wing.gateway.protocol import (
    ArchiveRequest,
    ArchiveResponse,
    ArchivedSessionsResponse,
    AsideRequest,
    AsideResponse,
    AsideUsage,
    BranchesResponse,
    CompactRequest,
    CompactResponse,
    CreateSessionRequest,
    CreateSessionResponse,
    FileUploadResponse,
    ForkSessionRequest,
    ForkSessionResponse,
    InterruptRequest,
    MediaUploadResponse,
    OkResponse,
    ReleaseRequest,
    ReleaseResponse,
    ResumeSessionRequest,
    ResumeSessionResponse,
    RewindRequest,
    RewindResponse,
    SendMessageRequest,
    SendMessageResponse,
    SessionCacheResponse,
    SessionFindResponse,
    SessionGetResponse,
    SessionInfoResponse,
    SessionListResponse,
    SessionListSnapshot,
    SessionListSubscriptionRequest,
    SubscribeRequest,
    TagSessionRequest,
    TagSessionResponse,
    UnsubscribeRequest,
    UpdateSessionRequest,
    UpdateSessionResponse,
)
from wing.gateway.projection import build_session_branches, build_session_info
from wing.gateway.routes._common import (
    require_client_id,
    get_server,
    preflight_body_size,
    require_session,
    require_session_state,
)
from wing.common.utils import InvalidInputError, validate_session_id
from wing.common.logger import log
from wing.config import get_config
from wing.context import CompactionAborted, record_manual_compaction_failure
from wing.event import SessionStatus
from wing.media import file_too_large_message, sniff_image_mime, too_large_message
from wing.agent import SessionBusyError
from wing.aside import AsideInterrupted
from wing.store import HistoryWriteUncertain
from wing.request_context import session_context
from wing.session import SessionNotFound
from wing.session.find import MAX_QUERY_CHARS
from wing.session.tags import validate_tag
from wing.store.names import validate_file_name
from wing.telemetry.registry import registry

if TYPE_CHECKING:
    from wing.gateway.server import GatewayServer

router = APIRouter(tags=["session"])
_media_uploads = registry.counter(
    "wing_media_uploads_total", "Successful media uploads"
)
_media_upload_bytes = registry.counter(
    "wing_media_upload_bytes_total", "Bytes accepted in successful media uploads"
)


# ============================================================
# 依赖注入（``X-Client-Id`` 见 ``routes/_common.py``）
# ============================================================


# ============================================================
# Session 生命周期
# ============================================================


@router.post(
    "/api/session/create",
    response_model=CreateSessionResponse,
    summary="创建新 session",
)
async def create_session(
    body: CreateSessionRequest,
    request: Request,
) -> CreateSessionResponse:
    server = get_server(request)
    try:
        session = server.runtime.create_session(
            template_name=body.template_name,
            workspace=body.workspace,
            agent_override=body.agent,
            backend=body.backend,
            tags=body.tags,
            session_id=body.session_id,
            parent_session_id=body.parent_session_id,
            thinking=body.thinking,
        )
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    return CreateSessionResponse(
        session_id=session.session_id,
        template_name=session.template_name or "",
        workspace=session.session_workspace,
        backend=session.store.name,
        parent_session_id=session.parent_session_id,
    )


@router.post(
    "/api/session/resume",
    response_model=ResumeSessionResponse,
    summary="恢复已有 session",
)
async def resume_session(
    body: ResumeSessionRequest,
    request: Request,
) -> ResumeSessionResponse:
    """恢复既有会话；可选 `agent` 覆盖只应用 model/provider/effort/tools 子集。

    覆盖的参数校验不过（工具引用无法解析）→ 400；会话不存在 → 404。
    """
    server = get_server(request)
    try:
        session = server.runtime.resume_session(
            body.session_id, agent_override=body.agent
        )
    except LookupError:
        raise HTTPException(status_code=404, detail="session not found")
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    return ResumeSessionResponse(
        session_id=session.session_id,
        template_name=session.template_name,
        workspace=session.session_workspace,
    )


@router.post(
    "/api/session/fork",
    response_model=ForkSessionResponse,
    summary="分叉 session",
)
async def fork_session(
    body: ForkSessionRequest,
    request: Request,
) -> ForkSessionResponse:
    server = get_server(request)
    try:
        new_session, draft = server.runtime.fork_session(
            source_session_id=body.source_session_id,
            target_uuid=body.target_uuid,
        )
    except LookupError:
        raise HTTPException(status_code=404, detail="session or uuid not found")
    return ForkSessionResponse(
        session_id=new_session.session_id,
        draft=draft,
    )


# ============================================================
# 订阅管理
# ============================================================


@router.post(
    "/api/session/subscribe",
    response_model=OkResponse,
    summary="订阅 session 事件",
)
async def subscribe(
    body: SubscribeRequest,
    request: Request,
    x_client_id: str = Depends(require_client_id),
) -> OkResponse:
    server = get_server(request)
    if x_client_id not in server.clients:
        raise HTTPException(status_code=400, detail="client not connected")
    try:
        server.runtime.subscribe(x_client_id, body.session_id, replay=body.replay)
    except LookupError:
        raise HTTPException(status_code=404, detail="session not found")
    return OkResponse()


@router.post(
    "/api/session/unsubscribe",
    response_model=OkResponse,
    summary="取消订阅 session 事件",
)
async def unsubscribe(
    body: UnsubscribeRequest,
    request: Request,
    x_client_id: str = Depends(require_client_id),
) -> OkResponse:
    server = get_server(request)
    server.runtime.unsubscribe(x_client_id, body.session_id)
    return OkResponse()


# ============================================================
# 消息发送
# ============================================================


@router.post(
    "/api/session/send",
    response_model=SendMessageResponse,
    summary="发送消息到 session",
)
async def send_message(
    body: SendMessageRequest,
    request: Request,
) -> SendMessageResponse:
    server = get_server(request)
    request_id = body.request_id if body.request_id is not None else uuid.uuid4().hex

    # 被逐出（不在内存）的会话按需水合；磁盘上也没有才 404。
    try:
        server.runtime.ensure_loaded(body.session_id)
    except LookupError:
        raise HTTPException(status_code=404, detail="session not found")

    try:
        await server.runtime.post(
            content=body.content,
            request_id=request_id,
            session_id=body.session_id,
            tool_call_id=body.tool_call_id,
            media=body.media,
            origin_session_id=body.origin_session_id,
        )
    except SessionBusyError as e:
        raise HTTPException(status_code=409, detail=str(e))
    except InvalidInputError as e:
        # 正文非法（不可编码为 UTF-8）/ 媒体引用不可兑现（幽灵引用 / 非法 id）/
        # 发送方 id 不合格式（`origin_session_id`）：输入问题 → 400，不是 500。
        # 只认这一种——链上将来出现的其它 ValueError 是内部故障，不该被报成
        # "客户端的错"（500 让它带着栈进日志，而不是骗调用方去改请求）。
        raise HTTPException(status_code=400, detail=str(e))
    return SendMessageResponse(ok=True, request_id=request_id)


# ============================================================
# 媒体（上传 / 读取）
# ============================================================


@router.post(
    "/api/session/media",
    response_model=MediaUploadResponse,
    summary="上传媒体（原始字节）",
)
async def upload_session_media(
    request: Request,
    session_id: str = Query(..., description="目标 session ID"),
    name: str | None = Query(
        None, description="媒体展示名（建议给 basename；缺省 / 空串 = 不记录）"
    ),
) -> MediaUploadResponse:
    """上传一份原始图片字节到会话媒体目录，返回可被消息引用的 ``media``。

    body 是**原始字节**（不是 JSON / 不是 multipart），大小上限 = ``images.max_bytes``，
    格式按 magic bytes 判定（png/jpeg/webp/gif）；id = 字节的 sha256，同字节重复上传返回
    同一 id（幂等）。会话必须先存在（本端点**不隐式建会话**，也不水合已逐出的会话）。

    校验（会话存在 → 字节非空 → 上限 → 格式 → 尺寸）全部发生在落盘之前：失败（400/404）
    不产生任何存储副作用。响应里的 ``media`` 可直接作为消息的 ``media`` 元素回投。

    **校验顺序 vs 收包顺序**：``request.body()`` 没有大小上限（Starlette 会先把整个
    body 缓冲进内存），因此这里刻意不先收包——顺序是「会话存在性（404）→
    ``Content-Length`` 预检（声明值超 ``images.max_bytes`` 直接 400，一个字节都不读）
    → 收包 → 字节闸门」。幽灵会话与声明超限的请求都不必先被吞进内存；声明值与真实
    字节不符（缺头 / 说谎的头）由闸门按真实字节兜底。
    """
    server = get_server(request)

    # 会话存在性先于收包：404 不该以"读完整个 body"为代价（与 send 同序：存在性先于
    # 内容校验，body 合法或非法都回 404）。归档命中的 SessionArchivedError 刻意
    # 逃出这个捕获（不是 LookupError）——由 app handler 回 404 + session_archived，
    # 冻结面在"按 id 解析"的端点上保持一致。
    try:
        server.runtime.require_live_session(session_id)
    except LookupError:
        raise HTTPException(status_code=404, detail="session not found")

    # Content-Length 预检（收包之前）：超限的声明值不必先读进内存再在闸门里拒绝。
    max_bytes = get_config().images.max_bytes
    preflight_body_size(request, max_bytes, too_large_message)

    data = await request.body()
    try:
        media = server.runtime.upload_media(session_id, data, name=name)
    except LookupError:
        # 预检之后的解析只会在这里再失败于竞态（会话在两步之间消失）——保留映射。
        raise HTTPException(status_code=404, detail="session not found")
    except InvalidInputError as e:
        # 字节不合规（空 / 超限 / 非支持格式 / 尺寸不可解析）——输入问题 → 400。
        # 与 send 同一条窄捕获：写失败（OSError 等）是服务端故障，不在此拦。
        raise HTTPException(status_code=400, detail=str(e))
    _media_uploads.inc()
    _media_upload_bytes.inc(len(data))
    return MediaUploadResponse(ok=True, media=media)


@router.get(
    "/api/session/media",
    response_class=Response,
    summary="读取媒体字节（原始字节响应）",
)
async def read_session_media(
    request: Request,
    session_id: str = Query(..., description="目标 session ID"),
    media_id: str = Query(
        ..., description="媒体对象 id（64 位小写 hex 的内容 sha256）"
    ),
) -> Response:
    """按 id 读取会话媒体对象的**原始字节**（图片预览的字节源，非 JSON）。

    响应头：``Content-Type`` 由字节嗅探（支持的就是四种图片格式，magic bytes 就是
    事实）+ ``ETag``（= media id，内容寻址 ⇒ 字节永不变更）+ ``Cache-Control: private,
    max-age=31536000, immutable`` + ``X-Content-Type-Options: nosniff``。

    非法 ``media_id``（不是 64 位小写 hex）与对象不存在同价（404）：闸门在
    ``store.read_media`` 的路径拼接之前（防路径穿越），路由把它的 ``ValueError``
    折成同一个 404。**不水合**已逐出会话（与上传 / tag 同款纯解析）——读一张图不该
    把 inactive 会话翻成活跃；字节只从 ``<sessions-root>/<sid>/media/`` 读。
    归档命中的 ``SessionArchivedError`` 刻意逃逸（app handler 回 404 +
    ``session_archived``）。
    """
    server = get_server(request)
    try:
        data = server.runtime.read_media(session_id, media_id)
    except LookupError:
        raise HTTPException(status_code=404, detail="session not found")
    except ValueError:
        # media id 不合规——它是路径组件，闸门必须先于任何文件系统操作（store 层
        # 已保证）；对外与"对象不存在"同价，不给探测反馈。
        raise HTTPException(status_code=404, detail="media not found")
    if data is None:
        raise HTTPException(status_code=404, detail="media not found")
    return Response(
        content=data,
        # 嗅探失败（非四种受支持格式的字节）如实回落——不猜 mime，也不拒绝可读字节。
        media_type=sniff_image_mime(data) or "application/octet-stream",
        headers={
            "ETag": f'"{media_id}"',
            "Cache-Control": "private, max-age=31536000, immutable",
            "X-Content-Type-Options": "nosniff",
        },
    )


# ============================================================
# 用户文件（上传）
# ============================================================


@router.post(
    "/api/session/files",
    response_model=FileUploadResponse,
    summary="上传文件（原始字节）",
)
async def upload_session_file(
    request: Request,
    session_id: str = Query(..., description="目标 session ID"),
    name: str | None = Query(
        None,
        description="文件名（basename；**必填**——agent 与用户都靠名字识别它）",
    ),
) -> FileUploadResponse:
    """把一份用户文件写进会话文件目录，返回 agent 可直接读取的绝对路径。

    body 是**原始字节**（不是 JSON / 不是 multipart），大小上限 = ``files.max_bytes``；
    落点 ``<sessions-root>/<sid>/files/<实际名>``——**保留原名**（agent 的 Read 看得懂），
    同名同字节幂等、同名异字节 ``stem-2.ext`` 递增（绝不覆盖：链上的 ``[file: …]``
    引用指向既有那份）。响应 ``{ok, file:{name, path, bytes}}`` 的 ``path`` 是网关
    宿主机**绝对路径**，消费方把它写进消息正文告知 agent。

    收包顺序（与媒体上传同构，多一道免费的 query 名字闸门）：会话存在性（404）→
    名字卫生（400，不读 body）→ ``Content-Length`` 预检（声明值超 ``files.max_bytes``
    直接 400，不读 body）→ 收包 → 字节闸门（非空 / 真实字节兜底）→ 落盘。
    校验全在落盘之前：失败（400/404）**零存储副作用**（不建目录、不写字节）。
    """
    server = get_server(request)

    # 会话存在性先于一切内容校验（与 send / media 同序）：幽灵会话与归档命中不因
    # 请求体或名字的形态改变结论。归档命中的 SessionArchivedError 刻意逃逸。
    try:
        server.runtime.require_live_session(session_id)
    except LookupError:
        raise HTTPException(status_code=404, detail="session not found")

    # 名字是 query 参数（读 body 之前就能判）：缺省与不合规都是 400，且一个字节
    # 都不读——没有名字的文件无法被 agent 与用户引用，不该先吞进内存再拒绝。
    if name is None:
        raise HTTPException(
            status_code=400,
            detail="file name is required: pass ?name=<basename>",
        )
    try:
        validate_file_name(name)
    except InvalidInputError as e:
        raise HTTPException(status_code=400, detail=str(e))

    # Content-Length 预检（收包之前）：口径与字节闸门同一份文案。
    max_bytes = get_config().files.max_bytes
    preflight_body_size(request, max_bytes, file_too_large_message)

    data = await request.body()
    try:
        # 大文件 I/O（幂等比对整读 / fsync 落盘）必须离开事件循环：64 MiB 级载荷在
        # 循环线程上跑会让整个网关停摆（WS 事件流 / send / health 全排队）。
        # 异常从工作线程原样抛出，窄捕获语义不变。
        file = await asyncio.to_thread(
            server.runtime.upload_file, session_id, data, name=name
        )
    except LookupError:
        # 预检之后的解析只会在这里再失败于竞态（会话在两步之间消失）——保留映射。
        raise HTTPException(status_code=404, detail="session not found")
    except InvalidInputError as e:
        # 字节 / 名字不合规（空 / 超限 / 加后缀后超长）——输入问题 → 400。
        # 与 send / media 同一条窄捕获：写失败（OSError 等）是服务端故障，不在此拦。
        raise HTTPException(status_code=400, detail=str(e))
    return FileUploadResponse(ok=True, file=file)


# 查询过滤参数解析（列表端点的子集过滤）
# ============================================================

#: 状态过滤的取值域 = 会话状态全集（唯一声明处 `wing.event.SessionStatus`）。
_STATUS_FILTER_VALUES = frozenset(get_args(SessionStatus))

#: 取值域的展示形态（OpenAPI 描述与 400 报错共用，避免复制字面量）。
_STATUS_FILTER_VALUES_TEXT = ", ".join(sorted(_STATUS_FILTER_VALUES))


def _parse_status_filter(raw: str | None) -> set[str] | None:
    """`?status=idle,working` → 状态集合；缺省（None）= 不过滤。

    空段 / 未知取值一律 ValueError（路由折成 400）：过滤是子集语义，静默丢弃
    一个拼错的取值会让调用方以为过滤生效了。
    """
    if raw is None:
        return None
    values = [part.strip() for part in raw.split(",")]
    if any(not value for value in values):
        raise ValueError("status filter must not contain empty values")
    unknown = sorted(set(values) - _STATUS_FILTER_VALUES)
    if unknown:
        raise ValueError(
            f"unknown status filter value(s): {', '.join(unknown)}; "
            f"available: {_STATUS_FILTER_VALUES_TEXT}"
        )
    return set(values)


def _reject_repeated_filters(request: Request) -> None:
    """同一过滤参数重复给出 → 400。

    重复参数会被 FastAPI 静默 last-wins（`?status=bogus&status=idle` 只剩后者、
    `?tag=pin&tag=crew` 只按 crew 过滤）——与"非法取值一律 400"的立场冲突。
    多值用单个逗号分隔参数表达（`?status=idle,working`；`parent` 是单值）。
    """
    for name in ("status", "tag", "parent"):
        if len(request.query_params.getlist(name)) > 1:
            raise ValueError(f"{name} filter must be given once")


def _parse_parent_filter(raw: str | None) -> str | None:
    """`?parent=<sid>` → 该父的**直接子**过滤值；缺省（None）= 不过滤。

    值走 session id 的**卫生规则**（同一套闸门）：词法非法（空 / 含路径分隔符 /
    控制符 / 点开头 / 超长）一律 400——这类值不可能命中任何行（列表行的
    parent_session_id 恒为写入时校验过的合法值），静默返回空结果只会掩盖调用方
    的笔误；**格式合法但不存在的父**是空结果（弱引用 + 词表开放，无从枚举）。
    """
    if raw is None:
        return None
    return validate_session_id(raw, field="parent filter")


def _parse_tag_filter(raw: str | None) -> list[str]:
    """`?tag=pin,crew` → 标签列表（AND：必须全部携带）；缺省 = 不过滤。

    值走写入侧同一套校验（:func:`wing.session.tags.validate_tag` 是标签词汇的
    唯一入口）：**词法非法**（空 / 超长 / 空白 / 控制符 / `-` 开头）一律 400
    ——这类值不可能命中任何行（列表行的 tags 恒为清洗后的合法值），静默返回空
    结果只会掩盖调用方的笔误；**语法合法但不存在**的标签则是空结果（词表开放，
    无从枚举）。
    """
    if raw is None:
        return []
    tags: list[str] = []
    for part in raw.split(","):
        try:
            tags.append(validate_tag(part.strip()))
        except ValueError as e:
            raise ValueError(f"tag filter: {e}")
    return tags


def _parse_find_query(raw: str) -> str:
    """`?q=` → 检索词（去首尾空白）；空 / 超 ``MAX_QUERY_CHARS`` → ValueError（折成 400）。

    检索词是**字面子串**（ASCII 大小写不敏感），不是正则、不做分词：`find` 的语义
    要可预测，正则留给 `Grep`。``q`` 也**不进日志**——用户搜的可能是敏感词。
    """
    query = raw.strip()
    if not query:
        raise ValueError("q must not be blank")
    if len(query) > MAX_QUERY_CHARS:
        raise ValueError(
            f"q must be at most {MAX_QUERY_CHARS} characters (got {len(query)})"
        )
    return query


def _parse_session_filter(raw: str | None) -> str | None:
    """`?session=<sid>` → 单会话收敛；缺省（None）= 搜整个 live 区。

    **与 ``_parse_parent_filter`` 刻意不同**（别照那个写法改回来）：父过滤是**开放
    词表**的"这个值存不存在都行"（找不到就是空结果）；``session`` 是**查询主体**
    ——在哪个会话里找这句话——笔误必须响：**格式合法但盘上没有这份历史 → 404**
    （不是 ``hits: []``）。词法非法（空 / 路径分隔符 / 控制符 / 点开头 / 超长）
    同样 400：这类值不可能解析成会话，静默空结果只会掩盖调用方的笔误。
    """
    if raw is None:
        return None
    return validate_session_id(raw, field="session filter")


#: 内容检索的**进程内**串行闸：等锁最多这么久（超时 503 + ``Retry-After: 1``）。
#: 慢盘上不无限排队——把 203 MB 的顺序读摊给后来的请求，谁也不比谁快。
FIND_WAIT_SECONDS = 5.0


class _LoopGate:
    """进程内的**单飞**闸（每个事件循环一份 ``Semaphore(1)``）。

    并发的两次 find 不该把 203 MB 读两遍：后来者等前一个结束即可（同一份数据的
    重复读没有意义）。**仅进程内**——不跨 worker，多网关实例各扫各的。

    Semaphore 按**事件循环**登记：``asyncio.Semaphore`` 一旦被某个循环用过就绑死
    它（``_LoopBoundMixin`` 的缓存），而测试里每个 TestClient / 每个新事件循环都是
    一个新循环。
    """

    def __init__(self) -> None:
        self._gates: weakref.WeakKeyDictionary[
            asyncio.AbstractEventLoop, asyncio.Semaphore
        ] = weakref.WeakKeyDictionary()

    def for_current_loop(self) -> asyncio.Semaphore:
        loop = asyncio.get_running_loop()
        gate = self._gates.get(loop)
        if gate is None:
            gate = asyncio.Semaphore(1)
            self._gates[loop] = gate
        return gate


_FIND_GATE = _LoopGate()


async def _acquire_find_gate() -> asyncio.Semaphore:
    """拿内容检索的串行闸；等锁超时 → 503 + ``Retry-After: 1``（不无限排队）。"""
    gate = _FIND_GATE.for_current_loop()
    try:
        async with asyncio.timeout(FIND_WAIT_SECONDS):
            await gate.acquire()
    except TimeoutError:
        raise HTTPException(
            status_code=503,
            detail="another session search is still running; retry shortly",
            headers={"Retry-After": "1"},
        )
    return gate


# ============================================================
# 查询
# ============================================================


@router.get(
    "/api/session/list",
    response_model=SessionListResponse,
    summary="列出所有 session（可按状态 / 标签 / 父会话过滤）",
)
async def list_sessions(
    request: Request,
    status: str | None = Query(
        None,
        description=(
            f"按会话状态过滤（逗号分隔：{_STATUS_FILTER_VALUES_TEXT}）；"
            "只请求在内存的会话即 `status=idle,working,waiting`"
        ),
    ),
    tag: str | None = Query(
        None,
        description="按标签过滤（逗号分隔，AND：必须全部携带）",
    ),
    parent: str | None = Query(
        None,
        description=(
            "按创建者会话过滤（单个 session id）：只保留直接子（parent_session_id "
            "逐字等于该值）；格式非法 400"
        ),
    ),
) -> SessionListResponse:
    """列表 / 子集过滤共用一条查询。

    过滤是**子集**语义：结果是全量列表的子序列（同样的行、同样的相对顺序）。
    非法过滤值一律 400（静默忽略会让调用方以为过滤生效了）。
    """
    server = get_server(request)
    try:
        _reject_repeated_filters(request)
        statuses = _parse_status_filter(status)
        tags = _parse_tag_filter(tag)
        parent_filter = _parse_parent_filter(parent)
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    sessions = server.runtime.list_sessions(
        statuses=statuses, tags=tags, parent=parent_filter
    )
    return SessionListResponse(sessions=sessions)


def _session_list_connection(
    server: GatewayServer, client_id: str, token: str
) -> WebSocket:
    ws = server.clients.get(client_id)
    if ws is None:
        raise HTTPException(status_code=400, detail="client not connected")
    try:
        server.session_list.authorize(ws, token)
    except LookupError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    except PermissionError as exc:
        raise HTTPException(status_code=403, detail=str(exc)) from exc
    return ws


@router.post("/api/session/list/subscribe", response_model=SessionListSnapshot)
async def subscribe_session_list(
    body: SessionListSubscriptionRequest,
    request: Request,
    x_client_id: str = Depends(require_client_id),
) -> SessionListSnapshot:
    server = get_server(request)
    ws = _session_list_connection(server, x_client_id, body.token)
    try:
        return server.session_list.subscribe(
            ws, body.generation, server.runtime.list_sessions
        )
    except ValueError as exc:
        raise HTTPException(status_code=409, detail=str(exc)) from exc


@router.post("/api/session/list/unsubscribe", response_model=OkResponse)
async def unsubscribe_session_list(
    body: SessionListSubscriptionRequest,
    request: Request,
    x_client_id: str = Depends(require_client_id),
) -> OkResponse:
    server = get_server(request)
    ws = _session_list_connection(server, x_client_id, body.token)
    server.session_list.unsubscribe(ws, body.generation)
    return OkResponse()


@router.get(
    "/api/session/get",
    response_model=SessionGetResponse,
    summary="获取 session 详情",
)
async def get_session(
    request: Request,
    session_id: str = Query(..., description="目标 session ID"),
) -> SessionGetResponse:
    server = get_server(request)
    return SessionGetResponse(**require_session_state(server, session_id))


# ============================================================
# Session 运行时查询
# ============================================================


@router.get(
    "/api/session/info",
    response_model=SessionInfoResponse,
    summary="获取 session 运行时状态",
)
async def session_info(
    request: Request,
    session_id: str = Query(..., description="目标 session ID"),
) -> SessionInfoResponse:
    return build_session_info(require_session(get_server(request), session_id))


@router.get(
    "/api/session/branches",
    response_model=BranchesResponse,
    summary="获取可回退/分叉的消息节点",
)
async def session_branches(
    request: Request,
    session_id: str = Query(..., description="目标 session ID"),
) -> BranchesResponse:
    return build_session_branches(require_session(get_server(request), session_id))


@router.get(
    "/api/session/cache",
    response_model=SessionCacheResponse,
    summary="获取 session 的 KV 缓存账本（理论命中率 + 分叉归因）",
)
async def session_cache(
    request: Request,
    session_id: str = Query(..., description="目标 session ID"),
    limit: int = Query(
        20, ge=1, le=200, description="forks / calls 各返回多少条（新→旧，1..200）"
    ),
) -> SessionCacheResponse:
    """缓存账本报告。

    只读观察面：账本由 LLM 调用路径 best-effort 写进进程级 `wing.db`，本端点**不水
    合**会话（解析一次会话真名 + 按会话键查库）。会话不存在 / 已归档 / 没有行 →
    200 + 空 forks/calls + 全 0 summary（**不 404**——前端与 CLI 都按同一条路径渲染
    "还没数据"）。鉴权与其他 session 端点一致（由 app 级中间件统一处理）。
    """
    server = get_server(request)
    # 读 + 投影（最多 200 行调用）留在循环线程上会让所有会话的流式帧
    # 排队——与写路径（`observe_cache_call`）同理，整笔工作进线程池。
    return await asyncio.to_thread(
        _cache_report_response, server, session_id, limit=limit
    )


def _cache_report_response(
    server: GatewayServer, session_id: str, *, limit: int
) -> SessionCacheResponse:
    """端点的工作体（线程池执行）：读账本 → 投影 → 强类型响应。"""
    return SessionCacheResponse(**server.runtime.cache_report(session_id, limit=limit))


@router.get(
    "/api/session/find",
    response_model=SessionFindResponse,
    summary="按内容检索会话历史（live 区；读盘扫字节，不水合）",
)
async def find_sessions(
    request: Request,
    q: str = Query(
        ...,
        description=(
            "检索词（字面子串；ASCII 大小写不敏感——`É/é` 这类非 ASCII 大小写不"
            f"折叠；不是正则）。去空白后为空 / 超 {MAX_QUERY_CHARS} 字符 → 400"
        ),
    ),
    limit: int = Query(20, ge=1, le=50, description="命中会话行的上限（1..50）"),
    session: str | None = Query(
        None,
        description=("只搜这一个会话（词法非法 400；格式合法但盘上没有这份历史 404）"),
    ),
) -> SessionFindResponse:
    """按内容找回会话：扫 live 区 ``history.jsonl`` 的原始字节，一个会话返回一行。

    口径：**字面子串 + ASCII 大小写不敏感**（不是正则、不分词）；按行迭代、只解析
    命中的那一行；扫描顺序是会话**从新到旧**，命中总数封顶 ``MAX_MATCHES``（早停砍
    的是最旧的尾巴，且上限只在**会话边界**上生效——一份会话要么完整扫完要么不扫）。
    两种截断分得开：``truncated`` = 扫描被上限中止，``scanned.matched_sessions >
    len(hits)`` = 命中行被 ``limit`` 截。范围是 **live 区**（file 后端的
    ``history.jsonl`` + 内存后端的进程内历史）——归档区（``.archive/``）不搜。

    **零水合**：整条路径读盘扫字节 + 只查内存里现存的会话状态，不 load / 不 resume
    / 不发事件（``status`` 不在内存一律 ``inactive``）。``session=<id>`` 的 200 判据
    是**盘上有这份历史**（哪怕会话已被逐出、不在内存）——刻意不用 ``require_session``
    那个"不在内存就 404"的判据（那会让已逐出会话搜不到，还会顺手水合）。

    ``?session=`` 与 ``?parent=`` 的差别：父过滤是开放词表（合法但不存在 → 空结果），
    而 ``session`` 是**查询主体**（在哪个会话里找这句话）——笔误必须响：格式合法但
    盘上没有这份历史 → **404**（归档命中是 404 + ``session_archived``），不是空结果。

    执行位置：整笔工作进 ``asyncio.to_thread``（203 MB 顺序读留在循环上会按住所有
    会话的流式帧），外面套进程内 ``Semaphore(1)`` 串行闸（等锁超时 5 s → 503 +
    ``Retry-After``）。``q`` 不进日志；响应走与其他 session 端点同一把 app 级鉴权。
    """
    server = get_server(request)
    try:
        query = _parse_find_query(q)
        session_filter = _parse_session_filter(session)
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))

    gate = await _acquire_find_gate()
    try:
        report = await asyncio.to_thread(
            server.runtime.find_sessions,
            query,
            limit=limit,
            session_id=session_filter,
        )
    except SessionNotFound:
        # 只认这一种：`KeyError` / `IndexError` 也是 LookupError 的子类，内部故障
        # 不该被折成"调用方写错了 id"（没有 `?session=` 时更不存在"找不到会话"）。
        # SessionArchivedError 刻意不是 LookupError（app handler 回 404 +
        # session_archived），所以"归档"与"真不存在"在这里也不混。
        raise HTTPException(status_code=404, detail="session not found")
    finally:
        gate.release()
    return SessionFindResponse(query=query, limit=limit, **report)


# ============================================================
# Session 状态变更
# ============================================================


@router.post(
    "/api/session/update",
    response_model=UpdateSessionResponse,
    summary="更新 session 状态",
)
async def update_session(
    body: UpdateSessionRequest,
    request: Request,
) -> UpdateSessionResponse:
    server = get_server(request)

    if all(
        v is None
        for v in (
            body.model_id,
            body.agent,
            body.title,
            body.thinking,
            body.reasoning_effort,
            body.yolo,
            body.workspace,
            body.tools,
        )
    ):
        raise HTTPException(
            status_code=400, detail="at least one update field is required"
        )

    try:
        await server.runtime.update_session(
            session_id=body.session_id,
            model_id=body.model_id,
            agent=body.agent,
            title=body.title,
            thinking=body.thinking,
            reasoning_effort=body.reasoning_effort,
            yolo=body.yolo,
            workspace=body.workspace,
            tools=body.tools,
        )
    except LookupError as e:
        raise HTTPException(status_code=404, detail=str(e))
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))

    return UpdateSessionResponse(ok=True)


@router.post(
    "/api/session/tag",
    response_model=TagSessionResponse,
    summary="读取或增删 session 标签",
)
async def tag_session(
    body: TagSessionRequest,
    request: Request,
) -> TagSessionResponse:
    """标签读 / 写同一端点：``add`` / ``remove`` 皆缺省 = 纯读取。

    不水合已逐出会话（标签属于持久 metadata，读或写都不把会话换入内存）；
    增删在服务端一次原子应用（单进程内：内存态与磁盘态同源；跨进程共享
    同一 file store 时沿用既有 metadata 的"最后写者覆盖"语义）。
    """
    server = get_server(request)
    try:
        mutation = server.runtime.set_session_tags(
            body.session_id,
            add=body.add or (),
            remove=body.remove or (),
        )
    except LookupError as e:
        raise HTTPException(status_code=404, detail=str(e))
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))

    return TagSessionResponse(
        ok=True,
        session_id=body.session_id,
        tags=mutation.tags,
        added=mutation.added,
        removed=mutation.removed,
        tag_meta=mutation.tag_meta,
    )


# ============================================================
# Session 操作端点
# ============================================================


@router.post(
    "/api/session/compact",
    response_model=CompactResponse,
    summary="压缩 session 上下文",
)
async def compact_session(
    body: CompactRequest,
    request: Request,
) -> CompactResponse:
    server = get_server(request)
    # 压缩是会话级操作：绑定归属，压缩链路的日志（含下面的失败日志）自动
    # 带上 session；缺失该绑定时这些行只能靠 message 文本对号入座。
    with session_context(body.session_id):
        try:
            original, compressed = await asyncio.wait_for(
                server.runtime.compact_session(body.session_id, body.instruction),
                timeout=1200.0,
            )
        except asyncio.TimeoutError:
            record_manual_compaction_failure()
            raise HTTPException(status_code=504, detail="compact timed out (1200s)")
        except LookupError:
            raise HTTPException(status_code=404, detail="session not found")
        except (SessionBusyError, CompactionAborted) as e:
            # 409：会话不空闲 / 已有压缩在飞 / 压缩被中断 / 压缩期间链被改动。前三种
            # 要先中断在飞的 turn，最后一种是"重试即可"——都不是 400 那种参数错误。
            raise HTTPException(status_code=409, detail=str(e))
        except RuntimeError as e:
            raise HTTPException(status_code=400, detail=str(e))
        except Exception as e:
            record_manual_compaction_failure()
            log.error(f"compact failed: {e}")
            raise HTTPException(status_code=500, detail=f"compact failed: {e}")

        return CompactResponse(
            ok=True, original_tokens=original, compressed_tokens=compressed
        )


@router.post(
    "/api/session/aside",
    response_model=AsideResponse,
    summary="旁路提问（/btw）：复用当前请求前缀，只追加一条尾消息",
)
async def aside_session(
    body: AsideRequest,
    request: Request,
) -> AsideResponse:
    """对会话的当前上下文做**一次**旁路提问。

    旁路复用当前请求前缀（system / tools / 模型 / thinking / effort / 缓存亲和键），
    只追加一条尾消息；不进链、不改会话状态、不执行工具、不写 `metadata.usage`。
    turn 飞行中同样可用——它不排队、不走 inbox。答案的**权威副本**是本响应，WS 上的
    `aside_delta` 只负责观感（`aside_done.content` 是同一份全文）。

    状态码：404 session 不存在；400 空问题 / 非法 request_id / 非法 UTF-8；
    409 等待期间被 interrupt 取消；500 上游失败 / 空响应 / 流未闭合（detail 带原因）。
    """
    server = get_server(request)
    # 旁路是会话级操作：绑定归属，链路日志自动带上 session。
    with session_context(body.session_id):
        try:
            # 被逐出（不在内存）的会话按需水合；磁盘上也没有才 404。
            server.runtime.ensure_loaded(body.session_id)
        except LookupError:
            raise HTTPException(status_code=404, detail="session not found")

        request_id = (
            body.request_id if body.request_id is not None else uuid.uuid4().hex
        )
        try:
            result = await server.runtime.aside_session(
                body.session_id, body.content, request_id
            )
        except LookupError:
            raise HTTPException(status_code=404, detail="session not found")
        except InvalidInputError as e:
            # 空问题 / 非法 request_id / 非法 UTF-8：输入问题 → 400，不是 500。
            raise HTTPException(status_code=400, detail=str(e))
        except (AsideInterrupted, SessionBusyError) as e:
            # 409：等答案期间旁路被 interrupt 取消 / 会话正在拆解——"重试即可"，
            # 不是请求本身的错（与 compact 的 409 语义同款）。
            raise HTTPException(status_code=409, detail=str(e))
        except Exception as e:
            log.error(f"aside failed: {e}")
            raise HTTPException(status_code=500, detail=f"aside failed: {e}")

    observation = result.cache
    return AsideResponse(
        ok=True,
        request_id=request_id,
        content=result.content,
        stop_reason=result.stop_reason,
        tools_ignored=list(result.tools_ignored),
        usage=AsideUsage(
            prompt_tokens=result.usage.prompt_tokens,
            completion_tokens=result.usage.completion_tokens,
            cached_tokens=result.usage.cached_tokens,
        ),
        cache_expected_tokens=(
            observation.expected if observation is not None else None
        ),
        cache_verdict=observation.verdict if observation is not None else "",
        duration_ms=result.duration_ms,
    )


@router.post(
    "/api/session/interrupt",
    response_model=OkResponse,
    summary="中断 session 当前任务",
)
async def interrupt_session(
    body: InterruptRequest,
    request: Request,
) -> OkResponse:
    """中断会话；agent 侧收口等待有界（取消阶梯），请求保证返回。"""
    server = get_server(request)
    try:
        await server.runtime.interrupt_session(body.session_id)
    except LookupError:
        raise HTTPException(status_code=404, detail="session not found")
    return OkResponse()


@router.post(
    "/api/session/release",
    response_model=ReleaseResponse,
    summary="逐出 session 内存态（release）",
)
async def release_session(
    body: ReleaseRequest,
    request: Request,
) -> ReleaseResponse:
    """逐出（eviction）——只回收内存态，磁盘状态不动。

    忽略空闲时长（不为 TTL 等待），但不忽略钉住条件：忙碌 / 有待处理输入 /
    被订阅 / 非持久后端的会话一律 409 拒绝，附带原因。
    """
    server = get_server(request)
    try:
        released, detail = server.runtime.release_session(body.session_id)
    except LookupError:
        raise HTTPException(status_code=404, detail="session not found")
    except RuntimeError as e:
        raise HTTPException(status_code=409, detail=str(e))
    return ReleaseResponse(ok=True, released=released, detail=detail)


@router.post(
    "/api/session/rewind",
    response_model=RewindResponse,
    summary="回退 session 到指定消息",
)
async def rewind_session(
    body: RewindRequest,
    request: Request,
) -> RewindResponse:
    server = get_server(request)
    try:
        draft = server.runtime.rewind_session(body.session_id, body.target_uuid)
    except LookupError:
        raise HTTPException(status_code=404, detail="session not found")
    except SessionBusyError as e:
        raise HTTPException(status_code=409, detail=str(e))
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))

    return RewindResponse(ok=True, draft=draft)


# ============================================================
# 归档（archive）
# ============================================================


@router.post(
    "/api/session/archive",
    response_model=ArchiveResponse,
    summary="归档 / 恢复 session（设置归档状态）",
)
async def archive_session(
    body: ArchiveRequest,
    request: Request,
) -> ArchiveResponse:
    """把一个会话移入 / 移出归档区（幂等）。

    归档区（``<sessions root>/.archive/``）不参与列表与解析：归档后的会话从
    ``/api/session/list`` 消失，resume / send / tag 等一律 404 +
    ``error="session_archived"``（提示先恢复）。移动是纯 rename——不改任何字节。

    钉住条件与 release 同一套：忙碌 / 有待处理输入 / 被订阅 / 非归档后端一律
    409 拒绝；空闲可收回的会话会先逐出再移动。幂等：归档已归档的会话 /
    恢复未归档的会话返回 200 + ``changed=false``。
    """
    server = get_server(request)
    try:
        if body.archived:
            changed, detail = server.runtime.archive_session(body.session_id)
        else:
            changed, detail = server.runtime.unarchive_session(body.session_id)
    except LookupError:
        raise HTTPException(status_code=404, detail="session not found")
    except (RuntimeError, HistoryWriteUncertain) as e:
        raise HTTPException(status_code=409, detail=str(e))
    return ArchiveResponse(
        ok=True,
        session_id=body.session_id,
        # 未满足归档条件的会话仍在 live 区，回执读取操作后的实际状态。
        archived=server.runtime.is_archived(body.session_id),
        changed=changed,
        detail=detail,
    )


@router.get(
    "/api/session/archive",
    response_model=ArchivedSessionsResponse,
    summary="列出归档区 session（读索引，不扫会话目录）",
)
async def list_archived_sessions(request: Request) -> ArchivedSessionsResponse:
    """归档区条目（标题 / tags / 模型 / 归档时间）。

    读取归档索引（``.archive/index.json``）——归档是低频路径，列表不该为此
    扫全量会话目录；索引缺失 / 损坏时按归档目录重建。模型展示名按当前配置
    现算（与 ``/api/session/list`` 同一口径）。
    """
    server = get_server(request)
    return ArchivedSessionsResponse(sessions=server.runtime.list_archived_sessions())
