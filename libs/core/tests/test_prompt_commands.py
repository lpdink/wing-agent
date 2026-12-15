"""测试 prompt 类型命令加载器和文本展开."""

import glob
from pathlib import Path

import pytest

from wing.commands import (
    MagicCommand,
    MagicCommandRegistry,
    expand_prompt_command,
    load_prompt_command_from_file,
    load_prompt_commands_from_paths,
    magic_registry,
    register_prompt_commands,
)


class TestLoadPromptCommandFromFile:
    """测试从单个文件加载命令."""

    def test_load_valid_command(self, tmp_path: Path):
        """测试加载有效的命令文件."""
        cmd_file = tmp_path / "test.md"
        cmd_file.write_text(
            """---
name: test-command
description: A test command
aliases:
  - tc
  - t
---

This is the prompt content.
$ARGUMENTS
""",
            encoding="utf-8",
        )

        cmd = load_prompt_command_from_file(cmd_file)

        assert cmd is not None
        # 名称被规范化：去空格、转小写
        assert cmd.name == "test-command"
        assert cmd.description == "A test command"
        assert "tc" in cmd.aliases
        assert "t" in cmd.aliases
        assert cmd.params == "[args]"

    def test_load_command_with_space_in_name(self, tmp_path: Path):
        """测试加载名称包含空格的命令."""
        cmd_file = tmp_path / "space.md"
        cmd_file.write_text(
            """---
name: "OPSX: Apply"
description: A command with space
---

Content
""",
            encoding="utf-8",
        )

        cmd = load_prompt_command_from_file(cmd_file)

        assert cmd is not None
        # 名称被规范化：去空格
        assert cmd.name == "OPSX:Apply"

    def test_load_command_without_name(self, tmp_path: Path):
        """测试加载缺少 name 字段的文件."""
        cmd_file = tmp_path / "no_name.md"
        cmd_file.write_text(
            """---
description: A test command
---

This is the prompt content.
""",
            encoding="utf-8",
        )

        cmd = load_prompt_command_from_file(cmd_file)

        assert cmd is None

    def test_load_command_without_frontmatter(self, tmp_path: Path):
        """测试加载没有 frontmatter 的文件."""
        cmd_file = tmp_path / "no_fm.md"
        cmd_file.write_text(
            "Just some content without frontmatter",
            encoding="utf-8",
        )

        cmd = load_prompt_command_from_file(cmd_file)

        # 应该返回 None，因为没有 name 字段
        assert cmd is None

    def test_load_command_with_invalid_aliases(self, tmp_path: Path):
        """测试 aliases 不是列表的情况."""
        cmd_file = tmp_path / "invalid_aliases.md"
        cmd_file.write_text(
            """---
name: test
aliases: "not-a-list"
---

Content
""",
            encoding="utf-8",
        )

        cmd = load_prompt_command_from_file(cmd_file)

        # 应该能加载，但 aliases 为空列表
        assert cmd is not None
        assert cmd.name == "test"
        assert cmd.aliases == []

    def test_load_command_with_no_description(self, tmp_path: Path):
        """测试没有 description 的情况."""
        cmd_file = tmp_path / "no_desc.md"
        cmd_file.write_text(
            """---
name: test
---

Content
""",
            encoding="utf-8",
        )

        cmd = load_prompt_command_from_file(cmd_file)

        assert cmd is not None
        assert cmd.name == "test"
        assert cmd.description == ""

    def test_handler_execution(self, tmp_path: Path):
        """测试 handler 的执行."""
        cmd_file = tmp_path / "test.md"
        cmd_file.write_text(
            """---
name: test
---

Content with $ARGUMENTS
""",
            encoding="utf-8",
        )

        cmd = load_prompt_command_from_file(cmd_file)

        assert cmd is not None
        assert cmd.file_path is not None
        assert cmd.source == "prompt"


class TestLoadPromptCommandsFromPaths:
    """测试从多个路径加载命令."""

    def test_load_from_multiple_paths(self, tmp_path: Path):
        """测试从多个路径加载命令."""
        # 创建第一个目录和文件
        dir1 = tmp_path / "dir1"
        dir1.mkdir()
        cmd1 = dir1 / "cmd1.md"
        cmd1.write_text(
            """---
name: cmd1
description: Command 1
---

Content 1
""",
            encoding="utf-8",
        )

        # 创建第二个目录和文件
        dir2 = tmp_path / "dir2"
        dir2.mkdir()
        cmd2 = dir2 / "cmd2.md"
        cmd2.write_text(
            """---
name: cmd2
description: Command 2
---

Content 2
""",
            encoding="utf-8",
        )

        # 加载
        paths = [str(dir1 / "*.md"), str(dir2 / "*.md")]
        commands = load_prompt_commands_from_paths(paths)

        assert len(commands) == 2
        names = [c.name for c in commands]
        assert "cmd1" in names
        assert "cmd2" in names

    def test_load_with_glob_pattern(self, tmp_path: Path):
        """测试使用 glob 模式加载."""
        # 创建嵌套目录结构
        subdir = tmp_path / "commands" / "subdir"
        subdir.mkdir(parents=True)

        cmd1 = tmp_path / "commands" / "cmd1.md"
        cmd1.write_text(
            """---
name: cmd1
---

Content 1
""",
            encoding="utf-8",
        )

        cmd2 = subdir / "cmd2.md"
        cmd2.write_text(
            """---
name: cmd2
---

Content 2
""",
            encoding="utf-8",
        )

        # 使用 ** 模式
        paths = [str(tmp_path / "commands" / "**" / "*.md")]
        commands = load_prompt_commands_from_paths(paths)

        assert len(commands) == 2
        names = [c.name for c in commands]
        assert "cmd1" in names
        assert "cmd2" in names

    def test_load_with_expanduser(self, tmp_path: Path, monkeypatch):
        """测试路径展开 (~ 展开)."""
        # 设置 HOME 环境变量
        monkeypatch.setenv("HOME", str(tmp_path))

        # 创建 ~/.wing/commands 目录
        cmd_dir = tmp_path / ".wing" / "commands"
        cmd_dir.mkdir(parents=True)

        cmd_file = cmd_dir / "test.md"
        cmd_file.write_text(
            """---
name: test
---

Content
""",
            encoding="utf-8",
        )

        # 使用 ~ 路径
        paths = ["~/.wing/commands/*.md"]
        commands = load_prompt_commands_from_paths(paths)

        assert len(commands) == 1
        assert commands[0].name == "test"


@pytest.fixture
def registry(monkeypatch: pytest.MonkeyPatch) -> MagicCommandRegistry:
    registry = MagicCommandRegistry()
    monkeypatch.setattr("wing.commands.magic_registry", registry)
    return registry


def _write_command(path: Path, name: str, body: str, aliases: str) -> str:
    path.write_text(
        f"---\nname: {name}\ndescription: {body}\naliases: [{aliases}]\n---\n{body}\n",
        encoding="utf-8",
    )
    return str(path)


class TestRegisterPromptCommands:
    """测试命令注册."""

    @pytest.mark.parametrize("reverse", [False, True])
    def test_primary_name_wins_in_either_order(
        self, tmp_path: Path, registry: MagicCommandRegistry, reverse: bool
    ):
        paths = [
            _write_command(tmp_path / "review.md", "review", "READ", "review, rv, rv"),
            _write_command(tmp_path / "ship.md", "ship", "SEND", "review, go"),
        ]
        if reverse:
            paths.reverse()

        register_prompt_commands(paths)

        listed = {cmd.name: cmd for cmd in registry.list_all()}
        assert {name: cmd.aliases for name, cmd in listed.items()} == {
            "review": ["rv"],
            "ship": ["go"],
        }
        assert registry.get("review") is registry.get("rv") is listed["review"]
        assert registry.get("ship") is registry.get("go") is listed["ship"]
        assert expand_prompt_command("review", "") == "READ"

    def test_replacement_uses_actual_order_of_winning_definitions(
        self, tmp_path: Path, registry: MagicCommandRegistry
    ):
        first = _write_command(tmp_path / "a1.md", "a", "FIRST", "old")
        other = _write_command(tmp_path / "b.md", "b", "OTHER", "shared, bb")
        last = _write_command(tmp_path / "a2.md", "a", "LAST", "new, shared")

        register_prompt_commands([first, other, last])

        listed = registry.list_all()
        assert [(cmd.name, cmd.description, cmd.aliases) for cmd in listed] == [
            ("b", "OTHER", ["bb"]),
            ("a", "LAST", ["new", "shared"]),
        ]
        assert registry.get("a") is registry.get("shared") is listed[1]
        assert expand_prompt_command("shared", "") == "LAST"
        assert registry.get("old") is None

    def test_glob_matches_are_sorted_and_configured_paths_keep_their_order(
        self,
        tmp_path: Path,
        monkeypatch: pytest.MonkeyPatch,
        registry: MagicCommandRegistry,
    ):
        first = _write_command(tmp_path / "a.md", "a", "FIRST", "shared")
        last = _write_command(tmp_path / "z.md", "z", "LAST", "shared")
        for matches in ([first, last], [last, first]):
            with monkeypatch.context() as patch:
                patch.setattr(glob, "glob", lambda *args, **kwargs: matches)
                register_prompt_commands([str(tmp_path / "*.md")])
            assert expand_prompt_command("shared", "") == "LAST"

        register_prompt_commands([last, first])

        assert expand_prompt_command("shared", "") == "FIRST"
        assert [cmd.name for cmd in registry.list_all()] == ["z", "a"]

    def test_registration_replaces_the_prompt_batch(
        self, tmp_path: Path, registry: MagicCommandRegistry
    ):
        review = _write_command(tmp_path / "review.md", "review", "READ", "rv")
        ship = _write_command(tmp_path / "ship.md", "ship", "SEND", "go")
        builtin = MagicCommand(name="builtin", source="builtin")
        registry.register_command(builtin)
        register_prompt_commands([review, ship])
        assert expand_prompt_command("rv", "") == "READ"

        register_prompt_commands([ship])
        assert registry.get("review") is registry.get("rv") is None
        assert expand_prompt_command("go", "") == "SEND"

        register_prompt_commands([])
        assert registry.get("ship") is registry.get("go") is None
        assert registry.list_all() == [builtin]

    def test_failed_scan_keeps_the_previous_prompt_batch(
        self,
        tmp_path: Path,
        monkeypatch: pytest.MonkeyPatch,
        registry: MagicCommandRegistry,
    ):
        review = _write_command(tmp_path / "review.md", "review", "READ", "rv")
        ship = _write_command(tmp_path / "ship.md", "ship", "SEND", "go")
        register_prompt_commands([review])
        previous = registry.get("review")
        broken = str(tmp_path / "broken" / "*.md")
        real_glob = glob.glob

        def failing_glob(pattern: str, *, recursive: bool) -> list[str]:
            if pattern == broken:
                raise RuntimeError("glob scan failed")
            return real_glob(pattern, recursive=recursive)

        monkeypatch.setattr(glob, "glob", failing_glob)
        with pytest.raises(RuntimeError, match="glob scan failed"):
            register_prompt_commands([ship, broken])

        assert previous is not None
        assert registry.list_all() == [previous]
        assert registry.get("review") is registry.get("rv") is previous
        assert registry.get("ship") is registry.get("go") is None


class TestExpandPromptCommand:
    """测试 prompt 命令文本展开。"""

    def test_expand_with_args(self, tmp_path: Path):
        """匹配成功且有参数时正确展开。"""
        md_file = tmp_path / "plan.md"
        md_file.write_text(
            "---\nname: plan\ndescription: Create a plan\n---\n\nPlan for $ARGUMENTS",
            encoding="utf-8",
        )
        cmd = load_prompt_command_from_file(md_file)
        assert cmd is not None
        magic_registry.register_command(cmd)
        try:
            result = expand_prompt_command("plan", "auth feature")
            assert result is not None
            assert "Plan for auth feature" in result
            assert "<user_input>auth feature</user_input>" in result
            # frontmatter 不应出现在展开文本中
            assert "name: plan" not in result
        finally:
            magic_registry.remove_by_source("prompt")

    def test_expand_no_args(self, tmp_path: Path):
        """无参数时 $ARGUMENTS 替换为空。"""
        md_file = tmp_path / "review.md"
        md_file.write_text(
            "---\nname: review\n---\n\nReview $ARGUMENTS code",
            encoding="utf-8",
        )
        cmd = load_prompt_command_from_file(md_file)
        assert cmd is not None
        magic_registry.register_command(cmd)
        try:
            result = expand_prompt_command("review", "")
            assert result is not None
            assert "Review  code" in result
            assert "<user_input>" not in result
        finally:
            magic_registry.remove_by_source("prompt")

    def test_expand_unknown_command(self):
        """不匹配任何命令时返回 None。"""
        result = expand_prompt_command("nonexistent-cmd-xyz", "args")
        assert result is None

    def test_expand_slash_prefix_protection(self, tmp_path: Path):
        """展开文本以 / 开头时前置空格防止误识别。"""
        md_file = tmp_path / "slash.md"
        md_file.write_text(
            "---\nname: slashtest\n---\n\n/this starts with slash",
            encoding="utf-8",
        )
        cmd = load_prompt_command_from_file(md_file)
        assert cmd is not None
        magic_registry.register_command(cmd)
        try:
            result = expand_prompt_command("slashtest", "")
            assert result is not None
            assert result.startswith(" /")
        finally:
            magic_registry.remove_by_source("prompt")

    def test_expand_missing_file(self, tmp_path: Path):
        """文件不存在时返回 None。"""
        md_file = tmp_path / "gone.md"
        md_file.write_text("---\nname: gone\n---\n\ncontent", encoding="utf-8")
        cmd = load_prompt_command_from_file(md_file)
        assert cmd is not None
        magic_registry.register_command(cmd)
        # 删除文件
        md_file.unlink()
        try:
            result = expand_prompt_command("gone", "")
            assert result is None
        finally:
            magic_registry.remove_by_source("prompt")


class TestLoadFailures:
    """加载期降级：单个坏文件不能拖垮整轮扫描（只告警并跳过）。"""

    def test_missing_name_field_returns_none(self, tmp_path: Path, wing_warnings):
        md = tmp_path / "noname.md"
        md.write_text("---\ndescription: no name here\n---\nbody\n", encoding="utf-8")

        assert load_prompt_command_from_file(md) is None
        assert any("missing required 'name' field" in m for m in wing_warnings)

    def test_malformed_front_matter_returns_none(self, tmp_path: Path, wing_warnings):
        md = tmp_path / "broken.md"
        md.write_text("---\nname: [unclosed\n---\nbody\n", encoding="utf-8")

        assert load_prompt_command_from_file(md) is None
        assert any("Failed to load prompt command" in m for m in wing_warnings)

    def test_directory_matches_are_skipped(self, tmp_path: Path):
        """glob 也能命中目录：跳过，不报错。"""
        (tmp_path / "cmds" / "subdir").mkdir(parents=True)
        (tmp_path / "cmds" / "ok.md").write_text(
            "---\nname: ok\n---\nbody\n", encoding="utf-8"
        )

        commands = load_prompt_commands_from_paths([str(tmp_path / "cmds" / "*")])

        assert [c.name for c in commands] == ["ok"]


class TestRegistryListing:
    def test_list_all_dedups_by_name(self):
        """同名命令（不同来源）在列举里只出现一次。"""
        registry = MagicCommandRegistry()
        first = MagicCommand(name="plan", description="a", source="builtin")
        second = MagicCommand(name="plan", description="b", source="prompt")
        registry._commands = {"plan#1": first, "plan#2": second}

        listed = registry.list_all()

        assert [c.name for c in listed] == ["plan"]
        assert listed[0] is first  # 先注册的胜出

    def test_remove_by_source_prunes_registry(self):
        registry = MagicCommandRegistry()
        registry._commands = {
            "keep": MagicCommand(name="keep", description="", source="builtin"),
            "drop": MagicCommand(name="drop", description="", source="prompt"),
        }

        removed = registry.remove_by_source("prompt")

        assert removed == 1
        assert [c.name for c in registry.list_all()] == ["keep"]

    def test_remove_unknown_source_is_noop(self):
        registry = MagicCommandRegistry()

        assert registry.remove_by_source("prompt") == 0
