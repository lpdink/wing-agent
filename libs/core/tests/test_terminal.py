"""Gateway terminal wire tests using a real interactive Unix shell."""

from __future__ import annotations

import inspect
import json
import os
import signal
import shlex
import sys
import subprocess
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
from wing.gateway.terminal.service import MAX_TERMINALS, TerminalService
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


@pytest.fixture
def terminal_server(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> Iterator[GatewayServer]:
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
    try:
        yield GatewayServer()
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
    client: TestClient, server: GatewayServer, *, idle_seconds: float
) -> list[str]:
    """在 app 的事件循环里跑一轮 ``TerminalService.reap()``（借 TestClient 的 portal）。"""
    portal = client.portal
    assert portal is not None  # 只有 ``with TestClient(...)`` 里才有事件循环
    service = cast(TerminalService, server._app.state.terminals)

    async def sweep() -> list[str]:
        return await service.reap(idle_seconds=idle_seconds)

    return portal.call(sweep)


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
        assert _reap(client, terminal_server, idle_seconds=3600) == [id]
        assert service.terminals == {} and service._closing == {}
        assert not _running(pid)
        assert client.get("/api/terminal/list").json() == {"terminals": []}
        assert (
            'wing_terminals_reaped_total{reason="exited"}'
            in client.get("/metrics").text
        )


def test_terminal_reap_respects_viewer_and_ttl(
    terminal_server: GatewayServer,
) -> None:
    service = cast(TerminalService, terminal_server._app.state.terminals)
    with TestClient(terminal_server._app) as client:
        watched = _create(client)
        unwatched = _create(client)
        # 两个都刚建出来（空闲计时从建起算），大 TTL 一轮一个都不动。
        assert _reap(client, terminal_server, idle_seconds=1e9) == []
        with client.websocket_connect(_attach(watched["id"])) as ws:
            _replay(ws, watched["id"])
            assert service.terminals[watched["id"]].has_viewer is True
            # 挂着 viewer 的即使 TTL 为 0 也不回收（正被人用）。
            assert _reap(client, terminal_server, idle_seconds=0) == [unwatched["id"]]
            assert watched["id"] in service.terminals
        # detach 之后空闲计时重新开始：大 TTL 不动它，0 TTL 才回收。
        assert service.terminals[watched["id"]].has_viewer is False
        assert _reap(client, terminal_server, idle_seconds=1e9) == []
        assert _reap(client, terminal_server, idle_seconds=0) == [watched["id"]]
        assert service.terminals == {} and service._closing == {}
        # reason 的取值域就这两个（exited / idle），由 reap() 的受害者循环唯一产生。
        assert (
            'wing_terminals_reaped_total{reason="idle"}' in client.get("/metrics").text
        )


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


def test_terminal_reap_job_fires_on_registered_callback(
    terminal_server: GatewayServer,
) -> None:
    """``_enter_operational`` ⑤ 注册的 ``terminal-reap`` → 真的收掉没人看的终端。

    注册发生在 ``create_app(self, terminals)`` **之前**，所以依赖是**装 job 时显式
    交进来的**那个终端服务实例（``GatewayServer`` 建好，路由读的
    ``app.state.terminals`` 是同一个）——这里把「装上就能跑」这条契约钉死。
    """
    with TestClient(terminal_server._app) as client:
        terminal = _create(client)
        with client.websocket_connect(_attach(terminal["id"])) as ws:
            _replay(ws, terminal["id"])
            _command(ws, "exit 0")
            assert _exit_status(ws)["code"] == 0
        portal = client.portal
        assert portal is not None
        job = terminal_server._background._jobs["terminal-reap"]

        async def fire() -> None:
            result = job.callback()
            assert inspect.isawaitable(result)
            await result

        portal.call(fire)
        assert terminal_server._app.state.terminals.terminals == {}
        assert client.get("/api/terminal/list").json() == {"terminals": []}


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
