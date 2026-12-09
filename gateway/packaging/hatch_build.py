"""Package the production Go executable as a platform wheel script."""

from __future__ import annotations

import re
import subprocess
from pathlib import Path
from typing import Any

from hatchling.builders.hooks.plugin.interface import BuildHookInterface

GATEWAY_COMMAND = "github.com/lpdink/wing-agent/gateway/cmd/wing-gateway"


def wheel_platform(binary: Path) -> str:
    info = subprocess.check_output(["go", "version", "-m", str(binary)], text=True)
    if f"\tpath\t{GATEWAY_COMMAND}\n" not in info:
        raise ValueError(f"{binary} is not the Go Gateway command")
    settings = dict(re.findall(r"^\s+build\s+(\w+)=(\S+)$", info, re.MULTILINE))
    if settings.get("CGO_ENABLED") != "0":
        raise ValueError("the distributed Gateway must be built with CGO_ENABLED=0")
    match settings.get("GOOS"), settings.get("GOARCH"):
        case "linux", "amd64":
            return "manylinux_2_28_x86_64"
        case "darwin", "arm64":
            commands = subprocess.check_output(["otool", "-l", str(binary)], text=True)
            minimum = re.search(
                r"^\s+minos (\d+)\.(\d+)(?:\.\d+)?$", commands, re.MULTILINE
            )
            if minimum is None:
                raise ValueError(f"{binary} lacks a Mach-O minimum macOS version")
            return f"macosx_{minimum[1]}_{minimum[2]}_arm64"
        case _:
            raise ValueError(f"unsupported Go Gateway wheel target: {binary}")


class NativeGatewayWheel(BuildHookInterface):
    def initialize(self, version: str, build_data: dict[str, Any]) -> None:
        repo = Path(self.root).parents[1]
        binary = repo / "target" / "go" / "wing-gateway"
        build_data["tag"] = f"py3-none-{wheel_platform(binary)}"
        build_data["pure_python"] = False
        build_data["shared_scripts"][str(binary)] = "wing-gateway"
        build_data["shared_data"][str(repo / "LICENSE")] = (
            "share/licenses/wing-gateway/LICENSE"
        )
