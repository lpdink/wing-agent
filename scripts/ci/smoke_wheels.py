#!/usr/bin/env python3
"""Test native wheels from the repository root (Python 3.12, pip, uv).

    python -m pip download -d old wing-agent==0.10.0
    python scripts/ci/smoke_wheels.py dist --version 0.11.0 --old-dir old

Both wheel directories are local. All installs and launches use disposable homes.
"""

from __future__ import annotations

import argparse
import fcntl
import http.client
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager, suppress
from pathlib import Path
from typing import Generator, NamedTuple

HOST = "127.0.0.1"
COMMANDS = {"wing", "wing-gateway"}


class Release(NamedTuple):
    version: str
    commit: str

    def cli_version(self) -> str:
        labels = {"a": "alpha", "b": "beta", "rc": "rc", ".dev": "dev"}
        return re.sub(
            r"(a|b|rc|\.dev)(\d+)$", lambda m: f"-{labels[m[1]]}.{m[2]}", self.version
        )


OLD = Release("0.10.0", "3969411")


def require(condition: bool, message: str) -> None:
    if not condition:
        raise RuntimeError(message)


class Sandbox:
    def __init__(self, root: Path) -> None:
        self.root = root
        self.home = root / "user home"
        self.home.mkdir(parents=True)
        self.tools = root / "tool bin"
        self.env = {
            "PATH": os.defpath,
            "HOME": str(self.home),
            "WING_HOME": str(self.home / "custom wing"),
            "TMPDIR": str(root),
            "LANG": "en_US.UTF-8" if sys.platform == "darwin" else "C.UTF-8",
            "PIP_CONFIG_FILE": os.devnull,
            "PIP_DISABLE_PIP_VERSION_CHECK": "1",
            "PIP_NO_CACHE_DIR": "1",
            "UV_NO_CONFIG": "1",
            "UV_NO_CACHE": "1",
            "UV_OFFLINE": "1",
            "UV_PYTHON_DOWNLOADS": "never",
            "UV_TOOL_DIR": str(root / "tools"),
            "UV_TOOL_BIN_DIR": str(self.tools),
        }
        if sys.platform == "linux":
            # setup-python can supply a dynamically linked interpreter.
            self.env["LD_LIBRARY_PATH"] = str(Path(sys.base_prefix) / "lib")

    def run(
        self, *args: str | Path, env: dict[str, str] | None = None, check: bool = True
    ) -> subprocess.CompletedProcess[str]:
        result = subprocess.run(
            args,
            cwd=self.root,
            env=env or self.env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=120,
        )
        if check and result.returncode:
            raise RuntimeError(
                f"{args} exited {result.returncode}\n{result.stdout}\n{result.stderr}"
            )
        return result

    def check_home(self) -> None:
        files = list(self.home.iterdir())
        require(not files, f"Installation wrote to the user home: {files}")

    def install(self, installer: str, dist: Path, release: Release, venv: Path) -> Path:
        print(
            f"{installer} install wing-agent=={release.version} in {venv}", flush=True
        )
        python = venv / "bin/python"
        if installer == "pip":
            if not venv.exists():
                self.run(sys.executable, "-I", "-m", "venv", venv)
            command = [str(python), "-I", "-m", "pip", "install"]
        else:
            if not venv.exists():
                self.run(uv(), "venv", "--python", sys.executable, venv)
            command = [uv(), "pip", "install", "--python", str(python)]
        self.run(
            *command,
            "--no-index",
            "--only-binary",
            ":all:",
            "--find-links",
            dist,
            "--upgrade",
            f"wing-agent=={release.version}",
        )
        self.check_home()
        result = self.run(
            python,
            "-I",
            "-c",
            """
from importlib import metadata, util
import json
packages = ["wing-agent", "wing-cli", "wing-gateway"]
files = metadata.files("wing-agent")
print(json.dumps({
    "versions": [metadata.version(p) for p in packages],
    "modules": [m for m in ("wing_agent", "wing") if util.find_spec(m)],
    "metadata_only": bool(files) and all(p.parts[0].endswith(".dist-info") for p in files),
}))
""",
        )
        require(
            json.loads(result.stdout)
            == {
                "versions": [release.version] * 3,
                "modules": ["wing_agent", "wing"] if release == OLD else [],
                "metadata_only": release != OLD,
            },
            f"Unexpected installed distributions: {result.stdout}",
        )
        if release != OLD:
            check_native(python.parent)
        return python.parent

    def tool_install(self, dist: Path, release: Release) -> Path:
        command = [
            uv(),
            "tool",
            "install",
            "--python",
            sys.executable,
            "--no-index",
            "--no-build",
            "--find-links",
            str(dist),
        ]
        result = self.run(*command, f"wing-agent=={release.version}", check=False)
        output = result.stdout + result.stderr
        print(
            f"uv tool install wing-agent exited {result.returncode}\n{output}",
            flush=True,
        )
        require(
            result.returncode != 0
            and "no executables" in output.lower()
            and "wing-agent" in output
            and not list(self.tools.glob("*")),
            "Expected uv to reject the commandless meta package",
        )
        self.check_home()
        print(
            "uv tool install wing-cli --with-executables-from wing-gateway", flush=True
        )
        self.run(
            *command,
            f"wing-cli=={release.version}",
            "--with-executables-from",
            f"wing-gateway=={release.version}",
        )
        self.check_home()
        return self.tools


def check_native(directory: Path) -> None:
    magic = b"\xcf\xfa\xed\xfe" if sys.platform == "darwin" else b"\x7fELF"
    for name in COMMANDS:
        binary = directory / name
        with binary.open("rb") as stream:
            require(
                stream.read(4) == magic and os.access(binary, os.X_OK),
                f"Not a native executable: {binary}",
            )


def uv() -> str:
    executable = shutil.which("uv")
    if not executable:
        raise RuntimeError("uv is required on PATH")
    return str(Path(executable).absolute())


def wait_exit(pid: int) -> None:
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        time.sleep(0.05)
    raise RuntimeError(f"Gateway PID {pid} did not exit")


class Gateway:
    def __init__(self, box: Sandbox, binary_dir: Path) -> None:
        self.box = box
        self.root = box.root / "gateway home"
        self.lock = self.root / "core/gateway.lock"
        self.lock.parent.mkdir(parents=True)
        with socket.socket() as listener:
            listener.bind((HOST, 0))
            self.port = listener.getsockname()[1]
        require(self.port != 32523, "Refusing to use the default gateway port")
        self.config = self.lock.with_name("config.yaml")
        self.config.write_text(f"""\
gateway:
  host: {HOST}
  port: {self.port}
providers:
  - name: smoke
    base_url: http://127.0.0.1:1/v1
    api_key: smoke
    models: [{{name: smoke}}]
agents: [{{name: default, model: smoke}}]
""")
        self.contents = self.config.read_bytes()
        self.env = box.env | {"WING_HOME": str(self.root), "PATH": str(binary_dir)}
        self.bin = binary_dir

    def cli(self, *args: str) -> str:
        require(
            self.config.read_bytes() == self.contents, "Gateway configuration changed"
        )
        return self.box.run(self.bin / "wing", *args, env=self.env).stdout.strip()

    def version(self, release: Release) -> None:
        line = self.cli("--version")
        print(line, flush=True)
        require(
            line.startswith(f"wing {release.cli_version()} ({release.commit}) "),
            f"Expected {release}, got {line!r}",
        )

    def holder(self) -> dict:
        if self.lock.exists():
            with self.lock.open("r+b") as stream:
                try:
                    fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    data = json.load(stream)
                    require(
                        data["host"] == HOST
                        and data["port"] == self.port
                        and data["pid"] > 1,
                        f"Wrong gateway owner: {data}",
                    )
                    return data
        return {}

    def health(self, release: Release) -> int:
        connection = http.client.HTTPConnection(HOST, self.port, timeout=3)
        try:
            connection.request("GET", "/api/health")
            response = connection.getresponse()
            data = json.load(response)
            require(
                response.status == 200
                and data["service"] == "wing-gateway"
                and data["status"] == "ok",
                f"Unhealthy: {data}",
            )
        finally:
            connection.close()
        owner = self.holder()
        print(f"{HOST}:{self.port} pid={owner.get('pid')} {data}", flush=True)
        for info in (owner, data):
            require(
                (info.get("version"), info.get("commit")) == release,
                f"Expected {release}, got {info}",
            )
        pid = owner["pid"]
        os.kill(pid, 0)
        return pid

    def ps(self, release: Release) -> int:
        require(
            json.loads(self.cli("ps", "--json")) == [], "Expected an empty session list"
        )
        return self.health(release)

    def restart(self, previous: int, release: Release) -> int:
        require(self.holder().get("pid") == previous, "Unexpected PID before restart")
        receipt = json.loads(self.cli("restart", "--json"))
        require(
            receipt == {"host": HOST, "port": self.port, "ok": True, "stop": "stopped"},
            f"Unexpected restart: {receipt}",
        )
        pid = self.health(release)
        require(pid != previous, "Restart reused the old gateway")
        wait_exit(previous)
        return pid

    def stop(self, pid: int) -> None:
        require(self.holder().get("pid") == pid, "Unexpected PID before stop")
        require(self.cli("stop") == "Gateway stopped", "Gateway did not confirm stop")
        wait_exit(pid)
        require(not self.holder(), "Gateway lock still held")
        with socket.socket() as sock:
            sock.settimeout(2)
            require(sock.connect_ex((HOST, self.port)) != 0, "Gateway port still open")

    def direct(self, release: Release) -> None:
        # Only the two exports are on PATH, even when the driver lives in a venv.
        require(
            {p.name for p in self.bin.iterdir()} == COMMANDS,
            "Unexpected executable on PATH",
        )
        self.env.pop("LD_LIBRARY_PATH", None)
        self.version(release)
        with subprocess.Popen(
            [self.bin / "wing-gateway", "-H", HOST, "-p", str(self.port)],
            cwd=self.box.root,
            env=self.env,
            stdin=subprocess.DEVNULL,
        ) as child:
            try:
                deadline = time.monotonic() + 10
                while True:
                    require(child.poll() is None, f"Gateway exited {child.returncode}")
                    try:
                        pid = self.health(release)
                        break
                    except ConnectionRefusedError:
                        require(time.monotonic() < deadline, "Gateway did not start")
                        time.sleep(0.05)
                require(pid == child.pid, "Wrong direct gateway PID")
                self.cli("stop")
                # The gateway re-raises SIGTERM after a graceful HTTP shutdown.
                code = child.wait(timeout=10)
                require(code == -signal.SIGTERM, f"Unexpected gateway exit: {code}")
            finally:
                if child.poll() is None:
                    child.kill()


@contextmanager
def gateway(box: Sandbox, binary_dir: Path) -> Generator[Gateway, None, None]:
    instance = Gateway(box, binary_dir)
    try:
        yield instance
    finally:
        if owner := instance.holder():
            pid = owner["pid"]
            with suppress(ProcessLookupError):
                os.kill(pid, signal.SIGTERM)
                wait_exit(pid)


def smoke(root: Path, dist: Path, release: Release, old: Path | None) -> None:
    for installer in ("pip", "uv"):
        box = Sandbox(root / f"{installer} fresh")
        binaries = box.install(installer, dist, release, box.root / "new venv")
        with gateway(box, binaries) as server:
            server.version(release)
            pid = server.ps(release)
            server.stop(server.restart(pid, release))

        if old:
            upgrade = Sandbox(root / f"{installer} upgrade")
            venv = upgrade.root / "same venv"
            with gateway(upgrade, upgrade.install(installer, old, OLD, venv)) as server:
                server.version(OLD)
                pid = server.ps(OLD)
                upgrade.install(installer, dist, release, venv)
                server.version(release)
                require(server.ps(OLD) == pid, "Upgrade displaced the running gateway")
                server.cli("start")
                require(
                    server.health(OLD) == pid, "Start displaced the running gateway"
                )
                server.stop(server.restart(pid, release))

    box = Sandbox(root / "uv tool")
    binaries = box.tool_install(dist, release)
    check_native(binaries)
    with gateway(box, binaries) as server:
        server.direct(release)
        server.stop(server.ps(release))

    box = Sandbox(root / "discovery")
    with gateway(box, binaries) as server:
        decoy = server.root / "venv/bin/wing-gateway"
        decoy.parent.mkdir(parents=True)
        decoy.write_text('#!/bin/sh\n: > "$WING_HOME/decoy-ran"\nexit 1\n')
        decoy.chmod(0o700)
        pid = server.ps(release)
        server.stop(server.restart(pid, release))

        local = server.root / "bin/wing-gateway"
        empty = box.root / "empty path"
        empty.mkdir()
        server.env["PATH"] = str(empty)
        result = box.run(binaries / "wing", "start", env=server.env, check=False)
        require(
            result.returncode != 0
            and "wing-gateway not found" in result.stderr
            and str(local) in result.stderr
            and str(empty / "wing-gateway") in result.stderr
            and str(decoy) not in result.stderr
            and not server.holder(),
            f"Expected a missing gateway: {result}",
        )
        require(not (server.root / "decoy-ran").exists(), "Ran an unlisted gateway")

        local.parent.mkdir()
        shutil.copy2(binaries / "wing-gateway", local)
        server.cli("start")
        pid = server.health(release)
        local.unlink()
        server.env["WING_GATEWAY_CMD"] = str(binaries / "wing-gateway")
        require(server.ps(release) == pid, "Discovery displaced the running gateway")
        server.stop(server.restart(pid, release))
        server.env["PATH"] = str(binaries)
        server.env["WING_GATEWAY_CMD"] = str(server.root / "missing")
        result = box.run(binaries / "wing", "start", env=server.env, check=False)
        require(
            result.returncode != 0
            and "WING_GATEWAY_CMD" in result.stderr
            and not server.holder(),
            f"Invalid override did not fail explicitly: {result}",
        )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dist", type=Path)
    parser.add_argument("--version", required=True)
    parser.add_argument("--old-dir", type=Path)
    args = parser.parse_args()
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    uv_version = subprocess.check_output([uv(), "--version"], text=True).strip()
    print(
        f"Testing {args.version} at {head} with {sys.version} and {uv_version}",
        flush=True,
    )
    with tempfile.TemporaryDirectory(prefix="wing wheels ") as work:
        smoke(
            Path(work).resolve(),
            args.dist.resolve(strict=True),
            Release(args.version, head[:7]),
            args.old_dir.resolve(strict=True) if args.old_dir else None,
        )
    print("Native wheel smoke passed")


if __name__ == "__main__":
    main()
