"""Exercise Fleet through real gateways and an isolated OpenSSH process boundary."""

import asyncio
import json
import os
import signal
import sys
from pathlib import Path
from typing import Any

import httpx
import pytest
import yaml
from websockets.asyncio.client import connect
from websockets.exceptions import InvalidStatus
from websockets.typing import Origin

from wing_sdk.http_client import GatewayClient

from wing_probe import ProbeEnv, Script, Turn
from wing_probe.driver.session import Driver

_FAKE_SSH = r"""
import asyncio
import json
import os
import signal
import sys


async def relay(reader, writer):
    while chunk := await reader.read(65536):
        writer.write(chunk)
        await writer.drain()
    if writer.can_write_eof():
        writer.write_eof()


async def forward(reader, writer, remote_port):
    remote_writer = None
    try:
        try:
            remote_reader, remote_writer = await asyncio.open_connection('127.0.0.1', remote_port)
        except ConnectionRefusedError:
            fault = os.environ.get('PROBE_FAKE_SSH_FAULT')
            if fault:
                # Deliver EOF after the hub sends its upgrade, even on an immediate refusal.
                async with asyncio.timeout(2):
                    headers = await reader.readuntil(b'\r\n\r\n')
                if b'\r\nupgrade: websocket\r\n' in headers.lower():
                    with open(fault + '.refused', 'w') as marker:
                        marker.write(str(remote_port))
            return
        pipes = (asyncio.create_task(relay(reader, remote_writer)),
                 asyncio.create_task(relay(remote_reader, writer)))
        try:
            await asyncio.gather(*pipes)
        finally:
            for pipe in pipes:
                pipe.cancel()
            await asyncio.gather(*pipes, return_exceptions=True)
    except (OSError, asyncio.IncompleteReadError):
        pass
    finally:
        writer.close()
        if remote_writer is not None:
            remote_writer.close()


async def master(control):
    listeners = []
    active = set()
    stopping = asyncio.Event()
    asyncio.get_running_loop().add_signal_handler(signal.SIGTERM, stopping.set)

    def start_forward(reader, writer, remote):
        task = asyncio.create_task(forward(reader, writer, remote))
        active.add(task)
        task.add_done_callback(active.discard)

    async def configure(reader, writer):
        try:
            local, remote = json.loads(await reader.readline())
            listeners.append(await asyncio.start_server(
                lambda reader, writer: start_forward(reader, writer, remote), '127.0.0.1', local
            ))
        except OSError:
            writer.write(b'busy\n')
        else:
            writer.write(b'ok\n')
        finally:
            await writer.drain()
            writer.close()
            await writer.wait_closed()

    server = await asyncio.start_unix_server(configure, control)
    try:
        await stopping.wait()
    finally:
        for listener in [server, *listeners]:
            listener.close()
        for task in active.copy():
            task.cancel()
        await asyncio.gather(*active, return_exceptions=True)
        for listener in [server, *listeners]:
            await listener.wait_closed()


async def main():
    args = sys.argv[1:]
    control = args[args.index('-S') + 1]
    assert args[-2] == '--'
    assert os.environ['LC_ALL'] == 'C'
    assert os.environ['SSH_ASKPASS_REQUIRE'] == 'never'
    assert not {'WING_SESSION_ID', 'WING_WORKSPACE', 'WING_MODEL_NAME'} & os.environ.keys()
    event = {'pid': os.getpid(), 'parent': os.getppid(), 'control': control,
             'alias': args[-1], 'args': args, 'home': os.environ['HOME']}
    fd = os.open(os.environ['PROBE_FAKE_SSH_LOG'], os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    try:
        os.write(fd, (json.dumps(event) + '\n').encode())
    finally:
        os.close(fd)
    fault = os.environ.get('PROBE_FAKE_SSH_FAULT')
    if args[:3] == ['-N', '-T', '-M']:
        if fault and os.path.exists(fault + '.denied'):
            print('Access denied\n  for this host', file=sys.stderr)
            return 255
        await master(control)
        return 0
    assert args[:2] == ['-F', '/dev/null'] and args[args.index('-O')+1] == 'forward'
    local_host, local_port, remote_host, remote_port = args[args.index('-L') + 1].split(':')
    assert local_host == remote_host == '127.0.0.1'
    if fault and os.path.exists(fault + '.busy'):
        return 1
    reader, writer = await asyncio.open_unix_connection(control)
    try:
        writer.write(json.dumps([int(local_port), int(remote_port)]).encode() + b'\n')
        await writer.drain()
        return 0 if await reader.readline() == b'ok\n' else 1
    finally:
        writer.close()
        await writer.wait_closed()


if __name__ == '__main__':
    raise SystemExit(asyncio.run(main()))
"""


def install_fake_ssh(root: Path) -> tuple[dict[str, str], Path]:
    bin_dir = root / "bin"
    bin_dir.mkdir(parents=True)
    ssh = bin_dir / "ssh"
    ssh.write_text(f"#!{sys.executable}\n" + _FAKE_SSH)
    ssh.chmod(0o700)
    log = root / "ssh-events.jsonl"
    return {
        "PATH": f"{bin_dir}:{os.environ['PATH']}",
        "PROBE_FAKE_SSH_LOG": str(log),
    }, log


def _auth(key: str) -> dict[str, Any]:
    return {"enabled": True, "keys": [{"key": key}]}


class _Hub(ProbeEnv):
    def __init__(self, root: Path, port: int, overrides: dict[str, str]) -> None:
        super().__init__(root, auth=_auth("probe-hub-key"), env_overrides=overrides)
        self.remote_port = port
        self.ssh_config = self.user_home / ".ssh" / "config"
        self.ssh_config.parent.mkdir(parents=True)
        self.ssh_config.write_text("Include parts/*\n")
        self.machine = self.ssh_config.parent / "parts" / "01-dev"
        self.machine.parent.mkdir()
        self.machine.write_text("Host dev\nHostName %h.example\nUser ssh-user\n")

    async def stop(self) -> None:
        await self.shutdown()

    def _render_config(self, port: int) -> str:
        document = yaml.safe_load(super()._render_config(port))
        document["fleet"] = {
            "remote_port": self.remote_port,
            "connect_timeout_seconds": 2,
            "probe_interval_seconds": 300,
            "hosts": {"dev": {"api_key": "probe-remote-key", "user": "override"}},
        }
        document["gateway"]["cors"] = {"origins": ["https://ui.example.test"]}
        return yaml.safe_dump(document, sort_keys=False)


class _ProxiedRemote:
    def __init__(self, hub: ProbeEnv, remote: ProbeEnv) -> None:
        self.gateway_url = hub.gateway_url + "/m/dev"
        self.started_at = remote.started_at
        self.artifacts_path = remote.artifacts_path
        self._remote = remote

    def session_dir(self, session_id: str) -> Path:
        return self._remote.session_dir(session_id)


def _masters(log: Path) -> list[dict[str, Any]]:
    events = [json.loads(line) for line in log.read_text().splitlines()]
    return [event for event in events if "-M" in event["args"]]


def _running(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


async def _until_offline(client: httpx.AsyncClient) -> dict[str, Any]:
    async with asyncio.timeout(5):
        while True:
            hosts = (await client.get("/api/fleet/hosts")).json()["hosts"]
            if hosts[-1]["status"] == "offline":
                assert hosts[-1]["health"] is None and hosts[-1]["error"]
                return hosts[-1]
            await asyncio.sleep(0.01)


@pytest.mark.asyncio
async def test_gateway_fleet_fake_ssh_lifecycle(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("NO_PROXY", "127.0.0.1,localhost,::1")
    monkeypatch.setenv("no_proxy", "127.0.0.1,localhost,::1")
    overrides, log = install_fake_ssh(tmp_path / "fake")
    async with ProbeEnv(tmp_path / "remote", auth=_auth("probe-remote-key")) as remote:
        assert remote.port is not None
        hub = _Hub(tmp_path / "hub", remote.port, overrides)
        async with (
            hub,
            httpx.AsyncClient(
                base_url=hub.gateway_url,
                headers={"Authorization": "Bearer probe-hub-key"},
                trust_env=False,
            ) as client,
        ):
            _, dev = (await client.post("/api/fleet/refresh")).json()["hosts"]
            assert (dev["alias"], dev["hostname"], dev["user"], dev["status"]) == (
                "dev",
                "dev.example",
                "override",
                "online",
            )
            [first] = _masters(log)
            assert first["home"] == str(hub.user_home)
            assert first["args"][-4:] == ["-l", "override", "--", "dev"]
            assert _running(first["pid"])
            async with GatewayClient(
                hub.gateway_url + "/m/dev", api_key="probe-hub-key"
            ) as sdk:
                result = await sdk.create_session(workspace=str(remote.root))
                assert remote.session_dir(result["session_id"]).is_dir()

            ws_url = (
                hub.gateway_url.replace("http:", "ws:")
                + "/m/dev/ws?api_key=probe-hub-key"
            )
            with pytest.raises(InvalidStatus) as denied:
                async with connect(
                    ws_url, origin=Origin("https://foreign.test"), proxy=None
                ):
                    pytest.fail("Foreign origin reached the Fleet upstream")
            assert denied.value.response.status_code == 403
            # The hub accepts its configured origin, while the remote applies its own list.
            with pytest.raises(InvalidStatus) as rejected:
                async with connect(
                    ws_url, origin=Origin("https://ui.example.test"), proxy=None
                ):
                    pytest.fail("Remote Gateway accepted a foreign origin")
            assert rejected.value.response.status_code == 403
            assert (
                json.loads(rejected.value.response.body)["error"]
                == "fleet_upstream_rejected"
            )

            provider = "probe/default"
            remote.register(
                provider, Script(Turn.of(text="Remotely generated", chunk=3))
            )
            driver = await Driver.connect(
                _ProxiedRemote(hub, remote), api_key="probe-hub-key"
            )
            try:
                session = await driver.session(workspace=remote.root)
                await session.chat("Use the Fleet tunnel")
            finally:
                await driver.close()
            assert len(remote.provider.requests.all()) == 1
            assert _masters(log) == [first]

            os.kill(first["pid"], signal.SIGTERM)
            await _until_offline(client)
            _, dev = (await client.post("/api/fleet/refresh")).json()["hosts"]
            assert dev["status"] == "online"
            assert (
                not _running(first["pid"])
                and not Path(first["control"]).parent.exists()
            )
            first, second = _masters(log)

            async with connect(ws_url, proxy=None) as ws:
                assert json.loads(await ws.recv())["client_id"]
                hub.machine.write_text("Host dev\nHostName moved.example\nPort 2222\n")
                _, moved = (await client.post("/api/fleet/refresh")).json()["hosts"]
                async with asyncio.timeout(5):
                    await ws.wait_closed()
                assert (ws.close_code, ws.close_reason) == (
                    1011,
                    "Upstream connection lost",
                )
            assert (moved["hostname"], moved["status"]) == ("moved.example", "online")
            assert [item["alias"] for item in _masters(log)] == ["dev", "dev", "dev"]
            assert (
                not _running(second["pid"])
                and not Path(second["control"]).parent.exists()
            )

            document = yaml.safe_load(hub.config_path.read_text())
            document["fleet"]["enabled"] = False
            hub.config_path.write_text(yaml.safe_dump(document, sort_keys=False))
            assert (await client.post("/api/system/reload")).json()["ok"]
            hosts = (await client.get("/api/fleet/hosts")).json()["hosts"]
            assert [host["alias"] for host in hosts] == ["local"]
            assert (await client.get("/m/dev/api/models")).status_code == 404
            third = _masters(log)[-1]
            assert (
                not _running(third["pid"])
                and not Path(third["control"]).parent.exists()
            )

            document["fleet"]["enabled"] = True
            hub.config_path.write_text(yaml.safe_dump(document, sort_keys=False))
            assert (await client.post("/api/system/reload")).json()["ok"]
            _, dev = (await client.post("/api/fleet/refresh")).json()["hosts"]
            assert dev["status"] == "online"

        for master in _masters(log):
            assert (
                not _running(master["pid"])
                and not Path(master["control"]).parent.exists()
            )
