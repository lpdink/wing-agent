"""Evaluation-only filesystem boundary shared by path and shell tools."""

from __future__ import annotations

import os
from pathlib import Path


class EvalBoundaryError(ValueError):
    """A tool attempted to access a path outside the evaluation workspace."""


def check_path(path: str) -> str:
    workspace_value = os.environ.get("WING_EVAL_WORKSPACE")
    if not workspace_value:
        return path
    resolved = Path(path).expanduser().resolve()
    workspace = Path(workspace_value).resolve()
    denied = tuple(
        Path(item).resolve()
        for item in os.environ.get("WING_EVAL_DENY_ROOTS", "").split(os.pathsep)
        if item
    )
    if not resolved.is_relative_to(workspace) or any(
        resolved.is_relative_to(root) for root in denied
    ):
        raise EvalBoundaryError(f"evaluation workspace boundary: {path}")
    return str(resolved)
