import asyncio
import hashlib
from collections.abc import Callable
from dataclasses import dataclass, field

import httpx
import pytest

from pydantic import BaseModel

from wing.config import S, ApplyScope, FleetConfig, FleetHostConfig, build_catalog
from wing.config.document import (
    changed_paths,
    node_at_path,
    SparseDocument,
    mask_secrets,
    resolve_secrets,
    restart_required_paths,
    secret_states,
)
from wing.gateway.fleet import ssh_config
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


def test_ssh_discovery_keeps_literal_host_and_match_order(tmp_path):
    config = tmp_path / "config"
    config.write_text(
        "Host *\n User first\n"
        "Host DEV\n HostName %h.example\n"
        "Host other\n User hidden\n"
        "Match originalhost DEV\n User second\n"
        "Host dev\n User last\n"
    )
    options = [
        ("user", ["first"]),
        ("hostname", ["%h.example"]),
        ("user", ["second"]),
        ("user", ["last"]),
    ]
    revision = hashlib.sha256(repr(options).encode()).hexdigest()
    assert discover_hosts(config, FleetConfig()) == [
        HostSpec("DEV", "DEV.example", "first", 32523, ssh_revision=revision),
        HostSpec("dev", "dev.example", "first", 32523, ssh_revision=revision),
    ]


def test_ssh_discovery_keeps_conditional_include_order_and_ignores_cycles(tmp_path):
    config = tmp_path / "config"
    config.write_text(
        "Host chosen\n User parent-first\n Include active\n User parent-last\n"
        "Host unrelated\n Include skipped\n"
        'Match exec "false"\n Include dynamic\n'
        "Host skipped dynamic unrelated\n"
    )
    (tmp_path / "active").write_text(
        "User child-first\n Host ignored\n User hidden\n"
        "Match originalhost chosen\n Include config\n"
        "HostName %h.child\n User child-last\n"
    )
    (tmp_path / "skipped").write_text(
        "Host chosen skipped\n HostName skipped.example\n"
    )
    (tmp_path / "dynamic").write_text(
        "Host chosen dynamic\n HostName dynamic.example\n"
    )
    options = [
        ("user", ["parent-first"]),
        ("user", ["child-first"]),
        ("hostname", ["%h.child"]),
        ("user", ["child-last"]),
        ("user", ["parent-last"]),
        ("match", ["exec", "false"]),
        ("hostname", ["dynamic.example"]),
    ]
    revision = hashlib.sha256(repr(options).encode()).hexdigest()
    assert discover_hosts(config, FleetConfig()) == [
        HostSpec(
            "chosen", "chosen.child", "parent-first", 32523, ssh_revision=revision
        ),
    ]


def test_ssh_discovery_bounds_literal_host_evaluation(tmp_path, monkeypatch):
    config = tmp_path / "config"
    aliases = [f"dev{i:03d}" for i in range(100)]
    config.write_text(
        "".join(f"Host {alias}\n HostName %h.example\n" for alias in aliases)
        + "Host *\n User builder\n"
    )
    matches_host = ssh_config._matches_host
    read = ssh_config._read
    calls = 0
    visits = 0

    class CountingDirectives(list):
        def __iter__(self):
            nonlocal visits
            for directive in super().__iter__():
                visits += 1
                yield directive

        def __getitem__(self, index):
            nonlocal visits
            result = super().__getitem__(index)
            visits += len(result) if isinstance(index, slice) else 1
            return result

    def count_reads(*args, **kwargs):
        directives = read(*args, **kwargs)
        directives.all = CountingDirectives(directives.all)
        return directives

    def count_matches(*args, **kwargs):
        nonlocal calls
        calls += 1
        return matches_host(*args, **kwargs)

    monkeypatch.setattr(ssh_config, "_read", count_reads)
    monkeypatch.setattr(ssh_config, "_matches_host", count_matches)
    assert [
        (host.alias, host.hostname, host.user)
        for host in discover_hosts(config, FleetConfig())
    ] == [(alias, f"{alias}.example", "builder") for alias in aliases]
    assert calls <= 3 * len(aliases)
    # Count both alias collection and indexed evaluation.
    assert visits <= 7 * len(aliases)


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


def test_map_path_validation_and_sparse_diffs():
    catalog = build_catalog()
    for invalid in (
        r'fleet.hosts["dev\q"].port',
        'fleet["enabled"]',
        "providers[0].extra_body.some_key",
    ):
        assert node_at_path(catalog, invalid) is None
    old = SparseDocument(
        {"fleet": {"hosts": {"dev.one": {"port": 3200}, "dev": {"user": "alice"}}}}
    )
    new = SparseDocument(
        {
            "fleet": {
                "hosts": {"dev.one": {"port": 3201}, "new": {"hostname": "dev.test"}}
            }
        }
    )
    assert changed_paths(old, new, catalog) == [
        "fleet.hosts.dev.user",
        'fleet.hosts["dev.one"].port',
        "fleet.hosts.new.hostname",
    ]
    invalid_map = SparseDocument({"fleet": {"hosts": []}})
    assert changed_paths(old, invalid_map, catalog) == ["fleet.hosts"]
    assert changed_paths(invalid_map, invalid_map, catalog) == []


def test_nested_map_catalog_builds_its_value_template():
    class Nested(BaseModel):
        aliases: dict[str, dict[str, FleetHostConfig]] = S(
            doc="Grouped hosts",
            apply=ApplyScope.HOT,
            default_factory=dict,
        )

    [outer] = build_catalog(Nested).children
    inner = outer.element
    assert inner is not None and inner.kind == "map"
    assert inner.element is not None
    assert [field.key for field in inner.element.children] == [
        "hostname",
        "user",
        "port",
        "api_key",
    ]


def test_map_scalar_values_inherit_restart_scope():
    class Ports(BaseModel):
        ports: dict[str, int] = S(
            doc="Ports", apply=ApplyScope.RESTART, default_factory=dict
        )

    catalog = build_catalog(Ports)
    old = SparseDocument({"ports": {"dev": 8000}})
    new = SparseDocument({"ports": {"dev": 8001, "lab.one": 8002}})
    assert restart_required_paths(changed_paths(old, new, catalog), catalog) == [
        "ports.dev",
        'ports["lab.one"]',
    ]


def test_non_ascii_fleet_host_config_keys_use_literal_unicode_paths():
    config = FleetConfig(hosts={"开发机": FleetHostConfig(api_key="stored-key")})
    assert "开发机" in config.hosts
    document = SparseDocument(
        {"fleet": {"hosts": {"开发机": {"api_key": config.hosts["开发机"].api_key}}}}
    )
    path = 'fleet.hosts["开发机"].api_key'
    catalog = build_catalog()
    assert secret_states(document, catalog)[path].state == "set"
    assert changed_paths(SparseDocument({}), document, catalog) == [path]
    node = node_at_path(catalog, path)
    assert node is not None and node.secret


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


def test_ssh_discovery_ignores_unreadable_or_malformed_includes(
    tmp_path, monkeypatch, wing_warnings
):
    config = tmp_path / "config"
    (tmp_path / "as-directory").mkdir()
    monkeypatch.delenv("FLEET_MISSING_TEST_INCLUDE", raising=False)
    config.write_text(
        '# comment\nInclude "${FLEET_MISSING_TEST_INCLUDE}"\n'
        'Include as-directory\nInclude missing-file\nHost "unterminated\n'
        "Match final\n User late-user\n"
        "Host dev\n HostName dev.example\n User builder\n"
    )
    [dev] = discover_hosts(config, FleetConfig())
    assert (dev.alias, dev.hostname, dev.user) == ("dev", "dev.example", "builder")
    assert discover_hosts(tmp_path / "absent", FleetConfig()) == []
    assert any("as-directory" in message for message in wing_warnings)
    assert not any("missing-file" in message for message in wing_warnings)


@pytest.fixture
def fleet_probe(tmp_path, monkeypatch):
    path = tmp_path / "config"
    path.write_text("Host dev\n HostName dev.example\n")
    client = httpx.AsyncClient

    def run(handler, tunnel):
        async def open_tunnel(host, timeout):
            assert host.alias == "dev"
            return tunnel

        monkeypatch.setattr(
            supervisor_module.httpx,
            "AsyncClient",
            lambda **kwargs: client(transport=httpx.MockTransport(handler), **kwargs),
        )
        return FleetSupervisor(tunnel_factory=open_tunnel, ssh_config=path)

    return run


def _healthy_report():
    return httpx.Response(
        200,
        json={
            "service": "wing-gateway",
            "status": "ok",
            "version": "test",
            "commit": None,
            "uptime": 1,
        },
    )


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "valid_health, expected_error",
    [
        (False, "SSH forwarded port did not report Gateway health"),
        (True, "SSH tunnel disconnected"),
    ],
)
async def test_supervisor_rejects_wrong_service_or_tunnel_that_died_during_probe(
    fleet_probe, valid_health, expected_error
):
    exit_observed = asyncio.Event()

    class ObservedExit(FakeTunnel):
        async def wait(self):
            await super().wait()
            exit_observed.set()

    tunnel = ObservedExit(43123)

    async def report(request):
        if not valid_health:
            return httpx.Response(
                200, json={"service": "different-service", "status": "ok"}
            )
        tunnel.dead.set()
        await exit_observed.wait()
        return _healthy_report()

    fleet = fleet_probe(report, tunnel)
    await fleet.start(FleetConfig())
    try:
        async with asyncio.timeout(2):
            await tunnel.closed.wait()
        [host] = fleet.hosts()
        assert (host.status, host.error, host.health) == (
            "offline",
            expected_error,
            None,
        )
    finally:
        await fleet.stop()


@pytest.mark.asyncio
async def test_supervisor_reprobes_at_new_interval_and_joins_cleanup_on_shutdown(
    fleet_probe,
):
    closing = asyncio.Event()
    release = asyncio.Event()
    probed = asyncio.Event()

    class SlowClose(FakeTunnel):
        async def aclose(self):
            closing.set()
            await release.wait()
            await super().aclose()

    def report(request):
        probed.set()
        return _healthy_report()

    tunnel = SlowClose(43123)
    config = FleetConfig()
    fleet = fleet_probe(report, tunnel)
    await fleet.start(config)
    try:
        async with asyncio.timeout(2):
            await fleet.refresh(config)
            _, connection = fleet.target("dev")
            assert connection is not None
            probed.clear()
            await fleet.reconcile(
                config.model_copy(update={"probe_interval_seconds": 20})
            )
            await probed.wait()
            assert fleet.target("dev")[1] is connection
            fleet.lost("unregistered", connection)
            assert fleet.target("dev")[1] is connection
            fleet.lost("dev", connection)
            assert fleet.target("dev") == (True, None)
            await closing.wait()
            stopping = asyncio.create_task(fleet.stop())
            while fleet.target("dev")[0]:
                await asyncio.sleep(0)
            assert not stopping.done()
            release.set()
            await stopping
            assert tunnel.closed.is_set()
            assert connection.client.is_closed
    finally:
        release.set()
        await fleet.stop()


@pytest.mark.asyncio
async def test_supervisor_recovers_when_both_connection_closers_raise(
    fleet_probe, monkeypatch, wing_warnings
):
    class FaultyClose(FakeTunnel):
        async def aclose(self):
            await super().aclose()
            raise RuntimeError("SSH close failed")

    first = FaultyClose(43123)
    second = FakeTunnel(43124)
    tunnels = iter((first, second))
    fleet = fleet_probe(lambda request: _healthy_report(), first)

    async def open_tunnel(host, timeout):
        return next(tunnels)

    monkeypatch.setattr(fleet, "_open_tunnel", open_tunnel)
    monkeypatch.setattr(supervisor_module, "_INITIAL_BACKOFF", 0.02)
    config = FleetConfig()
    await fleet.start(config)
    try:
        async with asyncio.timeout(2):
            await fleet.refresh(config)
            _, original = fleet.target("dev")
            assert original is not None
            worker = fleet._hosts["dev"].worker
            close_client = original.client.aclose

            async def fail_close():
                await close_client()
                raise RuntimeError("HTTP close failed")

            monkeypatch.setattr(original.client, "aclose", fail_close)
            fleet.lost("dev", original)
            assert fleet.target("dev") == (True, None)
            await fleet.refresh(config)
            while fleet.target("dev")[1] is None:
                await asyncio.sleep(0.01)

        _, replacement = fleet.target("dev")
        assert replacement is not None and replacement.tunnel is second
        assert fleet._hosts["dev"].worker is worker
        assert original.client.is_closed and first.closed.is_set()
        assert any("SSH tunnel cleanup failed" in message for message in wing_warnings)
        assert any(
            "HTTP proxy client cleanup failed" in message for message in wing_warnings
        )
    finally:
        await fleet.stop()


@pytest.mark.asyncio
@pytest.mark.parametrize("defer_notification", [False, True])
async def test_supervisor_restarts_a_failed_worker_with_backoff(
    fleet_probe, monkeypatch, wing_warnings, defer_notification
):
    first = FakeTunnel(43123)
    second = FakeTunnel(43124)
    tunnels = iter((first, second))
    opened = []
    fail_next = False
    failed_at = 0.0
    notified = asyncio.Event()

    async def open_tunnel(host, timeout):
        opened.append(asyncio.get_running_loop().time())
        return next(tunnels)

    def report(request):
        nonlocal fail_next, failed_at
        if fail_next:
            fail_next = False
            failed_at = asyncio.get_running_loop().time()
            raise RuntimeError("unclassified health failure")
        return _healthy_report()

    fleet = fleet_probe(report, first)
    monkeypatch.setattr(fleet, "_open_tunnel", open_tunnel)
    monkeypatch.setattr(supervisor_module, "_INITIAL_BACKOFF", 0.06)
    config = FleetConfig()
    await fleet.start(config)
    try:
        async with asyncio.timeout(2):
            await fleet.refresh(config)
            worker = fleet._hosts["dev"].worker
            assert worker is not None
            if defer_notification:
                finish = fleet._worker_finished

                def hold_completion(host, task):
                    assert task is worker
                    notified.set()

                monkeypatch.setattr(fleet, "_worker_finished", hold_completion)
            fail_next = True
            await fleet.refresh(config)
            if defer_notification:
                await notified.wait()
                assert worker.done()
                monkeypatch.setattr(fleet, "_worker_finished", finish)
                await fleet.reconcile(config)
            while fleet.target("dev")[1] is None:
                await asyncio.sleep(0.005)

        _, replacement = fleet.target("dev")
        assert replacement is not None and replacement.tunnel is second
        assert fleet._hosts["dev"].worker is not worker
        assert worker.done() and isinstance(worker.exception(), RuntimeError)
        assert first.closed.is_set()
        assert opened[1] - failed_at >= 0.055
        assert any(
            "unclassified health failure" in message for message in wing_warnings
        )
    finally:
        await fleet.stop()


@pytest.mark.parametrize(
    ("interval", "expected"),
    [
        # 60 s 主机：前 6 次与今天逐字相同，之后由 30 × interval 封顶（30 min）
        (
            60,
            [
                1,
                2,
                4,
                8,
                16,
                32,
                64,
                128,
                256,
                512,
                1024,
                1800,
                1800,
                1800,
                1800,
                1800,
                1800,
            ],
        ),
        # interval < _MAX_BACKOFF：前 6 次被 interval 截住，之后由 30 × interval 决定
        (
            5,
            [1, 2, 4, 5, 5, 5, 64, 128, 150, 150, 150, 150, 150, 150, 150, 150, 150],
        ),
        # interval > _MAX_BACKOFF：前 6 次被 _MAX_BACKOFF 截住；30 × interval 再大也被
        # 绝对上限 _MAX_STREAK_BACKOFF 封住——恢复探测延迟不跟着探活间隔一起放大
        (
            300,
            [
                1,
                2,
                4,
                8,
                16,
                32,
                64,
                128,
                256,
                512,
                1024,
                1800,
                1800,
                1800,
                1800,
                1800,
                1800,
            ],
        ),
    ],
)
def test_backoff_delay_escalates_only_after_a_failure_streak(interval, expected):
    assert [
        supervisor_module._backoff_delay(failures, interval)
        for failures in range(len(expected))
    ] == expected


@pytest.mark.parametrize("interval", [0.1, 5, 60, 300, 3600])
def test_backoff_delay_never_shrinks_the_wait_and_caps_the_recovery_delay(interval):
    delays = [
        supervisor_module._backoff_delay(failures, interval) for failures in range(17)
    ]
    assert delays == sorted(delays)
    assert all(delay > 0 for delay in delays)
    assert delays[-1] <= supervisor_module._MAX_STREAK_BACKOFF


async def _settle(predicate: Callable[[], bool]) -> None:
    async with asyncio.timeout(10):
        while not predicate():
            await asyncio.sleep(0.005)


@pytest.mark.asyncio
async def test_supervisor_logs_a_failure_line_only_when_the_reason_changes(
    fleet_probe, monkeypatch, wing_debug_logs
):
    collapsed = "Host key verification failed. Connection closed by UNKNOWN port 65535"
    key_failure = (
        "Host key verification failed.\n  Connection closed by UNKNOWN port 65535\n"
    )
    reason: list[str | None] = [key_failure]

    async def open_tunnel(host, _timeout):
        if reason[0] is not None:
            raise OSError(reason[0])
        return FakeTunnel(host.port)

    fleet = fleet_probe(lambda request: _healthy_report(), FakeTunnel(43123))
    monkeypatch.setattr(fleet, "_open_tunnel", open_tunnel)
    monkeypatch.setattr(supervisor_module, "_INITIAL_BACKOFF", 0.01)
    config = FleetConfig()

    def lines() -> list[str]:
        return [m for m in wing_debug_logs if m.startswith("Fleet host dev: ")]

    await fleet.start(config)
    try:
        # 同一个原因连续失败三次：只有一行，且 ssh stderr 的换行折成空格
        await _settle(lambda: fleet._hosts["dev"].failures >= 3)
        assert lines() == [f"Fleet host dev: {collapsed}"]
        # 日志被去重，但公开的失败状态照常更新
        [host] = fleet.hosts()
        assert (host.status, host.error) == ("offline", collapsed)

        # 原因变了才写第二行
        reason[0] = "Connection refused"
        await _settle(lambda: fleet._hosts["dev"].failures >= 5)
        assert lines() == [
            f"Fleet host dev: {collapsed}",
            "Fleet host dev: Connection refused",
        ]

        # 通一次之后 reported 清零：同一个原因再出现仍然写一行
        reason[0] = None
        await _settle(lambda: fleet.target("dev")[1] is not None)
        connection = fleet.target("dev")[1]
        assert connection is not None
        reason[0] = key_failure
        fleet.lost("dev", connection)
        await _settle(lambda: fleet._hosts["dev"].failures >= 2)
        assert lines() == [
            f"Fleet host dev: {collapsed}",
            "Fleet host dev: Connection refused",
            "Fleet host dev: SSH tunnel disconnected",
            f"Fleet host dev: {collapsed}",
        ]
    finally:
        await fleet.stop()


@pytest.mark.asyncio
async def test_supervisor_refresh_probes_immediately_while_a_host_is_backed_off(
    fleet_probe, monkeypatch
):
    """长退避只约束自动重试：POST /api/fleet/refresh 仍然立刻重探。"""
    attempts = 0

    async def open_tunnel(host, _timeout):
        nonlocal attempts
        attempts += 1
        raise OSError("connection refused")

    fleet = fleet_probe(lambda request: _healthy_report(), FakeTunnel(43123))
    monkeypatch.setattr(fleet, "_open_tunnel", open_tunnel)
    # 退避倍数放大到 0.1 s 主机也等 64 s：自动重试窗口远长于下面的 1 s 断言，
    # 断言才不会和自动重试抢跑
    monkeypatch.setattr(supervisor_module, "_FAILURE_BACKOFF_MULTIPLE", 6000)
    config = FleetConfig(include=["dev"], probe_interval_seconds=0.1)
    await fleet.start(config)
    try:
        await _settle(lambda: fleet._hosts["dev"].failures >= 7)
        before = attempts
        started = asyncio.get_running_loop().time()
        await fleet.refresh(config)
        assert asyncio.get_running_loop().time() - started < 1.0
        assert attempts == before + 1
        [host] = fleet.hosts()
        assert (host.status, host.error) == ("offline", "connection refused")
    finally:
        await fleet.stop()


@pytest.mark.asyncio
async def test_supervisor_warns_once_when_a_host_becomes_long_unreachable(
    fleet_probe, monkeypatch, wing_debug_logs
):
    async def open_tunnel(host, _timeout):
        raise OSError("connection refused")

    fleet = fleet_probe(lambda request: _healthy_report(), FakeTunnel(43123))
    monkeypatch.setattr(fleet, "_open_tunnel", open_tunnel)
    monkeypatch.setattr(supervisor_module, "_INITIAL_BACKOFF", 0.01)
    await fleet.start(FleetConfig())
    try:
        # 连续失败 6 次把这个主机升级为「长期不可达」：只有那一次写 WARNING，
        # 之后同一原因仍然只有一行 DEBUG
        await _settle(lambda: fleet._hosts["dev"].failures >= 8)
        assert [m for m in wing_debug_logs if m.startswith("Fleet host dev: ")] == [
            "Fleet host dev: connection refused"
        ]
        assert [m for m in wing_debug_logs if not m.startswith("Fleet host dev: ")] == [
            "Fleet host dev still unreachable after 6 consecutive failures; "
            "backing off up to 1800s: connection refused"
        ]
    finally:
        await fleet.stop()
