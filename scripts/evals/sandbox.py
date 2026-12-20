"""Five-root run layout and fail-closed sandbox preflight."""

from __future__ import annotations

import os
import shutil
import stat
from dataclasses import dataclass
from pathlib import Path


class SandboxUnavailable(RuntimeError):
    """A real task cannot start without a filesystem isolation backend."""


@dataclass(frozen=True, slots=True)
class RunLayout:
    root: Path
    catalog: Path
    seed: Path
    runner_private: Path
    agent_workspace: Path
    artifacts: Path

    @classmethod
    def create(cls, root: Path) -> RunLayout:
        paths = {
            "catalog": root / "catalog",
            "seed": root / "seed",
            "runner_private": root / "runner-private",
            "agent_workspace": root / "agent-workspace",
            "artifacts": root / "artifacts",
        }
        for path in paths.values():
            path.mkdir(parents=True, exist_ok=True)
        return cls(root=root, **paths)


def copy_seed(seed: Path, workspace: Path) -> None:
    if workspace.exists():
        raise FileExistsError(f"workspace already exists: {workspace}")
    shutil.copytree(seed, workspace, symlinks=False)
    for path in workspace.rglob("*"):
        if path.is_symlink():
            raise ValueError(f"seed contains symlink: {path}")


def freeze_workspace(workspace: Path) -> None:
    for path in sorted(workspace.rglob("*"), reverse=True):
        if path.is_file():
            path.chmod(stat.S_IRUSR | stat.S_IRGRP | stat.S_IROTH)
        elif path.is_dir():
            path.chmod(
                stat.S_IRUSR
                | stat.S_IXUSR
                | stat.S_IRGRP
                | stat.S_IXGRP
                | stat.S_IROTH
                | stat.S_IXOTH
            )


def private_root_is_hidden(layout: RunLayout, workspace: Path) -> bool:
    return not workspace.resolve().is_relative_to(
        layout.runner_private.resolve()
    ) and not workspace.resolve().is_relative_to(layout.artifacts.resolve())


def sandbox_backend() -> str | None:
    requested = os.environ.get("WING_EVAL_SANDBOX")
    if requested:
        return requested if shutil.which(requested) else None
    if shutil.which("sandbox-exec"):
        return "sandbox-exec"
    if shutil.which("bwrap"):
        return "bwrap"
    return None


def require_sandbox() -> str:
    backend = sandbox_backend()
    if backend is None:
        raise SandboxUnavailable(
            "no filesystem sandbox backend is available. Run self-test or plumbing smoke, "
            "or install sandbox-exec/bwrap before starting a real task"
        )
    return backend


def preflight(layout: RunLayout, workspace: Path) -> str:
    if not private_root_is_hidden(layout, workspace):
        raise SandboxUnavailable("agent workspace overlaps runner-private or artifacts")
    leaked = any(
        path.name in {"verifier.py", "expected.json"} for path in workspace.rglob("*")
    )
    if leaked:
        raise SandboxUnavailable(
            "private evaluation assets leaked into agent workspace"
        )
    return require_sandbox()


def sandbox_prefix(
    backend: str,
    layout: RunLayout,
    workspace: Path,
    forbidden_roots: tuple[Path, ...] = (),
) -> list[str]:
    blocked = tuple(
        dict.fromkeys((layout.runner_private, layout.artifacts, *forbidden_roots))
    )
    if backend == "bwrap":
        mask_args: list[str] = []
        for path in blocked:
            mask_args.extend(["--tmpfs", str(path)])
        return [
            backend,
            "--die-with-parent",
            "--ro-bind",
            "/",
            "/",
            *mask_args,
            "--bind",
            str(workspace),
            str(workspace),
            "--chdir",
            str(workspace),
        ]
    if backend == "sandbox-exec":
        profile = layout.runner_private / "agent.sb"
        rules = ["(version 1)", "(allow default)", "(deny file-write*)"]
        for path in blocked:
            rules.extend(
                [
                    f'(deny file-read* (subpath "{path}"))',
                    f'(deny file-write* (subpath "{path}"))',
                ]
            )
        rules.append(f'(allow file-read* file-write* (subpath "{workspace}"))')
        profile.write_text("\n".join(rules) + "\n")
        return [backend, "-f", str(profile)]
    raise SandboxUnavailable(f"unsupported sandbox backend: {backend}")
