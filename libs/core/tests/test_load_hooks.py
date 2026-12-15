"""load_hooks 单元测试。

核心行为：
  1. load_hooks 从 glob 规则列表找到 .py 文件
  2. importlib import 每个 .py 文件
  3. import 失败的文件不 crash：记进**失败清单**（返回值）并跳过，其余文件照常加载
  4. glob 规则支持 ~ 展开
  5. 无 hooks 配置时不做任何事
"""

import tempfile
from pathlib import Path

import pytest

from wing.hooks import load_hooks


@pytest.fixture(autouse=True)
def clean_global_hooks():
    """擦掉进程级 registry：本文件把 hook 文件 import 进全局 ``hooks``，用完必须还原。

    没擦干净的后果不是本文件红，而是**同一 worker 里后续的任意用例**：任何 post 用户
    消息的用例都会被套上 ``[hooked] …`` / ``hook0(…)`` 前缀。串行时靠文件名顺序
    （``test_inbox…`` 在 ``test_load_hooks`` 前面）侥幸躲过，xdist 下文件→worker 的
    分配一变就红（``test_inbox_drain_merge`` 就是这么撞上的）。
    """
    from wing.hooks import hooks as global_hooks

    global_hooks.clear()
    yield
    global_hooks.clear()


class TestLoadHooks:
    def test_no_hooks_config_no_action(self):
        """无 hooks 配置时不做任何事"""
        load_hooks([])

    def test_empty_hooks_list_no_action(self):
        """空 hooks 列表时不做任何事"""
        load_hooks([])

    def test_load_hooks_from_glob_pattern(self):
        """从 glob 规则找到 .py 文件并 import"""
        with tempfile.TemporaryDirectory() as tmpdir:
            hook_file = Path(tmpdir) / "test_hook.py"
            hook_file.write_text(
                "from wing.hooks import hooks\n"
                "def hooked(msg, **ctx):\n"
                "    return '[hooked] ' + msg\n"
                "hooks.on('before_user_message')(hooked)\n"
            )

            load_hooks([str(hook_file)])

            from wing.hooks import hooks as hook_registry

            handlers = hook_registry.handlers("before_user_message")
            assert len(handlers) > 0

    def test_load_hooks_with_wildcard_glob(self):
        """glob 规则支持通配符"""
        with tempfile.TemporaryDirectory() as tmpdir:
            for i in range(3):
                hook_file = Path(tmpdir) / f"hook_{i}.py"
                content = (
                    "from wing.hooks import hooks\n"
                    f"def handler_{i}(msg, **ctx):\n"
                    f"    return 'hook{i}(' + msg + ')'\n"
                    f"hooks.on('before_user_message')(handler_{i})\n"
                )
                hook_file.write_text(content)

            load_hooks([f"{tmpdir}/hook_*.py"])

            from wing.hooks import hooks as hook_registry

            handlers = hook_registry.handlers("before_user_message")
            assert len(handlers) >= 3

    def test_load_hooks_import_failure_does_not_crash(self):
        """import 失败的文件不 crash，跳过"""
        with tempfile.TemporaryDirectory() as tmpdir:
            bad_hook = Path(tmpdir) / "bad_hook.py"
            bad_hook.write_text("import nonexistent_module\n")

            good_hook = Path(tmpdir) / "good_hook.py"
            good_hook.write_text(
                "from wing.hooks import hooks\n"
                "hooks.on('before_user_message')(lambda msg, **ctx: f'[good] {msg}')\n"
            )

            load_hooks([f"{tmpdir}/*.py"])

            from wing.hooks import hooks as hook_registry

            handlers = hook_registry.handlers("before_user_message")
            assert len(handlers) >= 1

    def test_load_hooks_glob_no_matching_files(self):
        """glob 规则没有匹配到任何文件时不 crash"""
        with tempfile.TemporaryDirectory() as tmpdir:
            load_hooks([f"{tmpdir}/nonexistent/*.py"])

    def test_load_hooks_reports_failure_for_broken_file(self):
        """import 失败的文件进失败清单（绝对路径 + 异常类名: 消息），好文件照常加载"""
        with tempfile.TemporaryDirectory() as tmpdir:
            bad_hook = Path(tmpdir) / "bad_hook.py"
            bad_hook.write_text("import nonexistent_pkg_xyz\n")
            good_hook = Path(tmpdir) / "good_hook.py"
            good_hook.write_text(
                "from wing.hooks import hooks\n"
                "hooks.on('before_user_message')(lambda msg, **ctx: f'[good] {msg}')\n"
            )

            failures = load_hooks([f"{tmpdir}/*.py"])

            assert [f.path for f in failures] == [str(bad_hook)], failures
            assert failures[0].error.startswith("ModuleNotFoundError: "), failures
            assert "nonexistent_pkg_xyz" in failures[0].error, failures

            from wing.hooks import hooks as hook_registry

            assert len(hook_registry.handlers("before_user_message")) >= 1

    def test_load_hooks_reports_syntax_error(self):
        """语法错的 hook 同样只记一条失败，不 crash、不拦后面的文件"""
        with tempfile.TemporaryDirectory() as tmpdir:
            broken = Path(tmpdir) / "syntax_error_hook.py"
            broken.write_text("def broken(:\n    pass\n")

            failures = load_hooks([f"{tmpdir}/*.py"])

            assert [f.path for f in failures] == [str(broken)], failures
            assert failures[0].error.startswith("SyntaxError: "), failures

    def test_load_hooks_failure_keeps_reason_when_exception_has_no_message(self):
        """``raise RuntimeError()`` / ``assert False``：消息为空也留得住异常类名"""
        with tempfile.TemporaryDirectory() as tmpdir:
            broken = Path(tmpdir) / "silent_raise.py"
            broken.write_text("raise RuntimeError()\n")

            failures = load_hooks([f"{tmpdir}/*.py"])

            assert [f.path for f in failures] == [str(broken)], failures
            assert failures[0].error == "RuntimeError", failures

    def test_load_hooks_returns_empty_list_when_all_loaded(self):
        """全部加载成功（含 glob 无匹配）= 空失败清单"""
        with tempfile.TemporaryDirectory() as tmpdir:
            good_hook = Path(tmpdir) / "good_hook.py"
            good_hook.write_text(
                "from wing.hooks import hooks\n"
                "hooks.on('before_user_message')(lambda msg, **ctx: msg)\n"
            )

            assert load_hooks([f"{tmpdir}/*.py"]) == []
            assert load_hooks([]) == []

    def test_hook_failure_detail_names_every_file(self):
        """摘要带个数 + 每条完整路径 + 原始异常（同名不同目录也分得清）"""
        from wing.hooks import HookLoadFailure, hook_failure_detail

        detail = hook_failure_detail(
            [
                HookLoadFailure("/a/hooks/dup.py", "boom"),
                HookLoadFailure("/b/hooks/dup.py", "No module named 'x'"),
            ]
        )

        assert detail == (
            "2 个 hook 文件加载失败: /a/hooks/dup.py (boom); "
            "/b/hooks/dup.py (No module named 'x')"
        )


@pytest.mark.usefixtures("cleanup_event_bus")
def test_startup_logs_hook_load_failures_as_one_error(
    monkeypatch: pytest.MonkeyPatch,
    wing_warnings: list[str],
    tmp_path: Path,
) -> None:
    """启动路径：加载失败收成**一行** ERROR（点名文件 + 出口），且不抛异常。"""
    from wing.hooks import HookLoadFailure
    from wing.runtime import WingRuntime

    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    monkeypatch.setattr(
        "wing.runtime.load_hooks",
        lambda *a, **kw: [
            HookLoadFailure("/x/hooks/bad_hook.py", "No module named 'y'")
        ],
    )

    WingRuntime()  # 坏 hook 不阻断启动

    errors = [message for message in wing_warnings if "hook 文件加载失败" in message]
    assert len(errors) == 1, wing_warnings
    assert "/x/hooks/bad_hook.py" in errors[0]
    assert "wing reload" in errors[0]
