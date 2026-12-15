#!/usr/bin/env python3
"""注释块门禁：连续纯注释行 >3 行、或注释行 >120 显示列，即违规（除非显式登记逃生）。

口径（唯一实现：Makefile 的 check-python 与 CI 的 Python Check 跑的就是它）
----------------------------------------------------------------------------
- **块** = 连续若干行「纯注释行」（行首除空白外只有注释）。空行与代码行都会切断块：两段 3 行
  注释中间夹一个空行是两块、各自合规。
- **两条维度**：每块 ≤3 行，且每行 ≤120 **显示列**（East Asian wide / fullwidth 字符算 2 列——
  中文按字宽计，不是按字符数）。`≤3 行` 不是挤压预算：宁可删内容也别写 250 列的单行。
- **Python**：`#` 注释，词法层判定（`tokenize` 的 COMMENT token）：docstring 与字符串字面量里的
  `#` 行不算，代码行尾的内联注释（`x = 1  # note`）不算。文件首行的 shebang（`#!…`）不算。
- **Rust**：`//` 注释，按词法跳过字符串（含 raw string `r#"…"#`）、字符字面量与（可嵌套的）
  `/* … */` 块注释——它们里面的 `//` 行不是注释。**不含** `///` / `//!` 文档注释（文档是另一种
  体裁，长度不限；它们也不与普通 `//` 块合并计数）。`////` 是普通行注释。行注释之外的体裁
  （`/* … */` 块注释、Makefile / shell / yml / toml 的 `#`）不在本门禁射程内——仓库当前没有
  行首多行的 `/* */` 块注释，将来引入再扩判据。
- 扫描面：`git ls-files` 里的全部 `.py` / `.rs`（含 `.vulture_whitelist.py`、`wing_agent/`，
  排除 `target/`、`.venv/` 等产物目录）。扫到 0 个文件也判红——门禁不许空转。

逃生标记（少数例外专用，不是默认路径）
--------------------------------------
在块**内部**（与块连在同一段注释里，中间不能有空行或代码行）加一行，并在标记之后写明为什么这
个块需要更长 / 更宽：

    # wing: long-comment-ok 协议契约：错误码表与前后端的对应关系逐条列出
    // wing: long-comment-ok vendored 出处与本地改动清单（内联保真度记录）

- 标记须带理由（≥8 个非空白字符）；没理由的标记不授予豁免，块照常按长度 / 宽度判定。
- 允许留长的类别（唯一词表见 ``EXCEPTION_CATEGORIES``）：协议契约（跨语言字段 / 错误码对照）、
  生成的或表格式常量（列对齐才可读）、逐条编号的清单（条目本身就是内容）、vendored 出处与逐字
  保留的上游原文（许可与出处随包走）。
- 其余一律压到 ≤3 行 × ≤120 列：合并、删减，只留不变量 / 为什么 / 来源（issue、PR 号）；别用
  「复述代码」把行数填回来，也别把「为什么」删掉。`///` 文档注释不限长，但不要靠把 `//` 改成
  `///` 绕过门禁。
- 全部例外一眼可查：``git grep -nE '^[^:]+:[0-9]+:\\s*(#|//) wing: long-comment-ok'``
  （本文档与自检里的示例字面量不在注释行里，不会命中）。

用法::

    python3 scripts/ci/comment_budget.py              # 检查（违规即 exit 1）
    python3 scripts/ci/comment_budget.py --selftest   # 离线自检，不读仓库状态
"""

from __future__ import annotations

import contextlib
import io
import re
import subprocess
import sys
import tempfile
import tokenize
import unicodedata
from dataclasses import dataclass
from pathlib import Path

#: 一个纯注释块最多允许的连续行数；一行注释最多允许的显示列数。
MAX_LINES = 3
MAX_COLS = 120

#: 扫描面下限：真仓库有一千多个被跟踪的 `.py` / `.rs`，扫不到这么多就是跑错地方了。
MIN_TRACKED_FILES = 500

#: 产物目录：`git ls-files` 里本不该出现，仍显式排除（子模块 / 手工 add 的兜底）。
EXCLUDED_PARTS = ("target/", ".venv/", "node_modules/")

#: 逃生标记：`# wing: long-comment-ok <理由>`（Rust 用 `//`）；理由最少字符数（非空白）。
ESCAPE_RE = re.compile(r"^\s*(?:#|//)\s*wing:\s*long-comment-ok\b[ \t]*(?P<reason>.*)$")
MIN_REASON_CHARS = 8

#: 允许留长的类别——唯一词表（脚本提示与 AGENTS.md 都指这里，不各写一份）。
EXCEPTION_CATEGORIES = (
    "协议契约（跨语言字段 / 错误码对照）",
    "生成的或表格式常量（列对齐才可读）",
    "逐条编号的清单（条目本身就是内容）",
    "vendored 出处与逐字保留的上游原文",
)


@dataclass(frozen=True)
class Violation:
    """一处违规：一个超长 / 超宽的注释块，或一个不合法的逃生标记。"""

    path: str
    start: int
    end: int
    note: str


@dataclass
class Scan:
    """单文件的扫描结果。"""

    violations: list[Violation]
    escapes: int


# ─── 判据（纯函数：喂文本，出违规）──────────────────────────────


def display_cols(line: str) -> int:
    """一行的显示列数：East Asian wide / fullwidth 记 2 列，其余 1 列。"""
    return sum(2 if unicodedata.east_asian_width(ch) in "WF" else 1 for ch in line)


def _python_comment_lines(text: str) -> list[int]:
    """Python 纯注释行的行号（1 基）：词法层判定，字符串里的 `#` 不算。"""
    lines = text.split("\n")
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


def _is_rust_doc(body: str) -> bool:
    """`///` / `//!` 是文档注释；`////` 是普通行注释。"""
    return body.startswith("//!") or (
        body.startswith("///") and not body.startswith("////")
    )


def _rust_comment_lines(text: str) -> list[int]:
    """Rust 纯行注释的行号（1 基）：按词法跳过字符串 / 字符字面量 / 块注释。"""
    found: list[int] = []
    index = 0
    size = len(text)
    line = 1
    has_code = False  # 本行是否已出现过非空白、非行注释的字符
    while index < size:
        ch = text[index]
        if ch == "\n":
            line += 1
            has_code = False
            index += 1
        elif ch in " \t\r":
            index += 1
        elif text.startswith("/*", index):
            index = _skip_block_comment(text, index, line)
            line = _line_of(text, index)
            has_code = True
        elif text.startswith("//", index):
            end = text.find("\n", index)
            body = text[index : size if end < 0 else end]
            if not has_code and not _is_rust_doc(body):
                found.append(line)
            if end < 0:
                break
            index = end + 1
            line += 1
            has_code = False
        elif ch == '"' or (ch in "bc" and text.startswith('"', index + 1)):
            start = index + (1 if ch == '"' else 2)
            index = _skip_quoted(text, start)
            line = _line_of(text, index)
            has_code = True
        elif ch == "r" and _raw_string_prefix(text, index) >= 0:
            index = _skip_raw_string(text, index)
            line = _line_of(text, index)
            has_code = True
        elif ch == "'" and _char_literal_end(text, index) is not None:
            index = _char_literal_end(text, index) or index + 1
            has_code = True
        else:
            has_code = True
            index += 1
    return found


def _line_of(text: str, index: int) -> int:
    """`index` 处（或它之前）所在的 1 基行号。"""
    return text.count("\n", 0, min(index, len(text))) + 1


def _skip_block_comment(text: str, index: int, _line: int) -> int:
    """跳过（可嵌套的）`/* … */`，返回闭合之后的位置。"""
    depth = 1
    index += 2
    while index < len(text) and depth:
        if text.startswith("/*", index):
            depth += 1
            index += 2
        elif text.startswith("*/", index):
            depth -= 1
            index += 2
        else:
            index += 1
    return index


def _skip_quoted(text: str, index: int) -> int:
    """跳过 `"…"`（可跨行，`\\` 转义），返回闭合之后的位置。"""
    while index < len(text):
        ch = text[index]
        if ch == "\\":
            index += 2
            continue
        index += 1
        if ch == '"':
            return index
    return index


def _raw_string_prefix(text: str, index: int) -> int:
    """`r` / `br` / `cr` 后面跟 `#*"` 时返回 `#` 的个数（0 起）；不是 raw string 返回 -1。"""
    cursor = index
    if text.startswith("r", index):
        cursor = index + 1
    elif text[index] in "bc" and text.startswith("r", index + 1):
        cursor = index + 2
    else:
        return -1
    hashes = 0
    while cursor < len(text) and text[cursor] == "#":
        hashes += 1
        cursor += 1
    return hashes if cursor < len(text) and text[cursor] == '"' else -1


def _skip_raw_string(text: str, index: int) -> int:
    """跳过 `r#"…"#`，返回闭合之后的位置。"""
    hashes = _raw_string_prefix(text, index)
    cursor = text.index('"', index) + 1
    closing = '"' + "#" * hashes
    end = text.find(closing, cursor)
    return len(text) if end < 0 else end + len(closing)


def _char_literal_end(text: str, index: int) -> int | None:
    """`'x'` / `'\\n'` / `'\\u{…}'` 返回闭合之后的位置；生命周期（`'a`）返回 None。"""
    cursor = index + 1
    if cursor >= len(text):
        return None
    if text[cursor] == "\\":
        end = text.find("'", cursor + 1, cursor + 12)
        return None if end < 0 else end + 1
    if cursor + 1 < len(text) and text[cursor] not in "'\n" and text[cursor + 1] == "'":
        return cursor + 2
    return None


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


def scan_text(
    path: str,
    text: str,
    lang: str,
    max_lines: int = MAX_LINES,
    max_cols: int = MAX_COLS,
) -> Scan:
    """扫一份源码文本；`lang` ∈ {"py", "rs"}。"""
    lines = text.split("\n")
    numbers = _python_comment_lines(text) if lang == "py" else _rust_comment_lines(text)
    violations: list[Violation] = []
    escapes = 0
    for run in _runs(numbers):
        marked, ok = _escape_reason(lines, run[0], run[-1])
        if marked and ok:
            escapes += 1
            continue
        problems: list[Violation] = []
        if len(run) > max_lines:
            problems.append(
                Violation(path, run[0], run[-1], f"{len(run)} 行 > {max_lines} 行")
            )
        for number in run:
            width = display_cols(lines[number - 1])
            if width > max_cols:
                problems.append(
                    Violation(path, number, number, f"{width} 列 > {max_cols} 列")
                )
        if not problems:
            continue
        if marked:
            problems = [
                Violation(
                    item.path,
                    item.start,
                    item.end,
                    f"逃生标记缺理由（≥{MIN_REASON_CHARS} 字符）；{item.note}",
                )
                for item in problems
            ]
        violations.extend(problems)
    return Scan(violations, escapes)


def scan_file(path: Path, repo: Path, max_lines: int = MAX_LINES) -> Scan:
    """扫一个文件；读不出 / 分词失败要报错，不静默放过。"""
    rel = path.relative_to(repo).as_posix()
    lang = "py" if path.suffix == ".py" else "rs"
    try:
        text = path.read_text(encoding="utf-8-sig")
    except (OSError, UnicodeDecodeError) as error:
        return Scan([Violation(rel, 0, 0, f"读不出：{error}")], 0)
    try:
        return scan_text(rel, text, lang, max_lines)
    except (tokenize.TokenError, IndentationError) as error:
        return Scan([Violation(rel, 0, 0, f"分词失败（语法错误？）：{error}")], 0)


# ─── 文件集合（git 跟踪的 .py / .rs）──────────────────────────────


def tracked_sources(repo: Path) -> list[Path]:
    """`repo` 里被 git 跟踪的 `.py` / `.rs`（排除产物目录）。"""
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
        if name.endswith((".py", ".rs"))
        and not any(part in name for part in EXCLUDED_PARTS)
    ]


def check_repo(
    repo: Path,
    max_lines: int = MAX_LINES,
    max_cols: int = MAX_COLS,
    min_files: int = 0,
) -> tuple[list[Violation], int, int]:
    """扫整个 `repo`：(违规清单, 逃生数, 文件数)。"""
    try:
        files = tracked_sources(repo)
    except (OSError, subprocess.CalledProcessError) as error:
        return [Violation(".", 0, 0, f"列不出被跟踪的源文件：{error}")], 0, 0
    if len(files) < min_files:
        note = f"扫描面只有 {len(files)} 个 .py/.rs（下限 {min_files}）——在非 checkout 目录里跑？"
        return [Violation(".", 0, 0, note)], 0, len(files)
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
            f"comment budget: {files} 个文件、0 处违规"
            f"（≤{MAX_LINES} 行 / ≤{MAX_COLS} 列），escape 标记 {escapes} 处"
        )
        return 0
    print(
        f"❌ comment budget: {len(violations)} 处违规"
        f"（扫描 {files} 个文件；上限 {MAX_LINES} 行 / {MAX_COLS} 列）"
    )
    for found in violations:
        print(f"   {found.path}:{found.start}-{found.end}  {found.note}")
    print(
        f"   规则：连续纯注释行 ≤{MAX_LINES} 行、每行 ≤{MAX_COLS} 显示列，只留不变量 / 为什么 / 来源。"
    )
    print(
        "   确实需要更长 / 更宽（"
        + "、".join(EXCEPTION_CATEGORIES)
        + "）：在块内加一行"
    )
    print(
        "     # wing: long-comment-ok <为什么这个块必须长>   （Rust 用 `//`；标记须与块连在同一段）"
    )
    return 1


# ─── 离线自检 ────────────────────────────────────────────────────


def _sample(lines: list[str]) -> str:
    return "\n".join(lines) + "\n"


class Checker:
    """自检用例记账：显式计数，不从打印出来的字符串反解析。"""

    def __init__(self) -> None:
        self.failures = 0
        self.total = 0

    def case(self, name: str, got: object, want: object) -> None:
        self.total += 1
        if got == want:
            print(f"[selftest] ok   {name} = {got!r}")
            return
        self.failures += 1
        print(f"[selftest] FAIL {name} = {got!r}")
        print(f"      want {want!r}")


def _spans(text: str, lang: str, **kwargs: int) -> list[tuple[int, int]]:
    return [
        (item.start, item.end)
        for item in scan_text("x", text, lang, **kwargs).violations
    ]


def _selftest_python(check: Checker) -> None:
    check.case("py 3 行", _spans(_sample(["# a", "# b", "# c"]), "py"), [])
    check.case("py 4 行", _spans(_sample(["# a", "# b", "# c", "# d"]), "py"), [(1, 4)])
    check.case(
        "py 空行拆块",
        _spans(_sample(["# a", "# b", "# c", "", "# d", "# e", "# f"]), "py"),
        [],
    )
    check.case(
        "py 代码行拆块",
        _spans(_sample(["# a", "# b", "# c", "x = 1", "# a", "# b", "# c"]), "py"),
        [],
    )
    check.case(
        "py shebang+3 行",
        _spans(_sample(["#!/usr/bin/env python3", "# a", "# b", "# c"]), "py"),
        [],
    )
    check.case(
        "py shebang+4 行",
        _spans(_sample(["#!/usr/bin/env python3", "# a", "# b", "# c", "# d"]), "py"),
        [(2, 5)],
    )
    inline = _sample([f"x = {i}  # 内联 {i}" for i in range(6)])
    check.case("py 内联注释", _spans(inline, "py"), [])
    check.case(
        "py docstring",
        _spans(_sample(['"""', "# a", "# b", "# c", "# d", '"""']), "py"),
        [],
    )
    literal = _sample(['S = """', "# a", "# b", "# c", "# d", '"""'])
    check.case("py 字符串字面量", _spans(literal, "py"), [])
    escaped = _sample(
        ["# a", "# b", "# wing: long-comment-ok 协议契约：字段对照逐条列", "# c", "# d"]
    )
    check.case("py 逃生", _spans(escaped, "py"), [])
    no_reason = _sample(["# a", "# b", "# wing: long-comment-ok", "# c", "# d"])
    check.case("py 逃生缺理由", _spans(no_reason, "py"), [(1, 5)])
    short_reason = _sample(["# a", "# wing: long-comment-ok 短", "# c", "# d"])
    check.case("py 逃生理由过短", _spans(short_reason, "py"), [(1, 4)])
    short_block = _sample(["# a", "# wing: long-comment-ok", "# c"])
    check.case("py 短块带坏标记仍算过", _spans(short_block, "py"), [])
    wide = _sample(["# " + "字" * 59, "# b"])
    check.case("py 宽度 120 列整", _spans(wide, "py"), [])
    too_wide = _sample(["# " + "字" * 60, "# b"])
    check.case("py 宽度超 120 列", _spans(too_wide, "py"), [(1, 1)])
    narrow_ascii = _sample(["# " + "a" * 118, "# b"])
    check.case("py ASCII 118 列整", _spans(narrow_ascii, "py"), [])
    check.case(
        "py 逃生覆盖宽度",
        _spans(
            _sample(["# " + "字" * 61, "# wing: long-comment-ok 表格式常量列对齐"]),
            "py",
        ),
        [],
    )
    check.case("escape 计数", scan_text("x", escaped, "py").escapes, 1)


def _selftest_rust(check: Checker) -> None:
    check.case("rs 3 行", _spans(_sample(["// a", "// b", "// c"]), "rs"), [])
    check.case(
        "rs 4 行", _spans(_sample(["// a", "// b", "// c", "// d"]), "rs"), [(1, 4)]
    )
    check.case(
        "rs 空行拆块",
        _spans(_sample(["// a", "// b", "// c", "", "// d", "// e", "// f"]), "rs"),
        [],
    )
    check.case(
        "rs 代码行拆块",
        _spans(
            _sample(["// a", "// b", "// c", "let x = 1;", "// a", "// b", "// c"]),
            "rs",
        ),
        [],
    )
    check.case(
        "rs /// 文档", _spans(_sample(["/// a", "/// b", "/// c", "/// d"]), "rs"), []
    )
    check.case(
        "rs //! 文档", _spans(_sample(["//! a", "//! b", "//! c", "//! d"]), "rs"), []
    )
    check.case(
        "rs /// 与 // 不合并",
        _spans(_sample(["/// a", "/// b", "// x", "// y"]), "rs"),
        [],
    )
    check.case(
        "rs //! 与 // 不合并",
        _spans(_sample(["//! a", "//! b", "// x", "// y"]), "rs"),
        [],
    )
    check.case(
        "rs /// 之后的 // 块",
        _spans(_sample(["/// a", "// x", "// y", "// z", "// w"]), "rs"),
        [(2, 5)],
    )
    check.case(
        "rs //// 是普通行注释",
        _spans(_sample(["//// a", "//// b", "//// c", "//// d"]), "rs"),
        [(1, 4)],
    )
    check.case(
        "rs 缩进块",
        _spans(_sample(["    // a", "    // b", "    // c", "    // d"]), "rs"),
        [(1, 4)],
    )
    inline = _sample([f"let x{i} = {i}; // 内联 {i}" for i in range(6)])
    check.case("rs 内联注释", _spans(inline, "rs"), [])
    raw = _sample(['let s = r#"', "// a", "// b", "// c", "// d", '"#;'])
    check.case("rs raw string 里的 // 行", _spans(raw, "rs"), [])
    quoted = _sample(['let s = "', "// a", "// b", "// c", "// d", '";'])
    check.case("rs 多行字符串里的 // 行", _spans(quoted, "rs"), [])
    block = _sample(["/*", "// a", "// b", "// c", "// d", "*/"])
    check.case("rs 块注释里的 // 行", _spans(block, "rs"), [])
    nested = _sample(["/* outer", "/* inner */", "// a", "// b", "// c", "*/"])
    check.case("rs 嵌套块注释", _spans(nested, "rs"), [])
    charlit = _sample(["let q = '\"';", "// a", "// b", "// c", "// d"])
    check.case("rs 字符字面量后的注释块", _spans(charlit, "rs"), [(2, 5)])
    lifetime = _sample(["fn f<'a>(x: &'a str) {}", "// a", "// b", "// c", "// d"])
    check.case("rs 生命周期后的注释块", _spans(lifetime, "rs"), [(2, 5)])
    escaped = _sample(
        ["// a", "// wing: long-comment-ok 表格式常量：三列对齐才可读", "// c", "// d"]
    )
    check.case("rs 逃生", _spans(escaped, "rs"), [])
    wide = _sample(["// " + "a" * 117])
    check.case("rs 宽度 120 列整", _spans(wide, "rs"), [])
    check.case("rs 宽度超 120 列", _spans(_sample(["// " + "a" * 118]), "rs"), [(1, 1)])


def _selftest_errors(check: Checker) -> None:
    """错误路径：读不出 / 分词失败 / 列不出文件都要报出来，不静默放过。"""
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp)
        broken = repo / "broken.py"
        broken.write_text('S = """unterminated\n# a\n# b\n# c\n# d\n', encoding="utf-8")
        scan = scan_file(broken, repo)
        check.case(
            "分词失败报违规",
            [v.note.split("（")[0] for v in scan.violations],
            ["分词失败"],
        )
        missing = repo / "missing.py"
        check.case(
            "读不出报违规",
            [v.note.startswith("读不出") for v in scan_file(missing, repo).violations],
            [True],
        )
        check.case(
            "非 git 目录报违规",
            [v.note.split("：")[0] for v in check_repo(repo)[0]],
            ["列不出被跟踪的源文件"],
        )


def _selftest_repo(check: Checker) -> None:
    """git 端到端：只扫被跟踪的 `.py` / `.rs`，排除产物目录；扫描面过小判红。"""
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
        (repo / "target").mkdir()
        (repo / "target" / "gen.rs").write_text(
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
                "target/gen.rs",
                "docs/outside.py",
                "libs/notes.md",
            ],
            cwd=repo,
            check=True,
        )
        violations, escapes, files = check_repo(repo)
        got = sorted((item.path, item.start) for item in violations)
        want = [("crates/x.rs", 1), ("docs/outside.py", 1), ("libs/tracked.py", 1)]
        check.case("git 端到端（跟踪的 .py/.rs、排除 target）", got, want)
        check.case("git 端到端文件数", (files, escapes), (3, 0))
        guard = check_repo(repo, min_files=50)[0]
        check.case(
            "扫描面过小判红",
            [v.note.split("（")[0] for v in guard],
            ["扫描面只有 3 个 .py/.rs"],
        )


def _selftest_report(check: Checker) -> None:
    """退出码与输出：通过 0 / 违规 1 / 用法错 2（输出在自检里静音，免得混进 make 的 ✅/❌ 摘要）。"""
    with contextlib.redirect_stdout(io.StringIO()):
        passed = report([], 3, 1000)
        failed = report([Violation("a.py", 1, 4, "4 行 > 3 行")], 0, 1000)
    check.case("report 通过 exit 0", passed, 0)
    check.case("report 违规 exit 1", failed, 1)
    check.case("usage 错 exit 2", main(["comment_budget.py", "--bogus"]), 2)


def _selftest_wiring(check: Checker) -> None:
    """接线：`make check-python` 必须真的会跑这个门禁与它的自检。"""
    repo = Path(__file__).resolve().parents[2]
    if not (repo / "Makefile").is_file():
        print("[selftest] skip wiring（找不到 Makefile）")
        return
    try:
        printed = subprocess.run(
            ["make", "-n", "check-python"],
            cwd=repo,
            capture_output=True,
            text=True,
        ).stdout
    except OSError:
        print("[selftest] skip wiring（找不到 make）")
        return
    check.case("接线：make check-python 跑门禁", "comment_budget.py" in printed, True)
    check.case(
        "接线：make check-python 跑自检",
        "comment_budget.py --selftest" in printed,
        True,
    )


def _run_selftest() -> int:
    check = Checker()
    _selftest_python(check)
    _selftest_rust(check)
    _selftest_errors(check)
    _selftest_repo(check)
    _selftest_report(check)
    _selftest_wiring(check)
    print(f"[selftest] {check.total - check.failures}/{check.total} ok")
    return 1 if check.failures else 0


def main(argv: list[str]) -> int:
    if argv[1:] == ["--selftest"]:
        return _run_selftest()
    if argv[1:]:
        print("usage: comment_budget.py [--selftest]", file=sys.stderr)
        return 2
    repo = Path(__file__).resolve().parents[2]
    violations, escapes, files = check_repo(repo, min_files=MIN_TRACKED_FILES)
    return report(violations, escapes, files)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
