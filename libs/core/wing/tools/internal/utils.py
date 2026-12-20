import os
from pathlib import Path

from wing.agent import ToolContext
from wing.agent.tool_context import tool_cwd
from wing.tools.internal.eval_boundary import check_path


def resolve_path(path: str, ctx: ToolContext | None = None) -> str:
    """Resolve a path relative to the ctx's cwd, falling back to process cwd.

    Shared by file/search tools so relative paths resolve against the session
    workspace directory.
    """
    if os.path.isabs(path):
        return check_path(path)
    if ctx is not None:
        cwd = tool_cwd(ctx)
        if cwd is not None:
            return check_path(str(Path(cwd) / path))
    return check_path(os.path.abspath(path))
