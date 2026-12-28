"""有界等待网关后台日志落盘。"""

from __future__ import annotations

import asyncio
import re
import time

from wing_probe import Probe
from wing_probe.env import candidate_gateway_binaries


def is_python_gateway(probe: Probe) -> bool:
    binary = probe.env.gateway_bin
    assert binary is not None
    return any(binary == path.resolve() for path in candidate_gateway_binaries())


async def wait_for_log(
    probe: Probe,
    pattern: str | re.Pattern[str],
    *,
    console: bool = False,
    offset: int = 0,
    within: float = 10.0,
) -> str:
    """返回匹配时的日志。控制台重启后沿用同一文件，offset 按字节计算。"""
    deadline = time.monotonic() + within
    while True:
        if console:
            with probe.env.log_path.open("rb") as stream:
                stream.seek(offset)
                text = stream.read().decode(errors="replace")
        else:
            folder = probe.env.wing_home / "core" / "logs"
            text = "\n".join(
                path.read_text(encoding="utf-8", errors="replace")
                for path in sorted(folder.glob("wing_*.log"))
            )
        if pattern in text if isinstance(pattern, str) else pattern.search(text):
            return text
        if time.monotonic() >= deadline:
            raise AssertionError(
                f"missing {pattern!r} after {within:g}s:\n{text[-2000:]}"
            )
        await asyncio.sleep(0.05)
