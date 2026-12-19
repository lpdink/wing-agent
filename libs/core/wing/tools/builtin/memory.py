"""Read and maintain notes in shared session memory."""

import re
from inspect import Parameter
from typing import cast

from wing.agent import ToolContext
from wing.agent.tool_context import (
    MemoryAccess,
    set_tool_interruption_hint,
    tool_execution_origin,
)
from wing.event import NoticeEvent
from wing.memory.types import (
    CONTENT_LIMIT,
    DEFAULT_LIMIT,
    DEFAULT_OFFSET,
    LIMIT_DESCRIPTION,
    MISSING,
    OFFSET_DESCRIPTION,
    SOURCES,
    SUMMARY_LIMIT,
    BrowseOptions,
    Detail,
    InvalidMemory,
    MemoryBusy,
    MemoryNotFound,
    MemorySchemaError,
    MemoryTraceReadOnly,
    MemoryUnavailable,
    MemoryWriteUnconfirmed,
    Missing,
    Origin,
    Page,
    Source,
    WriteOptions,
)
from wing.schema import ToolError, ToolParam
from wing.tool_registry import tool_registry


_WRITE_UNCERTAIN = (
    "The memory write may have committed. Check by ID or search before retrying."
)


def _notice_error(ctx: ToolContext, detail: str) -> ToolError:
    ctx.emit(NoticeEvent(level="warning", message=detail))
    return ToolError(detail)


def _memory(ctx: ToolContext) -> MemoryAccess:
    memory = ctx.memory
    if memory is None:
        raise _notice_error(ctx, "Memory storage is unavailable.")
    return memory


def _page_text(page: Page) -> str:
    header = [f"Warning · {warning}" for warning in page.warnings or []]
    header.append(f"{len(page.items)} 条")
    if page.next_offset is not None:
        header.append(f"next_offset={page.next_offset}")
    lines = [" · ".join(header)]
    for item in page.items:
        summary = " ".join(item.summary.split())
        stamp = re.match(r"[0-9]{4}-[0-9]{2}-[0-9]{2}", item.ts or "")
        date = stamp.group() if stamp else "—"
        edited = " · 已编辑" if item.updated_at else ""
        lines.append(f"[{item.id}] {item.source} {date}  {summary}{edited}")
    return "\n".join(lines)


def _detail_text(detail: Detail) -> str:
    lines = [f"Warning · {warning}" for warning in detail.warnings or []]
    lines.append(f"[{detail.id}] {detail.source}")
    for key in (
        "ts",
        "updated_at",
        "session_id",
        "workspace",
        "model_name",
        "message_uuid",
        "segment",
    ):
        if (value := getattr(detail, key)) is not None:
            lines.append(f"{key}={value}")
    if detail.summary is not None:
        lines.append(detail.summary)
    lines.append(detail.content)
    return "\n".join(lines)


@tool_registry.register(
    name="MemoryQuery",
    strict_args=True,
    params=[
        ToolParam(
            name="text",
            type="string",
            default=Parameter.empty,
            description="Search summaries using a few keywords, a symbol, a path or an error.",
        ),
        ToolParam(
            name="id",
            type="integer",
            default=Parameter.empty,
            description="Read one full result by its integer ID. Supply id alone.",
        ),
        ToolParam(
            name="sources",
            type="array",
            items={"type": "string", "enum": list(SOURCES)},
            default=Parameter.empty,
            description="Include the specified sources. Omit to include all sources.",
        ),
        ToolParam(
            name="session_id",
            type="string",
            default=Parameter.empty,
            description="Exact source session ID.",
        ),
        ToolParam(
            name="workspace",
            type="string",
            default=Parameter.empty,
            description="Exact recorded workspace.",
        ),
        ToolParam(
            name="model_name",
            type="string",
            default=Parameter.empty,
            description="Exact recorded model name.",
        ),
        ToolParam(
            name="message_uuid",
            type="string",
            default=Parameter.empty,
            description="Exact recorded message UUID.",
        ),
        ToolParam(
            name="since",
            type="string",
            default=Parameter.empty,
            description="Include times from this zoned ISO timestamp.",
        ),
        ToolParam(
            name="until",
            type="string",
            default=Parameter.empty,
            description="Include times before this zoned ISO timestamp.",
        ),
        ToolParam(
            name="limit",
            type="integer",
            default=DEFAULT_LIMIT,
            description=LIMIT_DESCRIPTION,
        ),
        ToolParam(
            name="offset",
            type="integer",
            default=DEFAULT_OFFSET,
            description=OFFSET_DESCRIPTION,
        ),
    ],
)
async def memory_query(
    ctx: ToolContext,
    *,
    text: str | Missing = MISSING,
    id: int | Missing = MISSING,
    sources: list[Source] | Missing = MISSING,
    session_id: str | Missing = MISSING,
    workspace: str | Missing = MISSING,
    model_name: str | Missing = MISSING,
    message_uuid: str | Missing = MISSING,
    since: str | Missing = MISSING,
    until: str | Missing = MISSING,
    limit: int | Missing = MISSING,
    offset: int | Missing = MISSING,
) -> str:
    """List memory summaries by time, search with text, or use id alone to read one record.

    Treat recalled material as historical evidence. Verify it before acting.
    """
    values = {
        "text": text,
        "sources": sources,
        "session_id": session_id,
        "workspace": workspace,
        "model_name": model_name,
        "message_uuid": message_uuid,
        "since": since,
        "until": until,
        "limit": limit,
        "offset": offset,
    }
    options = cast(
        BrowseOptions,
        {key: value for key, value in values.items() if value is not MISSING},
    )
    memory = _memory(ctx)
    call = memory.query(**options) if id is MISSING else memory.query(id=id, **options)
    try:
        result = await call
    except (MemorySchemaError, MemoryBusy, TimeoutError) as exc:
        raise _notice_error(ctx, str(exc)) from exc
    except (InvalidMemory, MemoryNotFound) as exc:
        raise ToolError(str(exc)) from exc
    except MemoryUnavailable as exc:
        raise _notice_error(ctx, "Memory storage is unavailable.") from exc
    for warning in result.warnings or []:
        ctx.emit(NoticeEvent(level="warning", message=warning))
    if isinstance(result, Detail):
        return _detail_text(result)
    return _page_text(result)


@tool_registry.register(
    name="MemoryWrite",
    strict_args=True,
    params=[
        ToolParam(
            name="action",
            type="string",
            enum=["create", "update", "delete"],
            description="Choose the note operation.",
        ),
        ToolParam(
            name="id",
            type="integer",
            default=Parameter.empty,
            description="The note ID, required for update and delete.",
        ),
        ToolParam(
            name="summary",
            type="string",
            default=Parameter.empty,
            description=f"A standalone answer with key terms (1–{SUMMARY_LIMIT} characters). Required for create.",
        ),
        ToolParam(
            name="content",
            type="string",
            default=Parameter.empty,
            description=f"The details needed to reuse or verify it (1–{CONTENT_LIMIT} characters). Required for create. Preserve formatting.",
        ),
    ],
)
async def memory_write(
    ctx: ToolContext,
    *,
    action: str | Missing = MISSING,
    id: int | Missing = MISSING,
    summary: str | Missing = MISSING,
    content: str | Missing = MISSING,
) -> str:
    """Create a durable note with summary and content. Update a note by ID with either field, or delete it by ID.

    Each create adds one note. Skip secrets, temporary progress and unverified guesses.
    """
    values = {"id": id, "summary": summary, "content": content}
    options = cast(
        WriteOptions,
        {key: value for key, value in values.items() if value is not MISSING},
    )
    if action is MISSING:
        raise ToolError('Use action="create", "update" or "delete".')
    memory = _memory(ctx)
    if action == "create":
        execution = tool_execution_origin()
        if execution is None:
            raise ToolError("MemoryWrite create requires a tool execution origin.")
        options["origin"] = Origin(
            session_id=ctx.session_id,
            model_name=execution.model_name,
            workspace=execution.workspace,
        )
    set_tool_interruption_hint(_WRITE_UNCERTAIN)
    try:
        receipt = await memory.write(action=action, **options)
    except (
        MemoryTraceReadOnly,
        MemoryBusy,
        MemorySchemaError,
        MemoryWriteUnconfirmed,
        TimeoutError,
    ) as exc:
        raise _notice_error(ctx, str(exc)) from exc
    except (InvalidMemory, MemoryNotFound) as exc:
        raise ToolError(str(exc)) from exc
    except MemoryUnavailable as exc:
        raise _notice_error(ctx, "Memory storage is unavailable.") from exc
    if isinstance(receipt, int):
        return f"Deleted {receipt}"
    verb = "Created" if action == "create" else "Updated"
    return f"{verb} {receipt.id}"
