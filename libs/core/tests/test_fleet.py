import asyncio
from dataclasses import dataclass, field

import httpx
import pytest

from wing.config import FleetConfig, FleetHostConfig, build_catalog
from wing.config.document import (
    node_at_path,
    SparseDocument,
    mask_secrets,
    resolve_secrets,
    secret_states,
)
from wing.gateway.fleet import supervisor as supervisor_module
from wing.gateway.fleet import transport
from wing.gateway.fleet.ssh_config import HostSpec, discover_hosts
from wing.gateway.fleet.supervisor import FleetSupervisor


def test_ssh_discovery_includes_host_defaults_and_never_evaluates_match(tmp_path):
    config = tmp_path / "config"
    parts = tmp_path / "parts"
    parts.mkdir()
    (parts / "10-dev").write_text(
        "Host dev stage test-*! host[1] !blocked\n HostName = %h.example\n"
        ' User "builder"\n Include parts/nested\n'
    )
    (parts / "nested").write_text("Include config\nUser too-late\n")
    config.write_text(
        'Include "parts/10-*"\n'
        'Match exec "echo never"\n HostName match-only\n Include parts/conditional\n'
        "Host localhost local no-host\n User someone\n"
        "Host override\nHost stage\n HostName later\n"
        "Host *\n User fallback\n"
    )
    (parts / "conditional").write_text("Host hidden\nHostName hidden.example\n")
    settings = FleetConfig(
        include=["de*", "stage", "override", "hidden", "local", "no-host"],
        exclude=["stage"],
        hosts={"override": FleetHostConfig(hostname="other", user="custom", port=8000)},
    )
    dev, override = discover_hosts(config, settings)
    assert (dev.alias, dev.hostname, dev.user, dev.port) == (
        "dev",
        "dev.example",
        "builder",
        32523,
    )
    assert (override.alias, override.hostname, override.user, override.port) == (
        "override",
        "other",
        "custom",
        8000,
    )
    assert (dev.hostname_override, dev.user_override) == (None, None)


def test_ssh_environment_include_and_static_match(tmp_path, monkeypatch):
    included = tmp_path / "hosts with spaces"
    included.write_text("Host imported\nHostName imported.example\n")
    marker = tmp_path / "unexpected-exec"
    monkeypatch.setenv("FLEET_TEST_INCLUDE", str(included))
    config = tmp_path / "config"
    config.write_text(
        'Include "${FLEET_TEST_INCLUDE}"\n'
        "Match host matched\nHostName matched.example\n"
        "Match originalhost original\nHostName original.example\n"
        "Match all\nUser common\n"
        f'Match exec "touch {marker}"\nHostName dynamic.example\n'
        "Host matched original dynamic\nUser later\n"
    )
    assert [
        (host.alias, host.hostname, host.user)
        for host in discover_hosts(config, FleetConfig())
    ] == [
        ("imported", "imported.example", "common"),
        ("matched", "matched.example", "common"),
        ("original", "original.example", "common"),
    ]
    assert not marker.exists()


def test_fleet_settings_map_value_paths():
    catalog = build_catalog()
    for path, template, kind in (
        ("fleet.hosts.dev.port", "fleet.hosts[].port", "int"),
        ('fleet.hosts["dev.one"].port', "fleet.hosts[].port", "int"),
        ('fleet.hosts["dev.one"].api_key', "fleet.hosts[].api_key", "secret"),
        ("fleet.hosts.dev", "fleet.hosts[]", "object"),
        ("fleet.hosts", "fleet.hosts", "map"),
        ("fleet.hosts[].port", "fleet.hosts[].port", "int"),
    ):
        node = node_at_path(catalog, path)
        assert node is not None and (node.path, node.kind) == (template, kind)
        assert node.secret == (kind == "secret")
    assert node_at_path(catalog, 'fleet.hosts["dev.one"].nope') is None
    assert node_at_path(catalog, "fleet.hosts[0].port") is None


def test_fleet_settings_map_masks_and_restores_keys_by_alias():
    catalog = build_catalog()
    for path in (
        'fleet.hosts["dev.one"].api_key',
        "fleet.hosts.dev.api_key",
        "fleet.hosts[].api_key",
    ):
        node = node_at_path(catalog, path)
        assert node is not None and node.secret
    current = SparseDocument({"fleet": {"hosts": {"dev.one": {"api_key": "private"}}}})
    masked = mask_secrets(current, catalog)
    assert masked == {"fleet": {"hosts": {"dev.one": {"api_key": None}}}}
    assert (
        secret_states(current, catalog)['fleet.hosts["dev.one"].api_key'].state == "set"
    )
    assert (
        resolve_secrets(SparseDocument(masked), current, catalog).document.data
        == current.data
    )
    renamed = SparseDocument({"fleet": {"hosts": {"other": {"api_key": None}}}})
    assert resolve_secrets(renamed, current, catalog).document.data == {
        "fleet": {"hosts": {"other": {}}}
    }


@dataclass
class FakeTunnel:
    port: int
    dead: asyncio.Event = field(default_factory=asyncio.Event)
    closed: asyncio.Event = field(default_factory=asyncio.Event)

    async def wait(self):
        await self.dead.wait()

    async def aclose(self):
        self.closed.set()


@pytest.mark.asyncio
async def test_supervisor_retry_refresh_reconcile_and_cleanup(tmp_path, monkeypatch):
    attempts = []
    opened = []
    health_ok = True

    async def open_tunnel(host, _timeout):
        attempts.append((host.alias, asyncio.get_running_loop().time()))
        if len(attempts) <= 2:
            raise OSError("SSH refused")
        tunnel = FakeTunnel(host.port)
        opened.append(tunnel)
        return tunnel

    def report(request):
        assert request.url.path == "/api/health"
        if not health_ok:
            return httpx.Response(503)
        return httpx.Response(
            200,
            json={
                "status": "ok",
                "service": "wing-gateway",
                "version": "test",
                "commit": None,
                "uptime": 1,
            },
        )

    real_client = httpx.AsyncClient
    monkeypatch.setattr(
        supervisor_module.httpx,
        "AsyncClient",
        lambda **kwargs: real_client(transport=httpx.MockTransport(report), **kwargs),
    )
    monkeypatch.setattr(supervisor_module, "_INITIAL_BACKOFF", 0.025)
    config_file = tmp_path / "config"
    config_file.write_text(
        "Host dev\nHostName dev.example\nHost other\nHostName other.example\n"
    )
    config = FleetConfig(include=["dev"], probe_interval_seconds=5)
    fleet = FleetSupervisor(tunnel_factory=open_tunnel, ssh_config=config_file)
    await fleet.start(config)
    try:
        async with asyncio.timeout(3):
            while len(attempts) < 3 or fleet.target("dev")[1] is None:
                await asyncio.sleep(0.01)
        assert attempts[1][1] - attempts[0][1] >= 0.02
        assert attempts[2][1] - attempts[1][1] >= 0.04
        first = opened[0]
        assert (fleet.hosts()[0].status, fleet.hosts()[0].error) == ("online", None)
        first.dead.set()
        async with asyncio.timeout(3):
            await first.closed.wait()
        assert fleet.hosts()[0].status == "offline"
        assert fleet.hosts()[0].health is None
        await fleet.refresh(config)
        assert fleet.target("dev")[1] is not None
        second = opened[1]
        health_ok = False
        await fleet.refresh(config)
        assert second.closed.is_set()
        assert fleet.hosts()[0].error
        health_ok = True
        config.remote_port = 6421
        await fleet.refresh(config)
        connection = fleet.target("dev")[1]
        assert connection is not None and connection.port == 6421
        third = opened[-1]
        config.include = ["other"]
        await fleet.refresh(config)
        assert third.closed.is_set()
        assert fleet.target("dev") == (False, None)
        assert fleet.hosts()[0].alias == "other"
        config.include = []
        await fleet.refresh(config)
        unchanged = fleet.target("dev")[1]
        replaced = fleet.target("other")[1]
        assert unchanged is not None and replaced is not None
        config_file.write_text(
            config_file.read_text().replace("other.example", "moved.example")
        )
        await fleet.refresh(config)
        assert fleet.target("dev")[1] is unchanged
        assert fleet.target("other")[1] is not replaced
        assert (
            isinstance(replaced.tunnel, FakeTunnel) and replaced.tunnel.closed.is_set()
        )
        config_file.write_text("Port 2222\n" + config_file.read_text())
        await fleet.refresh(config)
        assert fleet.target("dev")[1] is not unchanged
    finally:
        await fleet.stop()
    assert all(tunnel.closed.is_set() for tunnel in opened)
    assert fleet.hosts() == []


@pytest.mark.asyncio
async def test_ssh_retries_a_loopback_bind_collision(tmp_path, monkeypatch):
    control = tmp_path / "ssh"
    control.touch()
    ports = iter([11221, 11222])
    commands = []

    @dataclass
    class ControlCommand:
        returncode: int

        async def communicate(self):
            return b"", b"Mux request failed" if self.returncode else b""

    async def spawn(*args):
        commands.append(args)
        return ControlCommand(255 if len(commands) == 1 else 0)

    monkeypatch.setattr(transport, "_reserve_port", lambda: next(ports))
    monkeypatch.setattr(transport, "_spawn", spawn)
    host = HostSpec("remote", "host.example", None, 32523)
    assert await transport._forward(control, host) == 11222
    assert [args[7] for args in commands] == [
        "127.0.0.1:11221:127.0.0.1:32523",
        "127.0.0.1:11222:127.0.0.1:32523",
    ]
