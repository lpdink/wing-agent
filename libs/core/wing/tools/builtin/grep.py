# wing/tools/builtin/grep.py
"""Grep tool: file content search (ripgrep)."""

from pathlib import Path

from wing.agent import ToolContext
from wing.schema import ToolError
from wing.tool_registry import tool_registry
from wing.tools.internal.rg import run_rg
from wing.tools.internal.utils import resolve_path


@tool_registry.register(name="Grep")
async def grep_files(
    pattern: str,
    path: str = ".",
    ctx: ToolContext | None = None,
    glob: str = "*",
    output_mode: str = "files_with_matches",
    i: bool = False,
    head_limit: int = 100,
    respect_gitignore: bool = True,
    context: int = 0,
) -> str:
    """Search file contents with regex pattern.

    Args:
        pattern: The regular expression pattern to search for.
        path: Directory or file to search in. Defaults to current directory.
        glob: Glob pattern to filter files (e.g., "*.py", "*.ts"). Ignored if path is a file.
        output_mode: "files_with_matches" (default), "content", or "count".
        i: Case insensitive search.
        head_limit: Max results to return (default 100).
        respect_gitignore: Whether to respect ignore rules (.gitignore, .ignore, etc).
            Only effective in git repositories. Defaults to True.
        context: Number of lines to show before and after each match.
            Only works with output_mode="content". Default is 0.

    Returns:
        - files_with_matches: file paths containing the pattern
        - content: file:line content for each match (with context if specified)
        - count: file path and match count
    """
    base = Path(resolve_path(path, ctx))
    if not base.exists():
        raise ToolError(f"grep: {path}: No such file or directory")

    if base.is_file():
        work_dir = base.parent
        target = base.name
    else:
        work_dir = base
        target = "."

    args = ["--hidden"]

    if i:
        args.append("-i")

    if not respect_gitignore:
        args.append("--no-ignore")

    if output_mode == "files_with_matches":
        args.append("-l")
    elif output_mode == "count":
        args.append("-c")

    if output_mode == "content" and context > 0:
        args.append(f"-C{context}")

    if glob != "*" and base.is_dir():
        args.extend(["--glob", glob])

    if output_mode == "content":
        args.append("-n")
        args.append("--max-columns=200")

    args.extend(["-e", pattern, target])

    limit = _resolve_head_limit(head_limit)
    run = await run_rg(args, work_dir, max_lines=limit)
    stderr, code = run.stderr, run.returncode

    if code == 2 and "regex" in stderr.lower():
        raise ToolError(f"grep: invalid regex: {stderr.strip()}")

    if code == 1 or (not run.lines and not run.truncated):
        return "grep: no matches found"

    # 提前终止（code is None）时是读满 head_limit 就把 rg 杀掉了，拿不到退出码：
    # 于是只按**已经读到的 stderr** 判错——rg 在被打断之前报过的错（不可读目录
    # 等）仍然上报，截断之后才发生的错误不再上报（等价于 shell 里的
    # `rg … | head -100`：head 关掉管道后 rg 被 SIGPIPE，错误也冒不出来）。
    if code not in (0, None) or (run.truncated and stderr.strip()):
        raise ToolError(f"grep: error: {stderr.strip()}")

    lines = run.lines
    if not lines:
        # 只可能是 head_limit <= 0：rg 有命中、但一条也不要。这是「有结果、被
        # 截断」，不是 no matches。
        return _truncated_marker(limit)

    # For single file search, rg outputs "line:content" without filename
    # We need to add filename for consistency
    is_single_file = base.is_file()

    def strip_prefix(line: str) -> str:
        return line[2:] if line.startswith("./") else line

    if output_mode == "count":
        if is_single_file:
            lines = [f"{base.name}: {lines[0]}"]
        else:
            lines = [
                f"{strip_prefix(p)}: {c}"
                for p, c in (line.rsplit(":", 1) for line in lines)
            ]
    elif output_mode == "files_with_matches":
        lines = [strip_prefix(line) for line in lines]
    else:  # content
        if is_single_file:
            lines = [f"{base.name}:{line}" for line in lines]
        else:
            lines = [strip_prefix(line) for line in lines]

    if run.truncated:
        return "\n".join(lines[:limit]) + _truncated_marker(limit)

    return "\n".join(lines)


def _resolve_head_limit(head_limit: object) -> int:
    """把模型给的 ``head_limit`` 规整成非负整数。

    工具参数是 JSON 原样透传的（不做类型校验），``null`` / 字符串 / 负数都能到
    这里。非整数显式报错——把 ``null`` 当成「不限行数」会把这个工具唯一的那个
    上界悄悄丢掉；负数按 0 收（一条也不要）。
    """
    if not isinstance(head_limit, int):
        raise ToolError(f"grep: head_limit must be an integer, got {head_limit!r}")
    return max(head_limit, 0)


def _truncated_marker(head_limit: int) -> str:
    """截断回执的尾行（模型据此知道结果被截过）。"""
    return f"\n[... truncated at {head_limit} results]"
