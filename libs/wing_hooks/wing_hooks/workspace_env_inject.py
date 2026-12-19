"""在 session 启动时注入 workspace 和运行环境信息。"""

from __future__ import annotations

import os
import platform
from typing import TYPE_CHECKING

from wing.hooks import HookRegistry, hooks

if TYPE_CHECKING:
    from wing.session import Session


@hooks.on("before_session_start")
def inject_workspace_env(session: "Session", **ctx) -> None:
    """以稳定键写入 workspace 和运行环境片段。"""
    workspace = session.session_workspace or None
    os_info = f"{platform.system()} {platform.release()}"

    shell = os.environ.get("SHELL", "/bin/sh")
    shell = shell.encode("utf-8", "replace").decode("utf-8")
    cm = session.context_manager
    if isinstance(workspace, str):
        cm.set_system_prompt_fragment(
            "workspace_env_inject",
            "current_directory",
            f"<current_directory>{workspace}</current_directory>",
        )
    cm.set_system_prompt_fragment(
        "workspace_env_inject",
        "runtime",
        f"<os>{os_info}</os>\n<shell>{shell}</shell>",
    )


def register_workspace_env_inject(hooks: HookRegistry) -> None:
    """注册 workspace_env_inject hook 到指定 HookRegistry。"""
    hooks.on("before_session_start")(inject_workspace_env)
