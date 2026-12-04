"""markdown 的解析原语（仓库文本门禁共用）。

只覆盖门禁需要的那几件事，不追求 CommonMark 完备：

- :func:`fence_flags` —— 逐行：该行是否落在围栏代码块（``` / ~~~）里，含围栏行本身。
  「这块内容在不在代码里」与「这一行是不是标题」是两件事：代码块里的 `# 注释` 不是标题，
  但代码块本身仍是文档内容（AGENTS.md 的项目结构树就整个住在围栏里）；
- :func:`split_fences` —— 纯正文行（开、收两种围栏标记都不算正文）+ 围栏块数量；
- :func:`strip_code` —— 再把行内代码 span 剥掉（等长反引号配对）。文档会把渲染规则
  当作例子写进代码里（`![alt](path)`、`[label]: url`），那些不是链接；
- :func:`heading_level` —— ATX 标题层级（`## x` → 2），非标题行返回 None。
"""

from __future__ import annotations

import re

_FENCE_MARKERS = ("```", "~~~")
_BACKTICKS = re.compile(r"`+")


def fence_flags(text: str) -> list[bool]:
    """逐行：该行是否属于某个围栏代码块（开头标记与其后的内容算，收尾标记不算）。

    收尾标记不算，是为了让相邻两块（```a``` 紧跟 ```b```）之间的边界可见——否则两块会
    被数成一块。
    """
    flags: list[bool] = []
    fence: str | None = None
    for line in text.splitlines():
        stripped = line.strip()
        marker = next((m for m in _FENCE_MARKERS if stripped.startswith(m)), None)
        if fence is None:
            if marker is not None:
                fence = marker
                flags.append(True)
            else:
                flags.append(False)
        elif marker is not None and stripped.startswith(fence):
            fence = None
            flags.append(False)
        else:
            flags.append(True)
    return flags


def _is_marker(line: str) -> bool:
    stripped = line.strip()
    return any(stripped.startswith(marker) for marker in _FENCE_MARKERS)


def split_fences(text: str) -> tuple[list[str], int]:
    """(纯正文行, 围栏块数量)：围栏标记行（开与收）与块内内容都不算正文。"""
    lines = text.splitlines()
    flags = fence_flags(text)
    prose = [
        line
        for line, inside in zip(lines, flags)
        if not inside and not _is_marker(line)
    ]
    blocks = sum(
        1
        for index, inside in enumerate(flags)
        if inside and (index == 0 or not flags[index - 1])
    )
    return prose, blocks


def strip_code(text: str) -> str:
    """剥掉围栏代码块与行内代码 span，保留其外的原文。"""
    prose, _ = split_fences(text)
    return "\n".join(_strip_spans(line) for line in prose)


def _strip_spans(line: str) -> str:
    """把行内的反引号 span 替换成空格（等长反引号配对）。"""
    chars = list(line)
    runs = list(_BACKTICKS.finditer(line))
    index = 0
    while index < len(runs):
        opener = runs[index]
        closer = next(
            (
                candidate
                for candidate in runs[index + 1 :]
                if len(candidate.group()) == len(opener.group())
            ),
            None,
        )
        if closer is None:  # 未配对：反引号就是普通文本
            index += 1
            continue
        for position in range(opener.start(), closer.end()):
            chars[position] = " "
        index = runs.index(closer) + 1
    return "".join(chars)


def heading_level(line: str) -> int | None:
    """ATX 标题的层级；不是标题行返回 None。"""
    stripped = line.strip()
    if not stripped.startswith("#"):
        return None
    return len(stripped) - len(stripped.lstrip("#"))
