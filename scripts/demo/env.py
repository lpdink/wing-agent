#!/usr/bin/env python3
"""演示环境的公共骨架：隔离的 ``$WING_HOME`` + 真网关子进程。

`serve.py`（剧情回放：假 Provider 按剧本吐工具调用）和 `stream.py`（速度演示：
按 tok/s 灌语料）都基于它——两个脚本只负责自己的假 Provider，剩下的接线
（配置生成、网关拉起、健康检查、收摊）在这里。

隔离原则：所有路径都在 ``$DEMO_ROOT``（默认 ``~/wing-demo``）下，绝不碰用户真实的
``~/.wing``。`stream.py` 的网关实例由 `serve.py` 与 `stream.py` 共用同一份
``core/config.yaml`` 形态，端口按需分配。
"""

from __future__ import annotations

import asyncio
import os
import shlex
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path
from typing import NotRequired, TypedDict, Unpack

import httpx
import yaml

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "libs" / "wing-probe"))

from wing_probe.env import (  # noqa: E402
    DEFAULT_CONTEXT_WINDOW_TOKENS,
    config_fingerprint,
    render_config_yaml,
    reserve_port,
    wait_for_health,
)

#: 录制根目录。放 ``$HOME`` 下是为了让 TUI 底栏把路径缩成 ``~/…``（``/tmp`` 会展开
#: 成 ``/private/tmp``，出现在截图里很难看）。
DEMO_ROOT = (
    Path(os.environ.get("DEMO_ROOT", Path.home() / "wing-demo")).expanduser().absolute()
)
#: 网关的 ``$WING_HOME`` 与工作区；工作区名出现在底栏。
WING_HOME = (
    Path(os.environ.get("DEMO_WING_HOME", DEMO_ROOT / "home")).expanduser().absolute()
)
WS_RUN = (
    Path(os.environ.get("DEMO_WORKSPACE", DEMO_ROOT / "retrykit"))
    .expanduser()
    .absolute()
)
GATEWAY_LOG = WING_HOME / "gateway.log"

#: 可见的工具集（速度演示里模型不调工具，但保持一致，配置形态才只有一处）。
TOOLS = ("Bash", "Read", "Write", "Edit", "Glob", "Grep", "TodoWrite")


def _executable(path: Path, target: str) -> Path:
    if path.resolve() != path or not path.is_file() or not os.access(path, os.X_OK):
        raise SystemExit(f"[demo] expected executable {path}; run `make {target}`")
    return path


def binaries() -> tuple[Path, Path]:
    """默认用本树。perf 的 A/B 驱动会显式传入同一棵树的一对产物。"""
    wing = Path(os.environ.get("WING_BIN", REPO / "target/debug/wing"))
    gateway = Path(os.environ.get("WING_GATEWAY_BIN", REPO / "target/go/wing-gateway"))
    target = gateway.parent.parent
    if (
        not target.is_absolute()
        or target.name != "target"
        or gateway != target / "go/wing-gateway"
        or wing not in (target / "debug/wing", target / "release/wing")
    ):
        raise SystemExit(
            "[demo] expected WING_BIN and WING_GATEWAY_BIN from the same target directory"
        )
    return wing, gateway


def wing_bin() -> Path:
    return _executable(binaries()[0], "build-probe-wing")


def gateway_bin() -> Path:
    return _executable(binaries()[1], "build-go")


def require_build(tree: Path = REPO) -> None:
    if binaries()[1] != tree.resolve() / "target/go/wing-gateway":
        raise SystemExit(f"[demo] expected binaries from {tree}")


def child_environment() -> dict[str, str]:
    return {
        key: value for key, value in os.environ.items() if not key.startswith("WING_")
    }


def say(message: str) -> None:
    print(message, flush=True)


def _declaration_with_display_name(
    entry: str | dict[str, object], display_name: str
) -> dict[str, object]:
    """给模板模型的声明补展示名（保留 ``render_config_yaml`` 已写入的窗口键）。"""
    declaration: dict[str, object] = (
        {"name": entry} if isinstance(entry, str) else dict(entry)
    )
    declaration["display_name"] = display_name
    return declaration


def write_config(
    provider_base_url: str,
    gateway_port: int,
    *,
    provider_name: str,
    model: str,
    display_name: str | None = None,
    system_prompt: str,
    tools: tuple[str, ...] = TOOLS,
    context_window_tokens: int = DEFAULT_CONTEXT_WINDOW_TOKENS,
    log_level: str = "INFO",
) -> Path:
    """写 ``$WING_HOME/core/config.yaml``：provider 指向假 Provider，agent 预置。"""
    guard_home()  # 写盘之前就拦住：指向真实 ~/.wing 时连配置都不该被覆盖
    config = yaml.safe_load(
        render_config_yaml(
            provider_base_url=provider_base_url,
            gateway_port=gateway_port,
            provider_name=provider_name,
            model=model,
            tools=tools,
            system_prompt=system_prompt,
            context_window_tokens=context_window_tokens,
            log_level=log_level,
        )
    )
    config["providers"][0]["models"] = [
        _declaration_with_display_name(
            config["providers"][0]["models"][0], display_name or model
        )
    ]
    config["yolo"] = True  # 录制里不要确认弹窗
    path = WING_HOME / "core" / "config.yaml"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        yaml.safe_dump(config, sort_keys=False, allow_unicode=True), encoding="utf-8"
    )
    return path


def guard_home() -> None:
    """护栏：默认只在自己的 scratch 目录里动手。

    ``$WING_HOME`` 由 ``DEMO_WING_HOME`` 覆盖，而这个名字极易被理解成"复用我的
    home"——指向真实 ``~/.wing`` 时，`clean_sessions` 会**静默删掉用户全部会话**。
    真要用外部目录，显式设 ``DEMO_ALLOW_FOREIGN_HOME=1``。
    """
    root = DEMO_ROOT.resolve()
    home = WING_HOME.resolve()
    if home.is_relative_to(root) and home != root:
        return
    if os.environ.get("DEMO_ALLOW_FOREIGN_HOME") == "1":
        return
    raise SystemExit(
        f"[demo] refusing to touch {home}: it is outside {root}.\n"
        "  point DEMO_WING_HOME inside $DEMO_ROOT, or set DEMO_ALLOW_FOREIGN_HOME=1 "
        "if you really mean to write there"
    )


def clean_sessions() -> None:
    """清掉上一次录制留下的会话：每次录制从同一张白纸开始。"""
    guard_home()
    sessions = WING_HOME / "core" / "sessions"
    if sessions.exists():
        shutil.rmtree(sessions)


def copy_workspace(template: Path) -> None:
    """模板 → 运行目录（录制会改文件，仓库里的模板保持干净）。"""
    root = DEMO_ROOT.resolve()
    run = WS_RUN.resolve()
    if not run.is_relative_to(root) or run == root:
        raise SystemExit(f"[demo] refusing to clean {run}: not inside {root}")
    if WS_RUN.exists():
        shutil.rmtree(WS_RUN)
    WS_RUN.parent.mkdir(parents=True, exist_ok=True)
    shutil.copytree(template, WS_RUN, ignore=shutil.ignore_patterns("__pycache__"))


class GatewayConfig(TypedDict):
    provider_name: str
    model: str
    system_prompt: str
    display_name: NotRequired[str | None]
    tools: NotRequired[tuple[str, ...]]
    context_window_tokens: NotRequired[int]
    log_level: NotRequired[str]


class Gateway:
    """演示网关子进程（起/停/健康检查）。"""

    def __init__(self, provider_base_url: str, **config: Unpack[GatewayConfig]) -> None:
        self.binary = gateway_bin()
        self.port = reserve_port()
        self.config_path = write_config(provider_base_url, self.port, **config)
        self.proc: subprocess.Popen[bytes] | None = None
        self._log = None

    async def start(self) -> None:
        guard_home()
        try:
            child_env = child_environment()
            child_env.update(
                HOME=str(DEMO_ROOT),
                WING_HOME=str(WING_HOME),
                NO_PROXY="127.0.0.1,localhost",
                no_proxy="127.0.0.1,localhost",
            )
            self._log = open(GATEWAY_LOG, "wb")
            self.proc = subprocess.Popen(
                [str(self.binary), "-H", "127.0.0.1", "-p", str(self.port)],
                cwd=str(REPO),
                env=child_env,
                stdout=self._log,
                stderr=subprocess.STDOUT,
            )
            await wait_for_health(
                f"http://127.0.0.1:{self.port}/api/health",
                process=self.proc,
                log_path=GATEWAY_LOG,
                identity=self._verify_identity,
            )
        except BaseException:
            # 调用方通常把 start() 放在 try/finally 之外（只在 start 成功后才有机会 stop）：这里自己收尸，否则
            # 孤儿网关占着端口、日志句柄也不关。收 Popen/写日志自身的失败、以及 CancelledError。
            self.stop()
            raise

    async def _verify_identity(self) -> None:
        async with httpx.AsyncClient(trust_env=False) as client:
            response = await client.get(
                f"http://127.0.0.1:{self.port}/api/settings/get"
            )
            settings = response.raise_for_status().json()
        actual = Path(settings["config_path"]).resolve()
        expected = config_fingerprint(self.config_path)
        if (
            actual != self.config_path.resolve()
            or not expected
            or settings["fingerprint"] != expected
        ):
            raise RuntimeError("[demo] gateway is using a different configuration")

    def stop(self) -> None:
        if self.proc is not None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
            self.proc = None
        if self._log is not None:
            self._log.close()
            self._log = None


async def run_until_signal() -> None:
    """等 SIGINT / SIGTERM（录制器就是用 SIGTERM 收摊的）。"""
    stop = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stop.set)
    await stop.wait()


def parse_ready(line: str) -> dict[str, str] | None:
    """解析 :func:`ready_line` 那一行；不是那一行就返回 ``None``。

    值按 shell 引用规则转义（路径可含空格），所以用 ``shlex.split`` 还原，而不是
    按空白切。录制器与延迟探针共用同一份解析——wire 格式只有一处定义。
    """
    prefix = "[demo] ready "
    if not line.startswith(prefix):
        return None
    info: dict[str, str] = {}
    for token in shlex.split(line[len(prefix) :]):
        key, sep, value = token.partition("=")
        if sep:
            info[key] = value
    needed = {"WING_HOME", "WING_WORKSPACE", "WING_GATEWAY_PORT"}
    return info if needed <= info.keys() else None


def ready_line(workspace: Path, port: int) -> str:
    """录制器解析这一行（``record.py:parse_ready``）；值转义，路径可含空格。"""
    return (
        "[demo] ready "
        f"WING_HOME={shlex.quote(str(WING_HOME))} "
        f"WING_WORKSPACE={shlex.quote(str(workspace))} "
        f"WING_GATEWAY_PORT={port}"
    )


def sleep_until(deadline: float) -> None:
    """睡到 ``deadline``（perf_counter 口径）；已经过了就直接返回。

    假 Provider 的发射节奏靠它自校正：不是"每帧 sleep 固定值"，而是"睡到下一帧
    的计划时刻"——否则 sleep 粒度与处理开销会一路吃掉速率，3000 tok/s 会变成 2400。
    """
    delay = deadline - time.perf_counter()
    if delay > 0:
        time.sleep(delay)
