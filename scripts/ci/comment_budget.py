#!/usr/bin/env python3
"""注释块长度门禁：连续纯注释行超过 3 行即违规，除非显式登记逃生标记。

口径（唯一实现，Makefile 的 check-python 与 CI 的 Python Check 跑的就是它）
----------------------------------------------------------------------------
- **块** = 连续若干行「纯注释行」（行首除空白外只有注释）。空行与代码行都会切断块，
  所以两段 3 行注释中间夹一个空行是两块、各自合规。
- **Python**：`#` 注释，词法层判定（`tokenize` 的 COMMENT token）：docstring 与
  字符串字面量里的 `#` 行不算，代码行尾的内联注释（`x = 1  # note`）不算。文件首行的
  shebang（`#!…`）不算。
- **Rust**：`//` 注释，**不含** `///` 与 `//!` 文档注释（文档是另一种体裁，长度不受本
  门禁约束；它们也不与普通 `//` 块合并计数）。另有行首起笔的多行 `/* … */` 块注释
  （`/**` / `/*!` 文档块除外），跨行数即块长。
- 扫描面：`git ls-files` 里 `libs/`、`scripts/`、`crates/` 下的 `.py` / `.rs`
  （只扫被跟踪的文件；`target/` 等产物目录自然不在内）。

逃生标记（少数例外专用，不是默认路径）
--------------------------------------
在块**内部**加一行，并在标记之后写明为什么这个块需要超过 3 行：

    # wing: long-comment-ok 协议契约：错误码表与前后端的对应关系逐条列出
    // wing: long-comment-ok 表格式常量：三列对齐才能读

- 标记须带理由（≥4 个非空白字符），没有理由的标记不算逃生。
- 允许留长的只有这几类：协议契约（跨语言字段/错误码对照）、生成的或表格式常量
  （列对齐才可读）、逐条编号的清单（条目本身就是内容）。其余一律压到 ≤3 行：
  合并、删减，保留不变量 / 为什么 / 来源（issue / PR 号）；别用「复述代码」的注释
  把行数填回来，也别把「为什么」删掉。
- `git grep -n long-comment-ok` 一眼可列出全部例外。

用法::

    python3 scripts/ci/comment_budget.py           # 检查（违规即 exit 1）
    python3 scripts/ci/comment_budget.py --selftest  # 离线自检，不读仓库状态
"""

from __future__ import annotations

import io
import re
import subprocess
import sys
import tempfile
import tokenize
from dataclasses import dataclass
from pathlib import Path

#: 一个纯注释块最多允许的连续行数。
MAX_LINES = 3

#: 扫描面：被跟踪源文件的前缀与后缀。
ROOTS = ("libs/", "scripts/", "crates/")
SUFFIXES = (".py", ".rs")

#: 逃生标记：`# wing: long-comment-ok <理由>`（Rust 用 `//`）；理由最少字符数。
ESCAPE_RE = re.compile(r"^\s*(?:#|//)\s*wing:\s*long-comment-ok\b[ \t]*(?P<reason>.*)$")
MIN_REASON_CHARS = 4


@dataclass(frozen=True)
class Violation:
    """一个超长注释块，或一个不合法的逃生标记。"""

    path: str
    start: int
    end: int
    lines: int
    note: str = ""


@dataclass
class Scan:
    """单文件的扫描结果。"""

    violations: list[Violation]
    escapes: int


# ─── 块判定（纯函数：喂文本，出违规）──────────────────────────────


def _python_comment_lines(text: str) -> list[int]:
    """Python 纯注释行的行号（1 基）：词法层判定，字符串里的 `#` 不算。"""
    lines = text.splitlines()
    found: list[int] = []
    for token in tokenize.generate_tokens(io.StringIO(text).readline):
        if token.type != tokenize.COMMENT:
            continue
        number = token.start[0]
        if lines[number - 1][: token.start[1]].strip():
            continue  # 代码行尾的内联注释
        if number == 1 and lines[0].startswith("#!"):
            continue  # shebang
        found.append(number)
    return found


def _rust_comment_lines(text: str) -> list[int]:
    """Rust 纯 `//` 注释行的行号（1 基）：`///` / `//!` 文档注释不算。"""
    found: list[int] = []
    for number, line in enumerate(text.splitlines(), 1):
        stripped = line.strip()
        if not stripped.startswith("//"):
            continue
        if stripped.startswith("///") or stripped.startswith("//!"):
            continue
        found.append(number)
    return found


def _rust_block_comment_violations(text: str, max_lines: int) -> list[Violation]:
    """行首起笔的多行 `/* … */` 块注释：跨行数即块长。"""
    lines = text.splitlines()
    found: list[Violation] = []
    index = 0
    while index < len(lines):
        stripped = lines[index].strip()
        doc = stripped.startswith("/**") or stripped.startswith("/*!")
        if not stripped.startswith("/*") or doc:
            index += 1
            continue
        start = index
        tail = stripped[2:]
        while "*/" not in tail and index + 1 < len(lines):
            index += 1
            tail = lines[index]
        span = index - start + 1
        if span > max_lines:
            found.append(Violation("", start + 1, index + 1, span, "多行 /* */ 块注释"))
        index += 1
    return found


def _runs(numbers: list[int]) -> list[list[int]]:
    """把递增行号切成连续段（空行 / 代码行天然不在 numbers 里 → 自然断开）。"""
    runs: list[list[int]] = []
    current: list[int] = []
    for number in numbers:
        if current and number != current[-1] + 1:
            runs.append(current)
            current = []
        current.append(number)
    if current:
        runs.append(current)
    return runs


def _escape_reason(lines: list[str], start: int, end: int) -> tuple[bool, bool]:
    """块内是否有逃生标记；(有标记, 理由合规)。"""
    marked = False
    for number in range(start, end + 1):
        match = ESCAPE_RE.match(lines[number - 1])
        if not match:
            continue
        marked = True
        reason = match.group("reason").strip()
        if len("".join(reason.split())) >= MIN_REASON_CHARS:
            return True, True
    return marked, False


def scan_text(path: str, text: str, lang: str, max_lines: int = MAX_LINES) -> Scan:
    """扫一份源码文本；`lang` ∈ {"py", "rs"}。"""
    lines = text.splitlines()
    violations: list[Violation] = []
    escapes = 0
    numbers = _python_comment_lines(text) if lang == "py" else _rust_comment_lines(text)
    for run in _runs(numbers):
        marked, ok = _escape_reason(lines, run[0], run[-1])
        if marked:
            escapes += 1
            if ok:
                continue
            violations.append(
                Violation(path, run[0], run[-1], len(run), "逃生标记没写理由")
            )
            continue
        if len(run) > max_lines:
            violations.append(Violation(path, run[0], run[-1], len(run)))
    if lang == "rs":
        for found in _rust_block_comment_violations(text, max_lines):
            violations.append(
                Violation(path, found.start, found.end, found.lines, found.note)
            )
    return Scan(violations, escapes)


def scan_file(path: Path, repo: Path, max_lines: int = MAX_LINES) -> Scan:
    """扫一个文件；读不出 / 分词失败要报错，不静默放过。"""
    rel = path.relative_to(repo).as_posix()
    lang = "py" if path.suffix == ".py" else "rs"
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        return Scan([Violation(rel, 0, 0, 0, f"读不出：{error}")], 0)
    try:
        return scan_text(rel, text, lang, max_lines)
    except (tokenize.TokenError, IndentationError) as error:
        return Scan([Violation(rel, 0, 0, 0, f"分词失败（语法错误？）：{error}")], 0)


# ─── 文件集合（git 跟踪的源文件）──────────────────────────────────


def tracked_sources(repo: Path) -> list[Path]:
    """`repo` 里被 git 跟踪、且落在扫描面内的源文件。"""
    listed = subprocess.run(
        ["git", "ls-files", "-z"],
        cwd=repo,
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    names = [name for name in listed.split("\0") if name]
    return [
        repo / name
        for name in names
        if name.startswith(ROOTS) and name.endswith(SUFFIXES)
    ]


def check_repo(
    repo: Path, max_lines: int = MAX_LINES
) -> tuple[list[Violation], int, int]:
    """扫整个 `repo`：(违规清单, 逃生数, 文件数)。"""
    files = tracked_sources(repo)
    violations: list[Violation] = []
    escapes = 0
    for path in files:
        scan = scan_file(path, repo, max_lines)
        violations.extend(scan.violations)
        escapes += scan.escapes
    return violations, escapes, len(files)


# ─── 输出 ────────────────────────────────────────────────────────


def report(violations: list[Violation], escapes: int, files: int) -> int:
    """打印结果并返回退出码。"""
    if not violations:
        print(
            f"✅ comment budget passed: {files} 个文件、0 个超长注释块（>{MAX_LINES} 行）"
            f"，escape 标记 {escapes} 处"
        )
        return 0
    print(
        f"❌ 注释块超长（>{MAX_LINES} 行）：{len(violations)} 处（扫描 {files} 个文件）"
    )
    for found in violations:
        where = f"{found.path}:{found.start}-{found.end}"
        note = f" —— {found.note}" if found.note else ""
        print(f"   {where}  {found.lines} 行{note}")
    print("   规则：连续纯注释行 ≤3 行，只留不变量 / 为什么 / 来源（issue、PR 号）。")
    print(
        "   确实需要更长（协议契约 / 表格式常量 / 逐条清单）：在块内加一行带理由的标记\n"
        "     # wing: long-comment-ok <为什么这个块必须长>\n"
        "     // wing: long-comment-ok <为什么这个块必须长>"
    )
    return 1


# ─── 离线自检 ────────────────────────────────────────────────────


def _sample(lines: list[str]) -> str:
    return "\n".join(lines) + "\n"


def _case(check: list[str], name: str, got: object, want: object) -> None:
    ok = got == want
    check.append(f"[selftest] {'ok  ' if ok else 'FAIL'} {name} = {got!r}")
    if not ok:
        print(f"      want {want!r}", file=sys.stderr)


def _selftest_scan_rules(check: list[str]) -> None:
    def spans(text: str, lang: str) -> list[tuple[int, int, int]]:
        scan = scan_text("x", text, lang)
        return [(item.start, item.end, item.lines) for item in scan.violations]

    # Python：3 行过 / 4 行红
    _case(check, "py 3 行", spans(_sample(["# a", "# b", "# c"]), "py"), [])
    _case(
        check,
        "py 4 行",
        spans(_sample(["# a", "# b", "# c", "# d"]), "py"),
        [(1, 4, 4)],
    )
    # 空行拆块：两块各 3 行都过
    _case(
        check,
        "py 空行拆块",
        spans(_sample(["# a", "# b", "# c", "", "# d", "# e", "# f"]), "py"),
        [],
    )
    # 代码行拆块
    _case(
        check,
        "py 代码行拆块",
        spans(_sample(["# a", "# b", "# c", "x = 1", "# a", "# b", "# c"]), "py"),
        [],
    )
    # shebang 不算注释行
    _case(
        check,
        "py shebang+3 行",
        spans(_sample(["#!/usr/bin/env python3", "# a", "# b", "# c"]), "py"),
        [],
    )
    _case(
        check,
        "py shebang+4 行",
        spans(_sample(["#!/usr/bin/env python3", "# a", "# b", "# c", "# d"]), "py"),
        [(2, 5, 4)],
    )
    # 内联注释（代码行尾）不算
    _case(
        check,
        "py 内联注释",
        spans(_sample([f"x = {i}  # 内联 {i}" for i in range(6)]), "py"),
        [],
    )
    # docstring / 字符串里的 `#` 行不算
    docstring = _sample(['"""', "# a", "# b", "# c", "# d", '"""'])
    _case(check, "py docstring", spans(docstring, "py"), [])
    string_literal = _sample(['S = """', "# a", "# b", "# c", "# d", '"""'])
    _case(check, "py 字符串字面量", spans(string_literal, "py"), [])
    # 逃生标记：块内任意一行，带理由即免检
    escaped = _sample(
        ["# a", "# b", "# wing: long-comment-ok 协议契约：字段对照逐条列", "# c", "# d"]
    )
    _case(check, "py 逃生", spans(escaped, "py"), [])
    no_reason = _sample(["# a", "# b", "# wing: long-comment-ok", "# c", "# d"])
    _case(
        check,
        "py 逃生缺理由",
        [(a, b, n) for a, b, n in spans(no_reason, "py")],
        [(1, 5, 5)],
    )
    short_reason = _sample(["# a", "# wing: long-comment-ok -", "# c", "# d"])
    _case(check, "py 逃生理由过短", spans(short_reason, "py"), [(1, 4, 4)])

    # Rust：普通 `//` 块 3 行过 / 4 行红
    _case(check, "rs 3 行", spans(_sample(["// a", "// b", "// c"]), "rs"), [])
    _case(
        check,
        "rs 4 行",
        spans(_sample(["// a", "// b", "// c", "// d"]), "rs"),
        [(1, 4, 4)],
    )
    # 文档注释不纳入：`///` / `//!` 多长都不算
    _case(
        check,
        "rs /// 文档",
        spans(_sample(["/// a", "/// b", "/// c", "/// d", "/// e"]), "rs"),
        [],
    )
    _case(
        check,
        "rs //! 文档",
        spans(_sample(["//! a", "//! b", "//! c", "//! d"]), "rs"),
        [],
    )
    # 文档注释不与普通注释合并成块
    _case(
        check,
        "rs /// 与 // 不合并",
        spans(_sample(["/// a", "/// b", "// x", "// y"]), "rs"),
        [],
    )
    _case(
        check,
        "rs /// 之后的 // 块",
        spans(_sample(["/// a", "// x", "// y", "// z", "// w"]), "rs"),
        [(2, 5, 4)],
    )
    # 缩进的 `//` 块照样算
    _case(
        check,
        "rs 缩进块",
        spans(_sample(["    // a", "    // b", "    // c", "    // d"]), "rs"),
        [(1, 4, 4)],
    )
    # 内联注释不算
    _case(
        check,
        "rs 内联注释",
        spans(_sample([f"let x{i} = {i}; // 内联 {i}" for i in range(6)]), "rs"),
        [],
    )
    # 逃生标记
    escaped_rs = _sample(
        ["// a", "// wing: long-comment-ok 表格式常量：三列对齐才可读", "// c", "// d"]
    )
    _case(check, "rs 逃生", spans(escaped_rs, "rs"), [])
    # 多行 `/* */` 块注释：3 行过 / 4 行红 / 内联不算
    _case(
        check,
        "rs /* */ 3 行",
        spans(_sample(["/* a", "   b", "   c */"]), "rs"),
        [],
    )
    _case(
        check,
        "rs /* */ 4 行",
        spans(_sample(["/* a", "   b", "   c", "   d */"]), "rs"),
        [(1, 4, 4)],
    )
    _case(
        check,
        "rs /* */ 内联",
        spans(_sample(["let x = 1; /* a", "   b", "   c", "   d", "   e */"]), "rs"),
        [],
    )
    _case(
        check,
        "rs /** */ 文档块",
        spans(_sample(["/** a", " * b", " * c", " * d */"]), "rs"),
        [],
    )
    # 逃生的计数：带标记的块计一次，即使它本身不超长
    _case(
        check,
        "escape 计数",
        scan_text("x", escaped, "py").escapes,
        1,
    )


def _selftest_repo(check: list[str]) -> None:
    """git 端到端：只扫被跟踪、且在扫描面内的源文件。"""
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp)
        long_py = _sample(["# a", "# b", "# c", "# d"])
        (repo / "libs").mkdir()
        (repo / "libs" / "tracked.py").write_text(long_py, encoding="utf-8")
        (repo / "libs" / "untracked.py").write_text(long_py, encoding="utf-8")
        (repo / "crates").mkdir()
        (repo / "crates" / "x.rs").write_text(
            "// a\n// b\n// c\n// d\n", encoding="utf-8"
        )
        (repo / "docs").mkdir()
        (repo / "docs" / "outside.py").write_text(long_py, encoding="utf-8")
        (repo / "libs" / "notes.md").write_text(long_py, encoding="utf-8")
        subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
        subprocess.run(
            [
                "git",
                "add",
                "libs/tracked.py",
                "crates/x.rs",
                "docs/outside.py",
                "libs/notes.md",
            ],
            cwd=repo,
            check=True,
        )
        violations, escapes, files = check_repo(repo)
        got = sorted((item.path, item.start) for item in violations)
        want = [("crates/x.rs", 1), ("libs/tracked.py", 1)]
        _case(check, "git 端到端（只扫跟踪的源文件）", got, want)
        _case(check, "git 端到端文件数", (files, escapes), (2, 0))


def _run_selftest() -> int:
    check: list[str] = []
    _selftest_scan_rules(check)
    _selftest_repo(check)
    for line in check:
        print(line)
    failures = sum(1 for line in check if " FAIL " in line)
    print(f"[selftest] {'ok' if not failures else f'{failures} failure(s)'}")
    return 1 if failures else 0


def main(argv: list[str]) -> int:
    if argv[1:] == ["--selftest"]:
        return _run_selftest()
    if argv[1:]:
        print("usage: comment_budget.py [--selftest]", file=sys.stderr)
        return 2
    repo = Path(__file__).resolve().parents[2]
    violations, escapes, files = check_repo(repo)
    return report(violations, escapes, files)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
