"""probe 源码门禁 —— 两条纪律，都靠 AST 扫描而不是正则：

1. **import 门禁**（`libs/wing-probe/` 全树）：禁止 probe 代码 import 产品运行时（``wing`` /
   ``wing.*``）。为什么需要：probe 的价值在于"站在系统外面"——只经公开 HTTP / WS 协议压后端。
   一旦 probe 里出现 ``import wing``，probe 就与实现共享了内部结构，"两边一起改、
   漂移抓不到"的测试退化会重新出现，而且这类退化是静默的（测试照常绿）。

2. **场景隔离门禁**（`scenarios/`，见 :func:`scan_side_effects`）：禁止场景**直接**写
   本进程的环境或工作目录（``os.environ`` 的赋值 / 删除 / 写方法、``os.putenv``、``os.chdir``）。
   场景按文件并行跑（xdist），进程级全局状态一改就串到别的场景；网关子进程的环境应该经
   ``env=`` 显式传给它。要临时改环境请用 pytest 的 ``monkeypatch``（自动回滚，不构成泄漏），
   它不在本门禁的判据内——门禁管的是「改了不还」。

   第 1 条的扫描面是 ``libs/wing-probe/`` 下全部 Python 源码（``wing_probe/`` / ``scenarios/`` /
   ``tests/``），第 2 条只看 ``scenarios/``（``tests/`` 里的合成样例要能写违规代码）。

本模块用 AST 扫描（不是正则、不是字符串匹配）检出以下导入形态：

- ``import wing`` / ``import wing.event``
- ``from wing.event import …`` / ``from wing import …``
- 字符串导入入口：``importlib.import_module("wing.runtime")``、
  ``importlib.__import__("wing…")``、``__import__("wing…")``、
  ``builtins.__import__("wing…")``（含 ``name=`` 关键字与纯字面量拼接
  ``"wing" + ".runtime"``）；
- **别名追踪**（词法层改名）：``import importlib as il; il.import_module("wing…")``、
  ``from importlib import import_module as im; im("wing…")``、
  ``import builtins as b; b.__import__("wing…")``。

**明确接受的残余风险**：运行时才能定名的形态——``"".join([...])``、
f-string、变量、``*args`` 展开、``getattr(importlib, "import_module")``、
以及赋值重绑定（``f = importlib.import_module; f("wing…")``）。这些需要真正的
执行或数据流分析，静态门禁不猜；它们是刻意绕过，review 可发现。

允许清单：``wing_probe``（自身）、``wing_sdk``（面向外部宿主的独立包，
probe driver 的合法入口）与一切第三方包。禁用面是"模块名恰为 ``wing``
或以 ``wing.`` 开头"，因此 ``wing_probe`` / ``wing_sdk`` 天然不被误伤。

门禁在每次测试运行中自证：``tests/test_no_wing_imports.py`` 扫描
``libs/wing-probe/`` 下全部 Python 源码（``wing_probe/`` / ``scenarios/`` /
``tests/``），任何违规即红。
"""

from __future__ import annotations

import ast
from collections.abc import Iterator, Sequence
from dataclasses import dataclass
from pathlib import Path

#: 被禁模块的根名（恰为它或以 ``它.`` 开头即违规）。
FORBIDDEN_ROOT = "wing"

#: 允许的 wing 系模块（显式列出，供报告与自测引用）。
ALLOWED_MODULES: tuple[str, ...] = ("wing_probe", "wing_sdk")

#: 扫描目录时跳过的目录名（缓存 / 虚拟环境 / 依赖）。
EXCLUDED_DIRS: frozenset[str] = frozenset(
    {
        ".git",
        ".mypy_cache",
        ".pytest_cache",
        ".ruff_cache",
        ".ty_cache",
        ".venv",
        "__pycache__",
        "node_modules",
    }
)

#: 本包根目录（``libs/wing-probe/``）；仓库内测试用它作扫描根。
PKG_ROOT: Path = Path(__file__).resolve().parent.parent

#: 检出 JSON 字符串形式导入的规范名（``importlib.import_module`` 等）。
#: ``importlib.__import__`` 与 ``builtins.__import__`` 是同一入口的两个写法，
#: 一并堵住（零成本，属"静态可写"而非"动态拼接"）。
_STRING_IMPORT_CALLS: frozenset[str] = frozenset(
    {
        "import_module",
        "importlib.import_module",
        "importlib.__import__",
        "__import__",
        "builtins.__import__",
    }
)

#: 提供字符串导入入口的模块 → 其入口属性名（别名追踪的规范化依据：
#: ``from importlib import import_module as im`` / ``import importlib as il``）。
_STRING_IMPORT_SOURCES: dict[str, frozenset[str]] = {
    "importlib": frozenset({"import_module", "__import__"}),
    "builtins": frozenset({"__import__"}),
}


#: 违规项的 category：两条纪律各一个（报告文案据此措辞）。
CATEGORY_IMPORT = "import"
CATEGORY_SIDE_EFFECT = "side effect"


@dataclass(frozen=True)
class Violation:
    """一处源码违规。``category`` 是哪条纪律（导入 / 场景副作用），``kind`` 见 ``KIND_*``。"""

    path: str
    lineno: int
    col_offset: int
    kind: str
    target: str
    line: str = ""
    category: str = CATEGORY_IMPORT

    def __str__(self) -> str:
        where = f"{self.path}:{self.lineno}:{self.col_offset}"
        detail = f" → {self.line.strip()}" if self.line.strip() else ""
        return (
            f"{where}: forbidden {self.category} ({self.kind}) of "
            f"'{self.target}'{detail}"
        )


KIND_IMPORT = "import"
KIND_FROM_IMPORT = "from-import"
KIND_IMPORT_MODULE = "importlib.import_module"
KIND_DUNDER_IMPORT = "__import__"


def is_forbidden(module: str) -> bool:
    """``wing`` 与 ``wing.*`` 违规；``wing_probe`` / ``wing_sdk`` 不违规。"""
    return module == FORBIDDEN_ROOT or module.startswith(f"{FORBIDDEN_ROOT}.")


def _static_str(node: ast.AST) -> str | None:
    """常量字符串（含纯字面量拼接），无法静态求值返回 None。"""
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        left = _static_str(node.left)
        right = _static_str(node.right)
        if left is not None and right is not None:
            return left + right
    return None


def _call_name(node: ast.Call) -> str | None:
    """被调用者的点分名（``import_module`` / ``importlib.import_module``）。"""
    func = node.func
    if isinstance(func, ast.Name):
        return func.id
    if isinstance(func, ast.Attribute):
        base = func.value
        if isinstance(base, ast.Name):
            return f"{base.id}.{func.attr}"
        if isinstance(base, ast.Attribute) and isinstance(base.value, ast.Name):
            return f"{base.value.id}.{base.attr}.{func.attr}"
    return None


class ImportAliases:
    """``import X as y`` / ``from X import f as g`` 的别名表（规范化静态可写的改名形态）。

    只追踪**字符串导入入口**相关的最小集合——`import importlib as il` →
    ``il`` 视作 ``importlib``；`from importlib import import_module as im` →
    ``im`` 视作 ``importlib.import_module``。别名表是"词法层改名"，
    与 `f = importlib.import_module` 这类**赋值重绑定**不同（后者属残余风险，
    见模块 docstring）。
    """

    def __init__(self) -> None:
        self.modules: dict[str, str] = {}
        """本地模块名 → 规范模块名（``il`` → ``importlib``）。"""
        self.functions: dict[str, str] = {}
        """本地函数名 → 规范点分名（``im`` → ``importlib.import_module``）。"""

    def collect(self, tree: ast.AST) -> None:
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for alias in node.names:
                    if alias.asname and alias.name in _STRING_IMPORT_SOURCES:
                        self.modules[alias.asname] = alias.name
            elif isinstance(node, ast.ImportFrom):
                if node.level != 0 or node.module not in _STRING_IMPORT_SOURCES:
                    continue
                entries = _STRING_IMPORT_SOURCES[node.module]
                for alias in node.names:
                    if alias.name in entries:
                        # `as` 可选：不带别名时函数名本身已在规范集合里。
                        self.functions[alias.asname or alias.name] = (
                            f"{node.module}.{alias.name}"
                        )

    def resolve(self, dotted: str) -> str:
        """把点分名按别名表规范化（无别名即原样返回）。"""
        if dotted in self.functions:
            return self.functions[dotted]
        head, separator, rest = dotted.partition(".")
        if separator and head in self.modules:
            return f"{self.modules[head]}.{rest}"
        return dotted


def _call_string_arg(node: ast.Call) -> str | None:
    """字符串形式导入的第一个参数（位置参数或 ``name=``）。"""
    if node.args:
        return _static_str(node.args[0])
    for keyword in node.keywords:
        if keyword.arg in (None, "name"):
            return _static_str(keyword.value)
    return None


def scan_source(source: str, *, path: str = "<string>") -> list[Violation]:
    """扫描一段源码，返回全部违规（按行号排序）。

    语法错误不做处理（返回空列表）——那是编译期 / ruff 的职责，门禁只认
    可解析代码里的导入形态。
    """
    try:
        tree = ast.parse(source, filename=path)
    except SyntaxError:
        return []

    lines = source.splitlines()
    found: list[Violation] = []
    aliases = ImportAliases()
    aliases.collect(tree)

    def record(node: ast.AST, kind: str, target: str) -> None:
        lineno = getattr(node, "lineno", 1)
        col = getattr(node, "col_offset", 0)
        text = lines[lineno - 1] if 0 < lineno <= len(lines) else ""
        found.append(Violation(path, lineno, col, kind, target, text))

    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                if is_forbidden(alias.name):
                    record(node, KIND_IMPORT, alias.name)
        elif isinstance(node, ast.ImportFrom):
            # level > 0 是相对导入（不可能是 wing 产品包）。
            if node.level == 0 and node.module and is_forbidden(node.module):
                record(node, KIND_FROM_IMPORT, node.module)
        elif isinstance(node, ast.Call):
            name = _call_name(node)
            if name is None:
                continue
            canonical = aliases.resolve(name)
            if canonical not in _STRING_IMPORT_CALLS:
                continue
            target = _call_string_arg(node)
            if target is not None and is_forbidden(target):
                kind = (
                    KIND_DUNDER_IMPORT
                    if canonical.endswith("__import__")
                    else KIND_IMPORT_MODULE
                )
                record(node, kind, target)

    found.sort(key=lambda v: (v.lineno, v.col_offset))
    return found


def scan_file(path: str | Path) -> list[Violation]:
    """扫描单个文件（读取失败按空处理——门禁不掩盖 I/O 错误另有测试兜底）。"""
    file_path = Path(path)
    try:
        source = file_path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return []
    return scan_source(source, path=str(file_path))


def iter_python_files(
    root: str | Path,
    *,
    excluded_dirs: frozenset[str] = EXCLUDED_DIRS,
) -> Iterator[Path]:
    """遍历源码树下的全部 ``*.py``（跳过缓存 / 虚拟环境目录），按路径排序。"""
    base = Path(root)
    files: list[Path] = []
    for path in base.rglob("*.py"):
        if any(part in excluded_dirs for part in path.relative_to(base).parts):
            continue
        if path.is_file():
            files.append(path)
    yield from sorted(files)


def scan_tree(
    root: str | Path,
    *,
    excluded_dirs: frozenset[str] = EXCLUDED_DIRS,
) -> list[Violation]:
    """扫描整个源码树（``wing_probe/`` + ``scenarios/`` + ``tests/``）。"""
    violations: list[Violation] = []
    for path in iter_python_files(root, excluded_dirs=excluded_dirs):
        violations.extend(scan_file(path))
    return violations


def _render(violations: Sequence[Violation], *, header: str, empty: str) -> str:
    """违规清单的可读报告（``header`` 里的 ``{count}`` 会被替换）。"""
    if not violations:
        return empty
    return "\n".join(
        [header.format(count=len(violations)), *(f"  {v}" for v in violations)]
    )


def format_violations(violations: Sequence[Violation]) -> str:
    """导入门禁的违规报告。"""
    return _render(
        violations,
        header=(
            "{count} forbidden import(s) "
            f"(probe code must not import '{FORBIDDEN_ROOT}'; "
            f"allowed: {', '.join(ALLOWED_MODULES)}):"
        ),
        empty="no forbidden imports found",
    )


def check_tree(root: str | Path) -> str:
    """扫描 + 渲染报告：便于测试 / 脚本一行拿到可读结论。"""
    return format_violations(scan_tree(root))


# ── 场景隔离门禁 ──────────────────────────────────────────────

#: 场景根目录（第 2 条纪律的扫描面）。
SCENARIOS_DIR: Path = PKG_ROOT / "scenarios"

KIND_ENVIRON_ASSIGN = "environ-write"
KIND_ENVIRON_DELETE = "environ-delete"
KIND_ENVIRON_MUTATE = "environ-mutate"
KIND_PUTENV = "putenv"
KIND_CHDIR = "chdir"

#: 被禁的 `os` 成员 → 违规 kind。`os.environ` 单独走赋值 / 删除 / 方法调用的判定。
_MUTATING_CALLS: dict[str, str] = {
    "os.putenv": KIND_PUTENV,
    "os.chdir": KIND_CHDIR,
}

#: `os.environ` 上的写方法（与下标赋值同一类改动，别让「换个写法」绕过门禁）。
_ENVIRON_WRITE_METHODS: frozenset[str] = frozenset(
    {"update", "setdefault", "pop", "popitem", "clear"}
)


def _os_aliases(tree: ast.AST) -> dict[str, str]:
    """``os`` 及其成员的本地名 → 规范名（``o`` → ``os``，``env`` → ``os.environ``）。"""
    aliases: dict[str, str] = {}
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                if alias.name == "os":
                    aliases[alias.asname or "os"] = "os"
        elif (
            isinstance(node, ast.ImportFrom) and node.module == "os" and node.level == 0
        ):
            for alias in node.names:
                if alias.name in ("environ", "putenv", "chdir"):
                    aliases[alias.asname or alias.name] = f"os.{alias.name}"
    return aliases


def _canonical(node: ast.expr, aliases: dict[str, str]) -> str | None:
    """表达式 → 规范点分名（``o.environ`` → ``os.environ``）；认不出返回 None。"""
    if isinstance(node, ast.Name):
        return aliases.get(node.id)
    if isinstance(node, ast.Attribute):
        base = _canonical(node.value, aliases)
        return None if base is None else f"{base}.{node.attr}"
    return None


def _environ_targets(nodes: list[ast.expr], aliases: dict[str, str]) -> bool:
    return any(
        isinstance(node, ast.Subscript)
        and _canonical(node.value, aliases) == "os.environ"
        for node in nodes
    )


def scan_side_effects(source: str, *, path: str = "<string>") -> list[Violation]:
    """扫描一段源码，返回全部「改本进程全局状态」的操作（按行号排序）。

    判据，全部是 AST 形态：

    - ``os.environ[...] = …`` / ``del os.environ[...]`` / ``os.environ.update(…)`` 这类写方法
      （含 ``import os as o`` 与 ``from os import environ`` 这类改名）；
    - ``os.putenv(…)``；
    - ``os.chdir(…)``。

    只认**直接**写 ``os.*``：pytest 的 ``monkeypatch.setenv``（自动回滚）是允许的写法，
    不在判据内。语法错误不做处理（返回空列表）——编译期 / ruff 的职责。残余风险与 import
    门禁同款：运行时才能定名的形态（``getattr(os, name)(…)``、``f = os.chdir; f(…)``、
    ``exec``）静态不猜。
    """
    try:
        tree = ast.parse(source, filename=path)
    except SyntaxError:
        return []

    lines = source.splitlines()
    aliases = _os_aliases(tree)
    found: list[Violation] = []

    def record(node: ast.AST, kind: str, target: str) -> None:
        lineno = getattr(node, "lineno", 1)
        col = getattr(node, "col_offset", 0)
        text = lines[lineno - 1] if 0 < lineno <= len(lines) else ""
        found.append(
            Violation(path, lineno, col, kind, target, text, CATEGORY_SIDE_EFFECT)
        )

    def check_call(node: ast.Call) -> None:
        name = _canonical(node.func, aliases)
        if name is None:
            return
        if name in _MUTATING_CALLS:
            record(node, _MUTATING_CALLS[name], name)
        elif name.startswith("os.environ.") and name.rsplit(".", 1)[-1] in (
            _ENVIRON_WRITE_METHODS
        ):
            record(node, KIND_ENVIRON_MUTATE, name)

    for node in ast.walk(tree):
        if isinstance(node, ast.Call):
            check_call(node)
            continue
        if isinstance(node, ast.Assign | ast.AnnAssign | ast.AugAssign):
            targets = (
                list(node.targets) if isinstance(node, ast.Assign) else [node.target]
            )
            if _environ_targets(targets, aliases):
                record(node, KIND_ENVIRON_ASSIGN, "os.environ")
        elif isinstance(node, ast.Delete) and _environ_targets(
            list(node.targets), aliases
        ):
            record(node, KIND_ENVIRON_DELETE, "os.environ")

    found.sort(key=lambda v: (v.lineno, v.col_offset))
    return found


def scan_scenario_side_effects(root: str | Path = SCENARIOS_DIR) -> list[Violation]:
    """扫描场景目录下全部 Python 源码的进程级副作用（``root`` 缺席 = 空清单）。"""
    violations: list[Violation] = []
    for path in iter_python_files(root):
        try:
            source = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        violations.extend(scan_side_effects(source, path=str(path)))
    return violations


def format_side_effects(violations: Sequence[Violation]) -> str:
    """场景隔离门禁的违规报告。"""
    return _render(
        violations,
        header=(
            "{count} scenario side effect(s) "
            "(do not mutate this process's env or working directory directly — "
            "pass env= to the child, or use pytest's monkeypatch, which reverts):"
        ),
        empty="no scenario side effects found",
    )


__all__ = [
    "ALLOWED_MODULES",
    "CATEGORY_IMPORT",
    "CATEGORY_SIDE_EFFECT",
    "EXCLUDED_DIRS",
    "FORBIDDEN_ROOT",
    "KIND_CHDIR",
    "KIND_DUNDER_IMPORT",
    "KIND_ENVIRON_ASSIGN",
    "KIND_ENVIRON_DELETE",
    "KIND_ENVIRON_MUTATE",
    "KIND_FROM_IMPORT",
    "KIND_IMPORT",
    "KIND_IMPORT_MODULE",
    "KIND_PUTENV",
    "PKG_ROOT",
    "SCENARIOS_DIR",
    "Violation",
    "check_tree",
    "format_side_effects",
    "format_violations",
    "is_forbidden",
    "iter_python_files",
    "scan_file",
    "scan_scenario_side_effects",
    "scan_side_effects",
    "scan_source",
    "scan_tree",
]
