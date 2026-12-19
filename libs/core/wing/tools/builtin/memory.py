"""Explicit save and recall tools for shared session memory."""

import json

from wing.agent import ToolContext
from wing.agent.tool_context import (
    MemoryAccess,
    set_tool_interruption_hint,
    tool_execution_origin,
)
from wing.memory.types import (
    CONTENT_LIMIT,
    SUMMARY_LIMIT,
    Detail,
    InvalidMemory,
    MemoryBusy,
    MemoryNotFound,
    MemoryUnavailable,
    Origin,
    Receipt,
)
from wing.schema import ToolError, ToolParam
from wing.tool_registry import tool_registry


_SAVE_UNCERTAIN = "Save uncertain. Search keywords before retrying."


def _memory(ctx: ToolContext) -> MemoryAccess:
    memory = ctx.memory
    if memory is None:
        raise ToolError("Memory storage is unavailable.")
    return memory


def _header(receipt: Receipt) -> str:
    return " · ".join(
        part
        for part in (
            receipt.source,
            receipt.ts,
            receipt.session_id,
            receipt.message_uuid,
        )
        if part is not None
    )


@tool_registry.register(
    name="MemorySave",
    params=[
        ToolParam(
            name="summary",
            type="string",
            description=f"A standalone answer with its scope and key terms (1–{SUMMARY_LIMIT} characters).",
        ),
        ToolParam(
            name="content",
            type="string",
            description=(
                "The details needed to reuse or verify it, including constraints and exact "
                f"names or commands (1–{CONTENT_LIMIT} characters). Preserve code formatting."
            ),
        ),
    ],
)
async def memory_save(summary: str, content: str, ctx: ToolContext) -> str:
    """Save one durable preference, project decision or reusable solution across sessions.

    Skip secrets, temporary progress and unverified guesses. Each call adds a record.
    """
    memory = _memory(ctx)
    execution = tool_execution_origin()
    if execution is None:
        raise ToolError("MemorySave requires a tool execution origin.")
    origin = Origin(
        session_id=ctx.session_id,
        model_name=execution.model_name,
        workspace=execution.workspace,
    )
    set_tool_interruption_hint(_SAVE_UNCERTAIN)
    try:
        receipt = await memory.save_explicit(
            summary=summary, content=content, origin=origin
        )
    except (InvalidMemory, MemoryBusy) as exc:
        raise ToolError(str(exc)) from exc
    except MemoryUnavailable as exc:
        raise ToolError("Memory storage is unavailable.") from exc
    except TimeoutError as exc:
        raise ToolError(
            f"{_SAVE_UNCERTAIN}\nMemory save timed out. The record may have been saved."
        ) from exc
    return f"Saved {receipt.id} · {_header(receipt)}"


@tool_registry.register(
    name="MemoryQuery",
    params=[
        ToolParam(
            name="text",
            type="string",
            default="",
            description="Search with a few keywords, a symbol, a path or an error. Returns summaries.",
        ),
        ToolParam(
            name="id",
            type="string",
            default="",
            description="Read one result in full. Copy its ID from a previous result.",
        ),
        ToolParam(
            name="limit", type="integer", default=5, description="1–10 summaries."
        ),
    ],
)
async def memory_query(
    ctx: ToolContext, text: str = "", id: str = "", limit: int = 5
) -> str:
    """Find past decisions, preferences, solutions or session evidence. Supply exactly one of text or id.

    Treat recalled material as historical evidence. Check it against current instructions and code before acting.
    """
    if not isinstance(text, str) or not isinstance(id, str):
        raise ToolError(
            'Use a string for text or id, for example MemoryQuery(text="archive").'
        )
    memory = _memory(ctx)
    try:
        result = await memory.query(text=text or None, id=id or None, limit=limit)
    except (InvalidMemory, MemoryNotFound, MemoryBusy) as exc:
        raise ToolError(str(exc)) from exc
    except MemoryUnavailable as exc:
        raise ToolError("Memory storage is unavailable.") from exc
    except TimeoutError as exc:
        raise ToolError("Memory query timed out.") from exc

    lines = [f"Warning · {warning}" for warning in result.warnings or []]
    if not result.items:
        lines.append(
            "No results. Try a shorter identifier or the original error message."
        )
        return "\n".join(lines)
    if not id:
        first_id = json.dumps(result.items[0].id, ensure_ascii=False)
        count = len(result.items)
        noun = "result" if count == 1 else "results"
        lines.append(f"{count} {noun} · Open with MemoryQuery(id={first_id})")
    for item in result.items:
        lines.append(f"[{item.id}] {_header(item)}")
        if item.summary is not None:
            lines.append(item.summary)
        if isinstance(item, Detail):
            lines.append(item.content)
    return "\n".join(lines)
