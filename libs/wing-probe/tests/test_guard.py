"""门禁扫描器单测：四种违规形态必检出，允许清单不误伤。

全部为纯单测：扫描源码字符串 / 临时目录，不起任何进程。
"""

from pathlib import Path

from wing_probe.guard import (
    CATEGORY_IMPORT,
    CATEGORY_SIDE_EFFECT,
    KIND_CHDIR,
    KIND_DUNDER_IMPORT,
    KIND_ENVIRON_ASSIGN,
    KIND_ENVIRON_DELETE,
    KIND_ENVIRON_MUTATE,
    KIND_FROM_IMPORT,
    KIND_IMPORT,
    KIND_IMPORT_MODULE,
    KIND_PUTENV,
    format_side_effects,
    format_violations,
    is_forbidden,
    scan_file,
    scan_scenario_side_effects,
    scan_side_effects,
    scan_source,
    scan_tree,
)


def _kinds(source: str) -> list[str]:
    return [v.kind for v in scan_source(source)]


def test_plain_import_detected() -> None:
    violations = scan_source("import wing\n")
    assert len(violations) == 1
    assert violations[0].kind == KIND_IMPORT
    assert violations[0].target == "wing"
    assert violations[0].lineno == 1


def test_dotted_import_detected() -> None:
    violations = scan_source("x = 1\nimport wing.event as ev\n")
    assert [v.kind for v in violations] == [KIND_IMPORT]
    assert violations[0].target == "wing.event"
    assert violations[0].lineno == 2


def test_from_import_detected() -> None:
    violations = scan_source("from wing.event import TextEvent\n")
    assert _kinds("from wing.event import TextEvent\n") == [KIND_FROM_IMPORT]
    assert violations[0].target == "wing.event"


def test_from_bare_package_import_detected() -> None:
    violations = scan_source("from wing import runtime\n")
    assert [v.target for v in violations] == ["wing"]


def test_import_module_detected() -> None:
    violations = scan_source(
        'import importlib\nm = importlib.import_module("wing.runtime")\n'
    )
    assert [v.kind for v in violations] == [KIND_IMPORT_MODULE]
    assert violations[0].target == "wing.runtime"
    assert violations[0].lineno == 2


def test_import_module_aliased_forms_detected() -> None:
    assert _kinds('from importlib import import_module\nimport_module("wing")\n') == [
        KIND_IMPORT_MODULE
    ]
    assert _kinds('importlib.import_module(name="wing.tools")\n') == [
        KIND_IMPORT_MODULE
    ]


def test_dunder_import_detected() -> None:
    violations = scan_source('mod = __import__("wing.schema")\n')
    assert [v.kind for v in violations] == [KIND_DUNDER_IMPORT]
    assert violations[0].target == "wing.schema"


def test_literal_concatenation_detected() -> None:
    violations = scan_source('importlib.import_module("wing" + ".runtime")\n')
    assert [v.target for v in violations] == ["wing.runtime"]


def test_allowed_modules_pass() -> None:
    source = "\n".join(
        [
            "import wing_sdk",
            "import wing_probe",
            "import wing_probe.provider",
            "from wing_sdk import ToolHost",
            "from wing_probe.guard import scan_tree",
            "from . import sibling",
            "from .probe import thing",
            "import aiohttp, httpx, yaml  # noqa",
            'importlib.import_module("wing_sdk.host")',
            'importlib.import_module("wing_probe.provider.server")',
            'mod = __import__("wing_sdk")',
            "import os.path",
            "import wingspan",  # 仅前缀相同，不是 wing 包
        ]
    )
    assert scan_source(source) == []


def test_dynamic_name_not_flagged() -> None:
    # 运行时字符串（非常量）不参与静态判定——门禁不猜。
    assert scan_source("importlib.import_module(name)\n") == []
    assert scan_source('importlib.import_module(prefix + ".x")\n') == []


def test_dunder_import_via_importlib_and_builtins_detected() -> None:
    """``importlib.__import__`` / ``builtins.__import__`` 是同一入口的写法变体。"""
    importlib_form = scan_source(
        'import importlib\nimportlib.__import__("wing.runtime")\n'
    )
    assert [v.kind for v in importlib_form] == [KIND_DUNDER_IMPORT]
    assert importlib_form[0].target == "wing.runtime"

    builtins_form = scan_source('import builtins\nbuiltins.__import__("wing.tools")\n')
    assert [v.kind for v in builtins_form] == [KIND_DUNDER_IMPORT]
    assert builtins_form[0].target == "wing.tools"


def test_from_import_alias_tracking_detected() -> None:
    """``from … import … as 别名`` 后的调用仍被检出（词法层改名）。"""
    aliased_function = scan_source(
        "from importlib import import_module as im\nim('wing.runtime')\n"
    )
    assert [v.kind for v in aliased_function] == [KIND_IMPORT_MODULE]
    assert aliased_function[0].target == "wing.runtime"
    assert aliased_function[0].lineno == 2

    aliased_dunder = scan_source(
        "from builtins import __import__ as imp\nimp('wing.schema')\n"
    )
    assert [v.kind for v in aliased_dunder] == [KIND_DUNDER_IMPORT]
    assert aliased_dunder[0].target == "wing.schema"


def test_module_alias_tracking_detected() -> None:
    """``import importlib as il`` / ``import builtins as b`` 的模块别名同样归一化。"""
    assert _kinds('import importlib as il\nil.import_module("wing.runtime")\n') == [
        KIND_IMPORT_MODULE
    ]
    assert _kinds('import builtins as b\nb.__import__("wing.runtime")\n') == [
        KIND_DUNDER_IMPORT
    ]


def test_dynamic_callable_lookup_is_accepted_risk() -> None:
    """残余风险：运行时定名 / 取属性 / 赋值重绑定不在此门禁内。"""
    assert scan_source("importlib.import_module(''.join(['wi', 'ng.runtime']))\n") == []
    assert scan_source('importlib.import_module(f"wing.{name}")\n') == []
    assert scan_source('getattr(importlib, "import_module")("wing.runtime")\n') == []
    assert (
        scan_source(
            "from importlib import import_module\nf = import_module\nf('wing.runtime')\n"
        )
        == []
    )


def test_aliases_do_not_create_false_positives() -> None:
    """别名表不得把允许清单 / 无关调用拖进来。"""
    source = "\n".join(
        [
            "import importlib as il",
            "import builtins as b",
            "from importlib import import_module as im",
            'il.import_module("wing_sdk.host")',
            'im("wing_probe.provider")',
            'b.__import__("wing_sdk")',
            "im(dynamic_name)",
        ]
    )
    assert scan_source(source) == []


def test_syntax_error_does_not_crash() -> None:
    assert scan_source("def broken(:\n") == []


def test_is_forbidden_boundaries() -> None:
    assert is_forbidden("wing")
    assert is_forbidden("wing.gateway.routes")
    assert not is_forbidden("wing_probe")
    assert not is_forbidden("wing_sdk")
    assert not is_forbidden("wingspan")
    assert not is_forbidden("mywing")


def test_line_numbers_and_column_reported() -> None:
    source = "\n".join(
        [
            "import os",
            "",
            "if True:",
            "    import wing",
            "",
            "def f():",
            "    return __import__('wing.runtime')",
        ]
    )
    violations = scan_source(source)
    assert [(v.lineno, v.col_offset) for v in violations] == [(4, 4), (7, 11)]
    assert "import wing" in str(violations[0])


def test_scan_file_and_format_report(tmp_path: Path) -> None:
    bad = tmp_path / "bad.py"
    bad.write_text("import wing\n", encoding="utf-8")
    good = tmp_path / "good.py"
    good.write_text("import wing_sdk\n", encoding="utf-8")

    violations = scan_file(bad)
    assert len(violations) == 1
    assert violations[0].category == CATEGORY_IMPORT
    report = format_violations(violations)
    assert str(bad) in report
    assert "1 forbidden import(s)" in report
    assert "forbidden import (import)" in str(violations[0])

    assert scan_file(good) == []
    assert format_violations([]) == "no forbidden imports found"


def test_scan_tree_skips_caches_and_sorts(tmp_path: Path) -> None:
    (tmp_path / "wing_probe").mkdir()
    (tmp_path / "wing_probe" / "b.py").write_text("import wing\n", encoding="utf-8")
    (tmp_path / "wing_probe" / "a.py").write_text(
        "import wing.tools\n", encoding="utf-8"
    )
    cache = tmp_path / "__pycache__"
    cache.mkdir()
    (cache / "c.py").write_text("import wing\n", encoding="utf-8")
    venv = tmp_path / ".venv" / "lib"
    venv.mkdir(parents=True)
    (venv / "d.py").write_text("import wing\n", encoding="utf-8")

    violations = scan_tree(tmp_path)
    assert [Path(v.path).name for v in violations] == ["a.py", "b.py"]
    assert "forbidden import" in format_violations(violations)


# ── 场景隔离门禁 ──────────────────────────────────────────────


def _side_effect_kinds(source: str) -> list[str]:
    return [v.kind for v in scan_side_effects(source)]


def test_environ_writes_detected() -> None:
    assert _side_effect_kinds('import os\nos.environ["WING_HOME"] = "/tmp/x"\n') == [
        KIND_ENVIRON_ASSIGN
    ]
    assert _side_effect_kinds('import os\nos.environ.update({"A": "1"})\n') == [
        KIND_ENVIRON_MUTATE
    ]
    assert _side_effect_kinds('import os\nos.environ.setdefault("A", "1")\n') == [
        KIND_ENVIRON_MUTATE
    ]
    assert _side_effect_kinds('import os\nos.environ.pop("A", None)\n') == [
        KIND_ENVIRON_MUTATE
    ]


def test_environ_delete_detected() -> None:
    assert _side_effect_kinds('import os\ndel os.environ["WING_HOME"]\n') == [
        KIND_ENVIRON_DELETE
    ]


def test_side_effect_violations_render_under_their_own_category() -> None:
    violations = scan_side_effects('import os\nos.chdir("/tmp")\n')
    assert violations[0].category == CATEGORY_SIDE_EFFECT
    assert "forbidden side effect (chdir)" in str(violations[0])
    report = format_side_effects(violations)
    assert "1 scenario side effect(s)" in report


def test_putenv_and_chdir_detected() -> None:
    assert _side_effect_kinds('import os\nos.putenv("A", "1")\n') == [KIND_PUTENV]
    violations = scan_side_effects('import os\nos.chdir("/tmp")\n')
    assert [v.kind for v in violations] == [KIND_CHDIR]
    assert violations[0].target == "os.chdir"
    assert violations[0].lineno == 2


def test_aliased_os_forms_detected() -> None:
    """词法层改名（`import os as o` / `from os import chdir`）同样检出。"""
    assert _side_effect_kinds('import os as o\no.chdir("/tmp")\n') == [KIND_CHDIR]
    assert _side_effect_kinds('import os as o\no.environ["A"] = "1"\n') == [
        KIND_ENVIRON_ASSIGN
    ]
    assert _side_effect_kinds("from os import chdir as cd\ncd('/tmp')\n") == [
        KIND_CHDIR
    ]
    assert _side_effect_kinds("from os import environ\nenviron['A'] = '1'\n") == [
        KIND_ENVIRON_ASSIGN
    ]
    assert _side_effect_kinds("from os import putenv\nputenv('A', '1')\n") == [
        KIND_PUTENV
    ]


def test_reads_and_child_env_are_allowed() -> None:
    """读环境、把环境显式传给子进程都不改本进程 —— 不检出。"""
    source = "\n".join(
        [
            "import os",
            "import subprocess",
            "home = os.environ.get('WING_HOME')",
            "keys = os.environ['PATH']",
            "child = subprocess.run(['x'], env={'WING_HOME': home}, check=True)",
            "cwd = os.getcwd()",
            "print(os.path.join(home, 'x'))",
        ]
    )
    assert scan_side_effects(source) == []


def test_dynamic_side_effects_are_accepted_risk() -> None:
    assert scan_side_effects("import os\nsetattr(os, 'chdir')('/tmp')\n") == []
    assert scan_side_effects("import os\nf = os.chdir\n") == []
    assert scan_side_effects("def broken(:\n") == []


def test_scenarios_have_no_side_effects() -> None:
    """真场景零违规：门禁在每次 `test-probe` 运行中自证。"""
    violations = scan_scenario_side_effects()
    assert not violations, (
        "probe 场景禁止改本进程的环境 / 工作目录（要传环境就传 `env=` 给子进程）：\n"
        + format_side_effects(violations)
    )


def test_scan_scenario_side_effects_reads_tree(tmp_path: Path) -> None:
    bad = tmp_path / "test_bad.py"
    bad.write_text('import os\nos.chdir("/tmp")\n', encoding="utf-8")
    good = tmp_path / "test_good.py"
    good.write_text("import os\nos.getcwd()\n", encoding="utf-8")
    violations = scan_scenario_side_effects(tmp_path)
    assert [Path(v.path).name for v in violations] == ["test_bad.py"]
    assert format_side_effects([]) == "no scenario side effects found"
