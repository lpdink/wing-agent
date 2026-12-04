"""文档相对链接的落点门禁。

`git ls-files '*.md'` 里每一处 markdown 的相对链接（`](path)` 与 `](path#anchor)` 的 path
部分）必须在仓库里落得到文件或目录。`http(s)` / `mailto` / 其它 scheme / 纯锚点 / 以 `/`
开头的站点绝对路径不在此列——它们不指向仓库内的文件。

代码围栏与行内代码里的 `](...)` **不是链接**（CommonMark 在代码 span 内不解析链接），
先剥掉再扫：`docs/dev/tui-rendering.md` 这类文档会把 `![alt](path)`、`[label]: url`
当作渲染规则的例子写进代码里。

条件中立：没有 md 文件时（消融条件的极简文本状态）本门禁自然退化为空扫描，不失败。
"""

from __future__ import annotations

import re
import subprocess
from pathlib import Path
from urllib.parse import unquote

import pytest

REPO_ROOT = Path(__file__).resolve().parents[3]
"""`libs/core/tests/<this>.py` → 仓库根。"""

#: 只看 git 跟踪的文件；这些目录即便被跟踪也不在交付面内（vendored / 构建产物）。
EXCLUDED_PARTS = frozenset({"node_modules", "target", "vendor", ".venv"})

_FENCE_MARKERS = ("```", "~~~")
_LINK = re.compile(r"\]\(\s*([^)\s]+)")
_SCHEME = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.\-]*:")


def strip_code(text: str) -> str:
    """剥掉围栏代码块与行内代码 span，保留其外的原文。"""
    kept: list[str] = []
    fence: str | None = None
    for line in text.splitlines():
        stripped = line.lstrip()
        marker = next((m for m in _FENCE_MARKERS if stripped.startswith(m)), None)
        if fence is None:
            if marker is not None:
                fence = marker
                continue
            kept.append(_strip_spans(line))
        elif marker is not None and stripped.startswith(fence):
            fence = None
    return "\n".join(kept)


def _strip_spans(line: str) -> str:
    """把行内的反引号 span 替换成空格（CommonMark 的等长反引号配对规则）。"""
    chars = list(line)
    runs = [match for match in re.finditer(r"`+", line)]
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


def relative_links(text: str) -> list[str]:
    """正文里的相对链接目标（已剥掉 `#anchor`，外部 scheme / 站点绝对路径 / 空目标不在内）。"""
    targets: list[str] = []
    for match in _LINK.finditer(strip_code(text)):
        raw = match.group(1)
        if not raw or raw.startswith("#") or raw.startswith("/") or _SCHEME.match(raw):
            continue
        path = unquote(raw.split("#", 1)[0])
        if path:
            targets.append(path)
    return targets


def unresolvable_links(markdown: Path, text: str) -> list[str]:
    """该文档里落不到实际文件的链接目标。"""
    return [t for t in relative_links(text) if not (markdown.parent / t).exists()]


def tracked_markdown() -> list[Path]:
    """git 跟踪的全部 markdown（排除 vendored / 构建产物目录）。"""
    result = subprocess.run(
        ["git", "ls-files", "-z", "*.md"],
        cwd=REPO_ROOT,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        pytest.skip("not a git checkout: cannot enumerate tracked markdown")
    names = [name for name in result.stdout.decode().split("\0") if name]
    return [
        REPO_ROOT / name
        for name in names
        if not (set(Path(name).parts) & EXCLUDED_PARTS)
    ]


def test_tracked_markdown_relative_links_resolve() -> None:
    broken: list[str] = []
    for markdown in tracked_markdown():
        text = markdown.read_text(encoding="utf-8", errors="replace")
        broken.extend(
            f"{markdown.relative_to(REPO_ROOT)}: {target}"
            for target in unresolvable_links(markdown, text)
        )
    assert not broken, "markdown 相对链接的目标不存在：\n" + "\n".join(broken)


def test_scan_finds_links_and_skips_code(tmp_path: Path) -> None:
    """扫描面自证：真链接被检出、代码里的 `](...)` 被剥掉、外部与锚点被跳过。"""
    (tmp_path / "docs" / "dev").mkdir(parents=True)
    (tmp_path / "docs" / "dev" / "architecture.md").write_text(
        "# a\n", encoding="utf-8"
    )
    markdown = tmp_path / "AGENTS.md"
    text = (
        "见 [架构](docs/dev/architecture.md) 与 [锚点](docs/dev/architecture.md#1-x)。\n"
        "外部 [站点](https://example.com/a.md)、[信](mailto:a@b.c)、[根](/docs/x.md)。\n"
        "行内代码 `![alt](missing-a.png)` 不是链接。\n"
        "```text\n![alt](missing-b.png)\n[label]: missing-c.md\n```\n"
        "围栏之后 [最后一个](missing-d.md)。\n"
    )
    markdown.write_text(text, encoding="utf-8")
    assert relative_links(text) == [
        "docs/dev/architecture.md",
        "docs/dev/architecture.md",
        "missing-d.md",
    ]
    assert unresolvable_links(markdown, text) == ["missing-d.md"]


def test_multi_backtick_span_is_skipped() -> None:
    text = "``![alt](inside-span.png)`` 与 [真链接](docs/dev/README.md)\n"
    assert relative_links(text) == ["docs/dev/README.md"]
