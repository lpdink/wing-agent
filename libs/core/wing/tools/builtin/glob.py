# wing/tools/builtin/glob.py
"""Glob tool: file pattern matching (ripgrep)."""

import asyncio
from pathlib import Path

from wing.agent import ToolContext
from wing.schema import ToolError
from wing.tool_registry import tool_registry
from wing.tools.internal.rg import run_rg
from wing.tools.internal.utils import resolve_path


@tool_registry.register(name="Glob")
async def glob_files(
    pattern: str,
    path: str = ".",
    ctx: ToolContext | None = None,
    respect_gitignore: bool = True,
) -> str:
    """Find files matching glob pattern.

    Supports glob patterns like "**/*.py" or "src/**/*.ts".
    Returns matching file paths sorted by modification time (newest first).

    Args:
        pattern: The glob pattern to match files against (e.g., "**/*.py").
        path: The directory to search in. Defaults to current directory.
        respect_gitignore: Whether to respect ignore rules (.gitignore, .ignore, etc).
            Only effective in git repositories. Defaults to True.

    Returns:
        List of matching file paths, one per line.
    """
    base = Path(resolve_path(path, ctx))
    if not base.exists():
        raise ToolError(f"glob: {path}: No such directory")

    args = ["--files", "--glob", pattern, "--hidden"]
    if not respect_gitignore:
        args.append("--no-ignore")

    run = await run_rg(args, cwd=base)

    code = run.returncode
    if code not in (0, 1, None):
        diagnostic = run.stderr.strip() or f"ripgrep exited with status {code}"
        raise ToolError(f"glob: error: {diagnostic}")

    if code == 1 or not run.lines:
        return "glob: no matches found"

    try:
        # 每个命中文件一次 stat() + 排序：两万个文件是 ~100 ms 的事件循环占用，
        # 整笔搬进工作线程（不是文件 I/O 的时间长短问题，是不占住循环）。
        files = await asyncio.to_thread(_newest_first, run.lines, base)
    except OSError:
        files = run.lines

    max_results = 100
    if len(files) > max_results:
        return (
            "\n".join(files[:max_results])
            + f"\n[... {len(files) - max_results} more files]"
        )

    return "\n".join(files)


def _newest_first(files: list[str], base: Path) -> list[str]:
    """按 mtime 倒序（新→旧）回来；非常规文件（目录 / 消失的条目）剔除。

    同步的 ``stat()``，调用方经 ``asyncio.to_thread`` 跑；任一条目 stat 失败让
    ``OSError`` 冒出去，由调用方退回未排序的清单。
    """
    files_with_mtime = [
        (f, (base / f).stat().st_mtime) for f in files if (base / f).is_file()
    ]
    files_with_mtime.sort(key=lambda x: x[1], reverse=True)
    return [f[0] for f in files_with_mtime]
