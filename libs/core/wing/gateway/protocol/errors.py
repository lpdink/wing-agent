# wing/gateway/protocol/errors.py — 统一错误形状

"""错误响应形状——前后端错误形状的唯一约定。

``ErrorResponse`` + ``error_response()``：gateway 的 exception handler 与鉴权
中间件共用，保证路由异常、请求校验失败、鉴权拒绝都输出同一形状。
"""

from __future__ import annotations

from collections.abc import Mapping

from pydantic import BaseModel, Field
from starlette.responses import JSONResponse

from wing.common.fs import OutOfSpaceError


class ErrorResponse(BaseModel):
    """错误响应。"""

    error: str = Field(description="错误类型")
    detail: str | None = Field(default=None, description="错误详细信息")
    session_id: str | None = Field(default=None, description="关联的 session ID")
    uuid: str | None = Field(default=None, description="关联的消息 UUID")


# ErrorResponse 是前后端错误形状的唯一约定，error_response() 是它的唯一序列化
# 出口——gateway 的 exception handler 与鉴权中间件共用，保证路由异常、请求校验
# 失败、鉴权拒绝都输出同一形状，wing-api-client 因此总能结构化解析。
# 仅收录实际会被产生的状态码，避免出现误导性的死映射项。
#
# 503 是**通用** service_unavailable：setup mode 的语义由调用方**显式**传
# error="setup_mode"（gateway/setup_guard.py 与 app.py 的 SetupModeError 处理器）。
# 不要把这里写成 "setup_mode"——那会让所有 503（含未来的其它降级态）都被
# Rust 侧的 is_setup_mode() 误判。
#: 507 的 ``error`` 码——字面量只写这一次（四个出口共用；WS 错误帧的
#: ``error_code`` 也是它）。
DISK_FULL_ERROR_CODE = "disk_full"

HTTP_ERROR_TYPES: dict[int, str] = {
    400: "bad_request",
    401: "unauthorized",
    403: "forbidden",
    404: "not_found",
    405: "method_not_allowed",
    422: "validation_error",
    500: "internal_error",
    503: "service_unavailable",
    504: "gateway_timeout",
    # 写路径写不进去（磁盘满 / 配额用尽，ENOSPC / EDQUOT）。它不是可重试的 5xx
    # ——重试不会让磁盘多出空间，所以要有自己的码让调用方停手（Rust 侧
    # is_disk_full()）。与 503 不同：这个码**只有一种**语义，四个出口
    # （app 的 handler / settings / compact / WS 错误帧）共用它，不各自另起字面量。
    507: DISK_FULL_ERROR_CODE,
}


def disk_full_detail(exc: OutOfSpaceError) -> str:
    """写不进去（507 ``disk_full``）的 ``detail``：哪个文件 + OS 文案 + 下一步。

    ``filename`` 由 :func:`wing.common.fs.out_of_space_error` 钉成**目标**路径——
    报 tmp 名等于让用户去看一个紧接着就被丢弃的文件。

    四个出口共用这一份文案（app 的兜底 handler、``/api/settings/set``、
    ``/api/session/compact``、WS 错误帧）：同一类失败在每个面上说同一句话。
    """
    reason = exc.strerror or "No space left on device"
    where = exc.filename or "wing 数据目录"
    return f"{where} 写不进去（{reason}）：磁盘已满或配额用尽，腾出空间后重试"


def _ascii_safe(text: str) -> str:
    """把错误文案里 **UTF-8 编不了** 的字符转义成 ``\\udXXX``（恒可编码）。

    错误文案常常回显用户输入（session id / 字段名 / 路径）。``JSONResponse`` 用
    ``ensure_ascii=False`` 序列化，原始代理字符会让**响应本身**炸掉——一个本该
    400 / 404 的错误就变成 500，还掩盖了真正的原因。所有错误响应都经
    :func:`error_response` 这一个出口，因此在这里兜底一次即可。
    """
    try:
        text.encode("utf-8")
    except UnicodeEncodeError:
        return text.encode("utf-8", "backslashreplace").decode("utf-8")
    return text


def error_response(
    status_code: int,
    detail: str | None = None,
    *,
    error: str | None = None,
    headers: Mapping[str, str] | None = None,
) -> JSONResponse:
    """构造统一形状（ErrorResponse）的错误响应。"""
    body = ErrorResponse(
        error=error or HTTP_ERROR_TYPES.get(status_code, "error"),
        detail=None if detail is None else _ascii_safe(detail),
    )
    return JSONResponse(
        status_code=status_code,
        content=body.model_dump(exclude_none=True),
        headers=headers,
    )
