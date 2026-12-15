"""Gateway terminal wire tests using a real interactive Unix shell."""

from __future__ import annotations

import asyncio
import json
import os
import signal
import shlex
import sys
import subprocess
import time
from collections.abc import Iterator
from pathlib import Path
from typing import cast

import pytest
from fastapi import WebSocketDisconnect
from fastapi.testclient import TestClient
from starlette.testclient import WebSocketTestSession

from wing.common.logger import log
from wing.config import ApiKeyEntry, AuthConfig, get_config, reset_config
from wing.gateway.server import GatewayServer
from wing.gateway.terminal.history import RESET, TRUNCATED, TerminalHistory
from wing.gateway.terminal.pty import Pty
from wing.gateway.terminal.service import (
    MAX_TERMINALS,
    TERMINAL_IDLE_TTL_SECONDS,
    Terminal,
    TerminalService,
)
from wing.store import SessionMetadata
from wing.store.file import FileSessionStore

pytestmark = pytest.mark.timeout(20)

CONFIG = """\
providers:
  - name: fixture
    base_url: http://127.0.0.1:1/v1
    api_key: fixture
    models: [{name: fixture}]
agents:
  - name: default
    model: fixture
"""


def _gateway(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> GatewayServer:
    """测试用网关：临时 ``WING_HOME`` + 固定配置 + ``SHELL=/bin/sh``（真 PTY 用）。"""
    monkeypatch.setenv("WING_HOME", str(tmp_path))
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("SHELL", "/bin/sh")
    monkeypatch.setenv("WING_SESSION_ID", "inherited-parent")
    monkeypatch.delenv("LANG", raising=False)
    monkeypatch.delenv("LC_ALL", raising=False)
    config = tmp_path / "core" / "config.yaml"
    config.parent.mkdir()
    config.write_text(CONFIG, encoding="utf-8")
    reset_config()
    return GatewayServer()


@pytest.fixture
def terminal_server(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> Iterator[GatewayServer]:
    try:
        yield _gateway(tmp_path, monkeypatch)
    finally:
        reset_config()


@pytest.fixture
def terminals(terminal_server: GatewayServer) -> Iterator[TestClient]:
    with TestClient(terminal_server._app) as client:
        yield client


def _create(client: TestClient, **options) -> dict:
    response = client.post(
        "/api/terminal/create", json={"cols": 80, "rows": 24, **options}
    )
    assert response.status_code == 200, response.text
    return response.json()["terminal"]


def _attach(id: str, cols: int = 80, rows: int = 24) -> str:
    return f"/ws/term?id={id}&cols={cols}&rows={rows}"


def _replay(
    ws: WebSocketTestSession, id: str, *, cols: int = 80, rows: int = 24
) -> bytes:
    attached = ws.receive_json()
    assert attached["type"] == "attached"
    assert (attached["id"], attached["cols"], attached["rows"]) == (id, cols, rows)
    assert attached["replayed"] is False
    replay = ws.receive_bytes()
    assert replay.startswith(RESET)
    return replay


def _until(ws: WebSocketTestSession, expected: bytes) -> bytes:
    output = bytearray()
    while expected not in output:
        output.extend(ws.receive_bytes())
    return bytes(output)


def _exit_status(ws: WebSocketTestSession) -> dict:
    """Skip output frames: a dying shell may still flush bytes before the exit."""
    while True:
        message = ws.receive()
        if "text" in message:
            return json.loads(message["text"])


def _closed(ws: WebSocketTestSession) -> tuple[int, str]:
    while True:
        message = ws.receive()
        if message["type"] == "websocket.close":
            return message["code"], message.get("reason", "")


def _command(ws: WebSocketTestSession, command: str) -> None:
    ws.send_bytes(command.encode() + b"\r")


def test_terminal_bytes_exit_and_workspace(
    terminals: TestClient, tmp_path: Path
) -> None:
    workspace = tmp_path / "project"
    workspace.mkdir()
    session = terminals.post("/api/session/create", json={"workspace": str(workspace)})
    assert session.status_code == 200, session.text
    sid = session.json()["session_id"]
    terminal = _create(terminals, session_id=sid)
    assert terminal["cwd"] == str(workspace)
    assert terminal["shell"] == "/bin/sh"
    id = terminal["id"]
    with terminals.websocket_connect(_attach(id)) as ws:
        _replay(ws, id)
        _command(
            ws,
            'printf "\\n%s\\n" "$PWD|$TERM|$COLORTERM|$LANG|$LC_ALL|$WING_SESSION_ID"',
        )
        _until(
            ws,
            f"\r\n{workspace.resolve()}|xterm-256color|truecolor|en_US.UTF-8|en_US.UTF-8|{sid}\r\n".encode(),
        )
        _command(ws, "printf '\\101\\000\\377\\102\\012'; exit 7")
        _until(ws, b"A\x00\xffB\r\n")
        assert _exit_status(ws) == {"type": "exit", "code": 7, "signal": None}
    (saved,) = terminals.get("/api/terminal/list").json()["terminals"]
    assert not saved["alive"] and saved["exit"] == {"code": 7, "signal": None}
    with terminals.websocket_connect(_attach(id)) as ws:
        assert b"A\x00\xffB\r\n" in _replay(ws, id)
        assert _exit_status(ws)["code"] == 7

    other = _create(terminals, cwd=str(tmp_path))
    with terminals.websocket_connect(_attach(other["id"])) as ws:
        _replay(ws, other["id"])
        _command(ws, 'printf "parent=%s\\n" "${WING_SESSION_ID-unset}"')
        _until(ws, b"parent=unset\r\n")


def test_terminal_large_paste_preserves_every_byte(
    terminals: TestClient, tmp_path: Path
) -> None:
    id = _create(terminals)["id"]
    frames = [bytes(range(256)) * 768, bytes(reversed(range(256))) * 512]
    payload = b"".join(frames)
    captured = tmp_path / "paste.bin"
    reader = (
        "import os, sys, time, tty; tty.setraw(0); os.write(1, b'\\x00PASTE-READY\\n'); "
        f"time.sleep(0.2); data = sys.stdin.buffer.read({len(payload)}); "
        f"open({str(captured)!r}, 'wb').write(data)"
    )
    with terminals.websocket_connect(_attach(id)) as ws:
        _replay(ws, id)
        _command(ws, f"exec {shlex.quote(sys.executable)} -c {shlex.quote(reader)}")
        _until(ws, b"\x00PASTE-READY\n")
        for frame in frames:
            ws.send_bytes(frame)
        assert _exit_status(ws) == {"type": "exit", "code": 0, "signal": None}
    assert captured.read_bytes() == payload


def test_terminal_rejects_unresolved_parent_and_reads_cold_workspace(
    terminals: TestClient, tmp_path: Path
) -> None:
    store = FileSessionStore(tmp_path / "sessions")
    for sid in ("cold", "archived"):
        store.save_metadata(
            sid, SessionMetadata(workspace=str(tmp_path), tags=["terminal-test"])
        )
    archived = terminals.post("/api/session/archive", json={"session_id": "archived"})
    assert archived.status_code == 200 and archived.json()["changed"]

    for sid, error in (("missing", "not_found"), ("archived", "session_archived")):
        for override in ({}, {"cwd": str(tmp_path)}):
            response = terminals.post(
                "/api/terminal/create",
                json={"cols": 80, "rows": 24, "session_id": sid, **override},
            )
            assert response.status_code == 404 and response.json()["error"] == error
    assert terminals.get("/api/terminal/list").json() == {"terminals": []}

    override = tmp_path / "override"
    override.mkdir()
    assert _create(terminals, session_id="cold")["cwd"] == str(tmp_path)
    assert _create(terminals, session_id="cold", cwd=str(override))["cwd"] == str(
        override
    )
    assert (
        terminals.get("/api/session/info", params={"session_id": "cold"}).status_code
        == 404
    )


def test_terminal_resize_and_replay_redraw(terminals: TestClient) -> None:
    id = _create(terminals)["id"]
    with terminals.websocket_connect(_attach(id, 96, 31)) as ws:
        _replay(ws, id, cols=96, rows=31)
        _command(ws, "stty size")
        _until(ws, b"31 96\r\n")
        ws.send_json({"type": "resize", "cols": 101, "rows": 37})
        _command(ws, "stty size")
        _until(ws, b"37 101\r\n")
        _command(ws, "trap 'echo redraw-ok' WINCH; printf '\\nREADY\\n'")
        _until(ws, b"\r\nREADY\r\n")
    with terminals.websocket_connect(_attach(id, 101, 37)) as ws:
        _replay(ws, id, cols=101, rows=37)
        _command(ws, "printf 'tail-marker\\n'")
        assert b"redraw-ok\r\n" in _until(ws, b"tail-marker\r\n")
    saved = terminals.get("/api/terminal/list").json()["terminals"][0]
    assert (saved["cols"], saved["rows"]) == (101, 37)


def test_terminal_replay_and_supersede(terminals: TestClient) -> None:
    id = _create(terminals)["id"]
    with terminals.websocket_connect(_attach(id)) as first:
        _replay(first, id)
        _command(first, "printf '\\n%s-%s\\n' output before")
        _until(first, b"output-before\r\n")
        with terminals.websocket_connect(_attach(id)) as second:
            assert b"output-before\r\n" in _replay(second, id)
            assert _closed(first) == (4009, "superseded")
            _command(second, "printf '\\n%s-%s\\n' live after")
            _until(second, b"live-after\r\n")
    with terminals.websocket_connect(_attach(id)) as third:
        assert b"live-after\r\n" in _replay(third, id)


def test_terminal_validation_and_capacity(
    terminals: TestClient, tmp_path: Path
) -> None:
    assert terminals.post("/api/terminal/create").status_code == 400
    for body in (
        {},
        {"cols": 501, "rows": 24},
        {"cols": True, "rows": 24},
        {"cols": 80, "rows": 0},
    ):
        assert terminals.post("/api/terminal/create", json=body).status_code == 400
    bad_cwd = {"cols": 80, "rows": 24, "cwd": str(tmp_path / "missing")}
    for options in (
        bad_cwd,
        {"cwd": ""},
        {"shell": str(tmp_path / "missing-shell")},
        {"session_id": "../invalid"},
    ):
        body = {"cols": 80, "rows": 24, **options}
        assert terminals.post("/api/terminal/create", json=body).status_code == 400
    assert (
        terminals.post("/api/terminal/close", json={"id": "../../x"}).status_code == 400
    )
    created = [_create(terminals) for _ in range(8)]
    assert len({terminal["id"] for terminal in created}) == 8
    assert (
        terminals.post(
            "/api/terminal/create", json={"cols": 80, "rows": 24}
        ).status_code
        == 409
    )
    for url, code in (
        (_attach("t-00000000"), 4004),
        (_attach("../x"), 4004),
        (_attach(created[0]["id"], 0), 4008),
        (f"/ws/term?id={created[0]['id']}", 4008),
    ):
        with (
            terminals.websocket_connect(url) as ws,
            pytest.raises(WebSocketDisconnect) as closed,
        ):
            ws.receive_json()
        assert closed.value.code == code
    with terminals.websocket_connect(_attach(created[0]["id"])) as ws:
        _replay(ws, created[0]["id"])
        ws.send_text(json.dumps({"type": "resize", "rows": 12, "cols": "99"}))
        assert _closed(ws)[0] == 4008


def _running(pid: int) -> bool:
    result = subprocess.run(
        ["/bin/ps", "-p", str(pid), "-o", "stat="],
        capture_output=True,
        text=True,
        check=False,
    )
    return any(not state.startswith("Z") for state in result.stdout.split())


def test_terminal_close_kills_jobs_and_is_idempotent(terminals: TestClient) -> None:
    terminal = _create(terminals)
    id, pid = terminal["id"], terminal["pid"]
    with terminals.websocket_connect(_attach(id)) as ws:
        _replay(ws, id)
        _command(
            ws,
            "sh -c 'trap \"\" HUP TERM; echo stubborn-ready; exec sleep 30' & child=$!",
        )
        _until(ws, b"stubborn-ready\r\n")
        _command(ws, 'printf "\\nchild:%s:end\\n" "$child"')
        child = int(_until(ws, b":end\r\n").rsplit(b"child:", 1)[1].split(b":")[0])
        assert os.getpgid(child) != pid  # job control put sleep in its own group
        assert _running(child)
        assert terminals.post("/api/terminal/close", json={"id": id}).json() == {
            "ok": True,
            "closed": True,
        }
    assert not _running(pid) and not _running(child)
    assert terminals.get("/api/terminal/list").json() == {"terminals": []}
    assert terminals.post("/api/terminal/close", json={"id": id}).json() == {
        "ok": True,
        "closed": False,
    }


def _reap(
    client: TestClient,
    server: GatewayServer,
    *,
    idle_seconds: float,
    now: float | None = None,
) -> list[str]:
    """在 app 的事件循环里跑一轮 ``TerminalService.reap()``（借 TestClient 的 portal）。"""
    portal = client.portal
    assert portal is not None  # 只有 ``with TestClient(...)`` 里才有事件循环
    service = cast(TerminalService, server._app.state.terminals)

    async def sweep() -> list[str]:
        return await service.reap(idle_seconds=idle_seconds, now=now)

    return portal.call(sweep)


def _reaped(client: TestClient, reason: str) -> float:
    """``/metrics`` 上 ``wing_terminals_reaped_total{reason}`` 的当前值。"""
    selector = f'wing_terminals_reaped_total{{reason="{reason}"}}'
    for line in client.get("/metrics").text.splitlines():
        if line.startswith(selector + " "):
            return float(line.rsplit(" ", 1)[1])
    return 0.0


def test_terminal_reap_closes_exited_shell_without_viewer(
    terminal_server: GatewayServer,
) -> None:
    """自己退出的 shell 仍占着槽位：reap 把它关掉、槽位还回来。"""
    service = cast(TerminalService, terminal_server._app.state.terminals)
    with TestClient(terminal_server._app) as client:
        terminal = _create(client)
        id, pid = terminal["id"], terminal["pid"]
        with client.websocket_connect(_attach(id)) as ws:
            _replay(ws, id)
            _command(ws, "exit 0")
            assert _exit_status(ws)["code"] == 0
        assert service.terminals[id].alive is False
        exited_before, idle_before = _reaped(client, "exited"), _reaped(client, "idle")
        assert _reap(client, terminal_server, idle_seconds=3600) == [id]
        assert service.terminals == {} and service._closing == {}
        assert not _running(pid)
        assert client.get("/api/terminal/list").json() == {"terminals": []}
        # 原因由「shell 已退出」判定：exited 加一，idle 一条不加。
        assert _reaped(client, "exited") - exited_before == 1
        assert _reaped(client, "idle") - idle_before == 0


def test_terminal_reap_respects_viewer_and_ttl(
    terminal_server: GatewayServer,
) -> None:
    service = cast(TerminalService, terminal_server._app.state.terminals)
    with TestClient(terminal_server._app) as client:
        watched = _create(client)
        unwatched = _create(client)
        # 两个都刚建出来（空闲计时从建起算）：真实墙钟 + 30 min TTL 一个都不动。
        assert (
            _reap(client, terminal_server, idle_seconds=TERMINAL_IDLE_TTL_SECONDS) == []
        )
        # 把 now 推过 TTL（可注入的 now 就是干这个的，不必等墙钟）。
        stale = time.monotonic() + TERMINAL_IDLE_TTL_SECONDS + 1
        idle_before = _reaped(client, "idle")
        with client.websocket_connect(_attach(watched["id"])) as ws:
            _replay(ws, watched["id"])
            attached = service.terminals[watched["id"]]
            assert attached.has_viewer is True
            # 有 viewer 时没有「空闲了多久」这回事。
            assert attached.idle_for(stale) is None
            # 无人看的那个被回收；挂着 viewer 的即使过了 TTL 也不动（正被人用）。
            assert _reap(
                client,
                terminal_server,
                idle_seconds=TERMINAL_IDLE_TTL_SECONDS,
                now=stale,
            ) == [unwatched["id"]]
            assert watched["id"] in service.terminals
        # 两轮 idle 回收各打一次点（不是「这条序列存在」就算数）。
        assert _reaped(client, "idle") - idle_before == 1
        # detach 之后空闲计时重新开始：同一个 stale 时刻才轮得到它。
        detached = service.terminals[watched["id"]]
        assert detached.has_viewer is False
        assert detached.idle_for(stale) is not None
        assert _reap(
            client, terminal_server, idle_seconds=TERMINAL_IDLE_TTL_SECONDS, now=stale
        ) == [watched["id"]]
        assert service.terminals == {} and service._closing == {}
        assert _reaped(client, "idle") - idle_before == 2


def test_terminal_reap_skips_a_terminal_that_gained_a_viewer(
    terminal_server: GatewayServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    """受害者快照到真正关闭之间有 await 窗口：中途挂上 viewer 的不能连人带 shell 收掉。"""
    service = cast(TerminalService, terminal_server._app.state.terminals)
    original = TerminalService.close

    async def slow_close(self: TerminalService, id: str) -> bool:
        await asyncio.sleep(0.5)  # 让 attach 有机会插进这一轮 sweep
        return await original(self, id)

    with TestClient(terminal_server._app) as client:
        first, second = _create(client), _create(client)
        # 只拖慢第一个受害者：第二个在快照里是「无人看」，但 sweep 走到它之前
        # 已经有 viewer 挂上去了。
        monkeypatch.setattr(
            TerminalService,
            "close",
            lambda self, id: (
                slow_close(self, id) if id == first["id"] else original(self, id)
            ),
        )
        portal = client.portal
        assert portal is not None
        stale = time.monotonic() + TERMINAL_IDLE_TTL_SECONDS + 1

        async def sweep() -> list[str]:
            return await service.reap(idle_seconds=TERMINAL_IDLE_TTL_SECONDS, now=stale)

        pending = portal.start_task_soon(sweep)
        with client.websocket_connect(_attach(second["id"])) as ws:
            _replay(ws, second["id"])
            assert pending.result(timeout=10) == [first["id"]]
            assert list(service.terminals) == [second["id"]]
            assert service.terminals[second["id"]].has_viewer is True
            _command(ws, "printf '\\nstill-here\\n'")
            assert b"still-here\r\n" in _until(ws, b"still-here\r\n")


def test_terminal_reap_survives_a_failing_close(
    terminal_server: GatewayServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    """一个受害者关不掉不能吞掉整轮，也不能把异常带进 create() 撞上限的那个请求。"""
    service = cast(TerminalService, terminal_server._app.state.terminals)
    original_stop = Terminal.stop

    with TestClient(terminal_server._app) as client:
        first, second = _create(client), _create(client)
        broken = first["id"]

        async def broken_stop(self: Terminal, *, shutdown: bool) -> None:
            if self.id == broken:
                raise RuntimeError("close failed")
            await original_stop(self, shutdown=shutdown)

        monkeypatch.setattr(Terminal, "stop", broken_stop)
        stale = time.monotonic() + TERMINAL_IDLE_TTL_SECONDS + 1
        # 第一个受害者关失败，第二个照收；异常不外溢（create() 那条路才不会 500）。
        assert _reap(
            client, terminal_server, idle_seconds=TERMINAL_IDLE_TTL_SECONDS, now=stale
        ) == [second["id"]]
        assert broken not in service.terminals
        assert service._closing == {}


def test_terminal_create_reaps_before_the_cap(
    terminal_server: GatewayServer,
) -> None:
    """槽位占满时 create 先回收已退出的 shell 再建——不再直接 409。"""
    with TestClient(terminal_server._app) as client:
        created = [_create(client) for _ in range(MAX_TERMINALS)]
        exited = created[0]["id"]
        with client.websocket_connect(_attach(exited)) as ws:
            _replay(ws, exited)
            _command(ws, "exit 0")
            assert _exit_status(ws)["code"] == 0
        listed = client.get("/api/terminal/list").json()["terminals"]
        assert len(listed) == MAX_TERMINALS
        assert len([t for t in listed if not t["alive"]]) == 1

        replacement = _create(client)
        assert _running(replacement["pid"])
        survivors = client.get("/api/terminal/list").json()["terminals"]
        assert {t["id"] for t in survivors} == {
            t["id"] for t in created if t["id"] != exited
        } | {replacement["id"]}


def test_terminal_reap_job_fires_on_its_own_interval(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """周期路径本身：调度循环按 interval 到期 → 回调 → 协程被 await → 真的回收。

    间隔压到 50 ms（默认 60 s）才在一个用例里看得见它自己开火；注册走的是
    ``wing.background.build_background_jobs``（组合根在 ``_enter_operational`` ⑤
    装配，正常启动路径上早于 ``create_app``）——装 job 时终端服务已经就绪，所以
    这条用例同时钉住「不靠惰性取 ``self._app.state.terminals`` 也能开火」。
    """
    monkeypatch.setattr(
        "wing.background.terminal_reap.TERMINAL_REAP_INTERVAL_SECONDS", 0.05
    )
    server = _gateway(tmp_path, monkeypatch)
    try:
        with TestClient(server._app) as client:
            assert "terminal-reap" in server._background.jobs
            terminal = _create(client)
            with client.websocket_connect(_attach(terminal["id"])) as ws:
                _replay(ws, terminal["id"])
                _command(ws, "exit 0")
                assert _exit_status(ws)["code"] == 0
            # 没人再调 reap()：槽位由周期 job 自己还回来。
            deadline = time.monotonic() + 5
            while True:
                listed = client.get("/api/terminal/list").json()["terminals"]
                if not listed:
                    break
                assert time.monotonic() < deadline, f"reap job never fired: {listed}"
                time.sleep(0.05)
    finally:
        reset_config()


def test_terminal_shutdown_signals_process_group(
    terminal_server: GatewayServer,
) -> None:
    with TestClient(terminal_server._app) as client:
        terminal = _create(client)
        with client.websocket_connect(_attach(terminal["id"])) as ws:
            _replay(ws, terminal["id"])
            _command(ws, "trap '' HUP TERM; printf '\\nREADY\\n'")
            _until(ws, b"\r\nREADY\r\n")
        assert _running(terminal["pid"])
    with pytest.raises(ProcessLookupError):
        os.killpg(terminal["pid"], signal.SIGCONT)
    service = terminal_server._app.state.terminals
    assert service.terminals == {}
    assert service._closing == {}


def test_terminal_auth_and_origin(terminal_server: GatewayServer) -> None:
    get_config().gateway.auth = AuthConfig(
        enabled=True,
        keys=[
            ApiKeyEntry(key="terminal-admin", role="admin"),
            ApiKeyEntry(key="terminal-tool", role="tool_runtime"),
        ],
    )
    with TestClient(terminal_server._app) as client:
        assert client.get("/api/terminal/list").status_code == 401
        assert (
            client.get(
                "/api/terminal/list", headers={"X-API-Key": "terminal-tool"}
            ).status_code
            == 403
        )
        client.headers["Authorization"] = "Bearer terminal-admin"
        id = _create(client)["id"]
        del client.headers["Authorization"]
        for suffix in ("", "&api_key=terminal-tool"):
            with (
                pytest.raises(WebSocketDisconnect) as closed,
                client.websocket_connect(_attach(id) + suffix),
            ):
                pytest.fail("HTTP auth parity requires rejecting this viewer")
            assert closed.value.code == 4001
        url = _attach(id) + "&api_key=terminal-admin"
        for origin in (
            "https://evil.example",
            "http://localhost.evil.example:5199",
            "null",
            "https://testserver:444",
            "http://[invalid",
        ):
            with (
                pytest.raises(WebSocketDisconnect) as closed,
                client.websocket_connect(url, headers={"Origin": origin}),
            ):
                pytest.fail("Origin must be rejected before accept")
            assert closed.value.code == 4003
        for origin in (
            "http://localhost:5199",
            "http://127.0.0.1:5199",
            "https://testserver",
        ):
            with client.websocket_connect(url, headers={"Origin": origin}) as ws:
                _replay(ws, id)


def test_terminal_origin_same_host_any_scheme(terminals: TestClient) -> None:
    """反代部署：页面与网关同 host:port 时放行（LAN / VPN 的明文入口）。

    Caddy 在 8080 上把静态 UI、`/api/*` 和 `/ws/term` 同源反代到网关，页面
    Origin 因此是 `http://<lan-ip>:8080`——不是 loopback、也不是 https。
    """
    terminal = _create(terminals)
    url = _attach(terminal["id"])
    host = {"host": "192.168.0.110:8080"}
    with terminals.websocket_connect(
        url, headers={"Origin": "http://192.168.0.110:8080", **host}
    ) as ws:
        _replay(ws, terminal["id"])
    for origin in ("http://192.168.0.111:8080", "http://192.168.0.110:8081"):
        with (
            pytest.raises(WebSocketDisconnect) as closed,
            terminals.websocket_connect(url, headers={"Origin": origin, **host}),
        ):
            pytest.fail("Origin must be rejected before accept")
        assert closed.value.code == 4003


def test_terminal_history_bounds_marker_and_utf8() -> None:
    history = TerminalHistory(max_bytes=11, max_lines=3)
    history.append(b"alpha\r\nbeta\r\ngamma\r\n")
    assert history.replay() == RESET + TRUNCATED + b"gamma\r\n"
    history = TerminalHistory(max_bytes=1024, max_lines=2)
    history.append(b"one\ntwo\nthree")
    assert history.replay() == RESET + TRUNCATED + b"two\nthree"
    history = TerminalHistory(max_bytes=6)
    history.append("你你好啊".encode())
    history.append(b"!")
    assert history.replay() == RESET + TRUNCATED + "啊!".encode()
    history = TerminalHistory(max_bytes=1)
    history.append(b"\xe4\xbd")
    history.append(b"\xa0")
    assert history.replay() == RESET + TRUNCATED

    history = TerminalHistory(max_bytes=12, max_lines=0)
    for chunk in (b"one\n", b"two", b"\n", b"thr", b"ee", b""):
        history.append(chunk)
    assert history.replay() == RESET + TRUNCATED + b"three"

    history = TerminalHistory(max_bytes=9)
    for chunk in (b"abc\n", b"def\n", b"ghi", b"j", b"klmnopq"):
        history.append(chunk)
    assert history.replay() == RESET + TRUNCATED + b"ijklmnopq"


def test_terminal_history_coalesces_small_chunks_within_byte_limit() -> None:
    history = TerminalHistory(max_bytes=32_768)
    data = b"\rprogress: 0000%"
    for _ in range(4_097):
        history.append(data)

    assert len(history._chunks) <= 9
    assert history.replay() == RESET + TRUNCATED + data * 2_048


def test_terminal_history_merges_into_cropped_tail_and_preserves_replay() -> None:
    history = TerminalHistory(max_bytes=5)
    history.append(b"abcdef")
    replay = history.replay()
    assert replay == RESET + TRUNCATED + b"bcdef"

    history.append(b"gh")
    assert len(history._chunks) == 1
    assert history.replay() == RESET + TRUNCATED + b"defgh"
    assert replay == RESET + TRUNCATED + b"bcdef"


def test_terminal_history_trims_utf8_and_crlf_across_blocks() -> None:
    history = TerminalHistory(max_bytes=8_195)
    for chunk in (b"x" * 8_191, b"\xe4", b"\xbd\xa0"):
        history.append(chunk)
    assert len(history._chunks) == 2
    assert history.replay() == RESET + b"x" * 8_191 + "你".encode()

    large = b"!" * 8_193
    history.append(large)
    assert history._chunks[0] is large
    assert history.replay() == RESET + TRUNCATED + large

    history.append(b"?" * 8_191)
    history.append(b"\r")
    assert len(history._chunks[-1]) == 8_192
    history.append(b"\nnext\n")
    assert history.replay() == RESET + TRUNCATED + b"next\n"


def test_terminal_output_failure_is_logged(
    terminals: TestClient,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    async def fail_read(_pty: Pty) -> bytes:
        raise RuntimeError("output failed")

    monkeypatch.setattr(Pty, "read", fail_read)
    log.addHandler(caplog.handler)
    try:
        terminal = _create(terminals)
        assert terminals.post(
            "/api/terminal/close", json={"id": terminal["id"]}
        ).is_success
    finally:
        log.removeHandler(caplog.handler)
    assert f"terminal {terminal['id']} output pump failed" in caplog.text
    assert "RuntimeError: output failed" in caplog.text
