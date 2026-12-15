# wing/tools/builtin/edit.py
"""Edit tool: precise text replacement."""

from wing.agent import ToolContext, current_tool_call_id
from wing.common.fs import atomic_write_text
from wing.schema import ToolError
from wing.tool_registry import tool_registry
from wing.tools.internal.diff_window import build_diff_events, find_all
from wing.tools.internal.io_errors import reason_of
from wing.tools.internal.utils import resolve_path as _resolve_path
from wing.tools.internal.write_target import resolve_write_target


def _ambiguous_lines(content: str, old_string: str) -> str:
    pos = 0
    match_lines = []
    for _ in range(5):
        pos = content.find(old_string, pos)
        if pos == -1:
            break
        match_lines.append(content.count("\n", 0, pos) + 1)
        pos += 1  # Include overlapping matches in the preview.
    return ", ".join(map(str, match_lines))


@tool_registry.register(name="Edit")
async def edit_file(
    path: str,
    old_string: str,
    new_string: str,
    ctx: ToolContext,
    replace_all: bool = False,
) -> str:
    """Replace old_string with new_string. Exact match only. replace_all=True replaces all matches.

    Args:
        path: Target file path.
        old_string: Exact text to find (must be unique in file unless replace_all=True).
        new_string: Replacement text.
        replace_all: Replace all matches instead of requiring uniqueness.

    Returns:
        Success with location and stats, or concise error with hints.
    """
    path = _resolve_path(path, ctx)

    try:
        with open(path, "r", encoding="utf-8") as f:
            content = f.read()
    except FileNotFoundError as exc:
        raise ToolError(f"edit: {path}: {reason_of(exc)}")
    except (IsADirectoryError, PermissionError) as exc:
        raise ToolError(f"edit: {path}: {exc.strerror}")

    if not old_string:
        raise ToolError("edit: old_string cannot be empty")

    count = content.count(old_string)
    if count == 0:
        total_lines = len(content.splitlines())
        if total_lines == 0:
            raise ToolError("edit: old_string not found (file is empty)")
        first_lines = "\n".join(content.splitlines()[:3])
        raise ToolError(
            f"edit: old_string not found in {total_lines} lines\nfile starts with:\n{first_lines}"
        )
    if count > 1 and not replace_all:
        lines = _ambiguous_lines(content, old_string)
        raise ToolError(
            f"edit: ambiguous ({count} matches) at lines: {lines} — use replace_all=True"
        )

    if replace_all:
        positions = find_all(content, old_string)
        new_content = content.replace(old_string, new_string)
    else:
        pos = content.find(old_string)
        positions = [pos]
        new_content = content[:pos] + new_string + content[pos + len(old_string) :]

    try:
        # 写入目标语义与 Write 同一份政策（符号链接写穿 / 非常规文件就地写 /
        # 只读拒绝），再走共享原子写原语：失败丢弃 tmp、目标原样不动；覆盖
        # 既有文件保留其权限位。
        target, in_place = resolve_write_target(path)
        if in_place:
            with open(target, "w", encoding="utf-8") as f:
                f.write(new_content)
        else:
            atomic_write_text(target, new_content)
    except Exception as e:
        raise ToolError(f"edit: write failed: {e}")

    # 成功：emit DiffContentEvent（每个匹配位置一个窗口，非整份文件）
    for event in build_diff_events(
        session_id=ctx.session_id,
        path=path,
        tool_call_id=current_tool_call_id() or "",
        old_content=content,
        new_content=new_content,
        old_len=len(old_string),
        new_len=len(new_string),
        positions=positions,
    ):
        ctx.emit(event)

    total_old_lines = len(content.splitlines())
    total_new_lines = len(new_content.splitlines())

    if replace_all:
        return (
            f"edit: ok ({count} replacements)\n"
            f"  file: {total_old_lines} → {total_new_lines} lines"
        )

    pos = positions[0]
    old_lines = len(old_string.splitlines())
    new_lines = len(new_string.splitlines())
    line_no = content[:pos].count("\n") + 1

    return (
        f"edit: ok @ line {line_no}\n"
        f"  replaced: {old_lines} → {new_lines} lines\n"
        f"  file: {total_old_lines} → {total_new_lines} lines"
    )
