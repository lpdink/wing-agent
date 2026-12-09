"""Exercise an installed Gateway and optionally its sibling Rust CLI."""

from __future__ import annotations

import argparse
import http.client
import json
import signal
import socket
import sqlite3
import subprocess
import tempfile
import time
from contextlib import closing
from pathlib import Path
from typing import Any

HOST = "127.0.0.1"


def request(
    port: int, path: str, method: str = "GET", body: dict[str, Any] | None = None
) -> dict[str, Any]:
    connection = http.client.HTTPConnection(HOST, port, timeout=1)
    try:
        if body is None:
            connection.request(method, path)
        else:
            connection.request(
                method, path, json.dumps(body), {"Content-Type": "application/json"}
            )
        response = connection.getresponse()
        payload = response.read()
        if response.status != 200:
            raise RuntimeError(
                f"{method} {path} returned {response.status}: {payload!r}"
            )
        return json.loads(payload)
    finally:
        connection.close()


def ready(port: int, version: str, commit: str, config: Path) -> None:
    deadline = time.monotonic() + 10
    while True:
        try:
            health = request(port, "/api/health")
            break
        except OSError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.05)
    print(f"Health on port {port}: {health}", flush=True)
    assert health["service"] == "wing-gateway", health
    assert health["status"] == "ok", health
    assert health["version"] == version and health["commit"] == commit, health
    assert type(health["uptime"]) is int and health["uptime"] >= 0, health
    settings = request(port, "/api/settings/get")
    assert Path(settings["config_path"]) == config, settings
    status = request(port, "/api/settings/status")
    assert status["valid"] and not status["setup_mode"], status


def assert_wal_open(port: int, config: Path) -> None:
    database = config.with_name("wing.db")
    wal = config.with_name("wing.db-wal")
    assert database.is_file(), f"Gateway did not open {database}"
    if not wal.is_file() or wal.stat().st_size <= 32:
        # An already migrated database may open with an empty WAL. A future wake
        # writes synchronously through the gateway without talking to a provider.
        session = request(port, "/api/session/create", "POST", {"backend": "file"})
        wake = request(
            port,
            "/api/wake/create",
            "POST",
            {
                "kind": "timer",
                "spec": "in:1h",
                "target_session_id": session["session_id"],
                "prompt": "installation smoke",
            },
        )
        assert wake["created"], wake
    assert wal.is_file() and wal.stat().st_size > 32, (
        f"Gateway did not write WAL frames to {wal}"
    )
    with closing(
        sqlite3.connect(f"{database.as_uri()}?mode=ro", uri=True)
    ) as connection:
        assert connection.execute("PRAGMA journal_mode").fetchone() == ("wal",), (
            database
        )


def assert_stopped(port: int, config: Path) -> None:
    try:
        request(port, "/api/health")
    except ConnectionRefusedError:
        pass
    else:
        raise AssertionError("the Gateway is still listening after shutdown")
    wal = config.with_name("wing.db-wal")
    assert not wal.exists(), f"Gateway left {wal} behind"


def check_gateway(
    binary: Path, version: str, commit: str, wing: Path | None = None
) -> None:
    with tempfile.TemporaryDirectory(prefix="wing-gateway-smoke-") as tmp:
        root = Path(tmp).resolve()
        with socket.socket() as sock:
            sock.bind((HOST, 0))
            port = sock.getsockname()[1]
        config = root / "core" / "config.yaml"
        config.parent.mkdir()
        config.write_text(
            json.dumps(
                {
                    "gateway": {"host": HOST, "port": port},
                    "providers": [
                        {
                            "name": "demo",
                            "base_url": "http://127.0.0.1:1/v1",
                            "api_key": "fake",
                            "models": [{"name": "demo"}],
                        }
                    ],
                    "agents": [{"name": "default", "model": "demo"}],
                }
            ),
            encoding="utf-8",
        )
        # Use absolute executable paths, with no interpreters or package managers on PATH.
        env = {"HOME": str(root), "WING_HOME": str(root), "PATH": str(root / "bin")}
        subprocess.run([binary, "--help"], cwd=root, env=env, check=True, timeout=10)
        with subprocess.Popen(
            [binary, "--host", HOST, "--port", str(port)], cwd=root, env=env
        ) as gateway:
            try:
                ready(port, version, commit, config)
                assert_wal_open(port, config)
                assert request(port, "/api/shutdown", "POST") == {
                    "status": "shutting_down"
                }
                assert gateway.wait(timeout=10) == -signal.SIGTERM
                assert_stopped(port, config)
            finally:
                if gateway.poll() is None:
                    gateway.kill()

        if wing is not None:
            # An old venv executable must not shadow the sibling from this installation.
            old_gateway = root / "venv" / "bin" / "wing-gateway"
            old_gateway.parent.mkdir(parents=True)
            old_gateway.write_text("#!/bin/sh\nexit 86\n", encoding="utf-8")
            old_gateway.chmod(0o755)
            try:
                for command in ("start", "restart"):
                    subprocess.run(
                        [wing, command], cwd=root, env=env, check=True, timeout=20
                    )
                    ready(port, version, commit, config)
                    assert_wal_open(port, config)
                stopped = subprocess.check_output(
                    [wing, "stop"], cwd=root, env=env, timeout=20, text=True
                )
                assert stopped.strip() == "Gateway stopped", stopped
                assert_stopped(port, config)
                override = subprocess.run(
                    [wing, "start"],
                    cwd=root,
                    env={**env, "WING_GATEWAY_CMD": str(old_gateway)},
                    capture_output=True,
                    text=True,
                    timeout=20,
                )
                assert (
                    override.returncode != 0 and "exit status: 86" in override.stderr
                ), (
                    override.stdout,
                    override.stderr,
                )
            finally:
                subprocess.run([wing, "stop"], cwd=root, env=env, timeout=20)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--wing", type=Path)
    parser.add_argument("--version", required=True)
    parser.add_argument("--commit", required=True)
    args = parser.parse_args()
    wing = args.wing.absolute() if args.wing is not None else None
    check_gateway(args.binary.absolute(), args.version, args.commit[:7], wing)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
