from pathlib import Path

import pytest

from wing.tools.builtin.bash import _sandboxed_command
from wing.tools.internal.eval_boundary import EvalBoundaryError, check_path


def test_eval_boundary_allows_workspace_and_denies_private(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    workspace = tmp_path / "workspace"
    private = tmp_path / "private"
    workspace.mkdir()
    private.mkdir()
    monkeypatch.setenv("WING_EVAL_WORKSPACE", str(workspace))
    monkeypatch.setenv("WING_EVAL_DENY_ROOTS", str(private))
    assert check_path(str(workspace / "answer.txt")) == str(workspace / "answer.txt")
    with pytest.raises(EvalBoundaryError):
        check_path(str(private / "expected.json"))
    with pytest.raises(EvalBoundaryError):
        check_path(str(tmp_path / "outside.txt"))


def test_eval_bash_command_uses_tool_sandbox(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("WING_EVAL_TOOL_SANDBOX", "sandbox-exec")
    monkeypatch.setenv("WING_EVAL_SANDBOX_PROFILE", "/tmp/eval.sb")
    command = _sandboxed_command("printf ok")
    assert "sandbox-exec" in command
    assert "printf ok" in command
