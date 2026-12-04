"""markdown 的解析原语（仓库文本门禁共用）。

只覆盖门禁需要的那几件事，不追求 CommonMark 完备：

- :func:`split_fences` —— 围栏代码块（``` / ~~~）之外的行 + 围栏块数量。代码块里的
  `# 注释` 不是标题、`](x)` 不是链接，所以标题与链接扫描都先过这一层；
- :func:`strip_code` —— 再把行内代码 span 剥掉（等长反引号配对）。文档会把渲染规则
  当作例子写进代码里（`![alt](path)`、`[label]: url`），那些不是链接；
- :func:`heading_level` —— ATX 标题层级（`## x` → 2），非标题行返回 None。
"""

from __future__ import annotations

import re

_FENCE_MARKERS = ("```", "~~~")
_BACKTICKS = re.compile(r"`+")


def split_fences(text: str) -> tuple[list[str], int]:
    """(围栏代码块之外的行, 围栏块数量)。"""
    prose: list[str] = []
    fences = 0
    fence: str | None = None
    for line in text.splitlines():
        stripped = line.strip()
        marker = next((m for m in _FENCE_MARKERS if stripped.startswith(m)), None)
        if fence is None:
            if marker is not None:
                fence = marker
                fences += 1
                continue
            prose.append(line)
        elif marker is not None and stripped.startswith(fence):
            fence = None
    return prose, fences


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
