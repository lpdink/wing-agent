"""网关实例锁：一份数据目录一个 gateway（core home 与 sessions 根各一把 flock）。

两半：

- :class:`TestInstanceLock` —— 锁本身的语义（写身份 / 第二个实例被拒并点名占位者 /
  放锁 / **锁跟着进程走**：子进程一死内核就放，没有 stale 判定）；
- :class:`TestGatewayServerStart` —— ``GatewayServer.start()`` 的接入（已被占用的
  数据目录上 ``sys.exit(EXIT_CODE_INSTANCE_LOCKED)`` 且不动 uvicorn；每条出口都放锁，
  含 ``SystemExit``）。
"""

from __future__ import annotations

import fcntl
import os
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

from wing.gateway.instance_lock import (
    EXIT_CODE_INSTANCE_LOCKED,
    LOCK_FILENAME,
    SESSIONS_LOCK_FILENAME,
    GatewayInstanceLock,
    InstanceLockedError,
    lock_paths,
)

pytestmark = pytest.mark.asyncio

#: 最小可用配置（让 ``GatewayServer`` 走正常模式而不是 setup mode）。
MINIMAL_YAML = """\
providers:
  - name: p
    base_url: http://127.0.0.1:1/v1
    api_key: k
    models: [{name: m}]
agents:
  - name: default
    model: m
"""

#: 占位者身份（``start()`` 写进锁文件的同一组键）。
HOLDER: dict[str, object] = {
    "pid": 4321,
    "host": "127.0.0.1",
    "port": 32523,
    "version": "0.8.1",
    "commit": "abc1234",
    "started_at": "2026-12-09T20:52:23+00:00",
}


def _spawn_lock_holder(meta: dict[str, object]) -> subprocess.Popen[str]:
    """子进程取锁并一直持有，直到它的 stdin 关闭（或进程被杀）。"""
    script = textwrap.dedent(
        f"""
        import sys
        from wing.gateway.instance_lock import GatewayInstanceLock

        GatewayInstanceLock().acquire({meta!r})
        print("locked", flush=True)
        sys.stdin.readline()
        """
    )
    proc = subprocess.Popen(
        [sys.executable, "-c", script],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )
    assert proc.stdout is not None
    assert proc.stdout.readline().strip() == "locked", proc.communicate()
    return proc


def _assert_lock_is_free() -> None:
    """锁已放开 = 换一个 fd 能立刻拿到（拿不到会抛 :class:`InstanceLockedError`）。"""
    probe = GatewayInstanceLock()
    probe.acquire({"pid": os.getpid(), "port": 0})
    probe.release()


# ── 锁本身 ────────────────────────────────────────────────────


class TestInstanceLock:
    async def test_acquire_writes_holder_identity(self):
        lock = GatewayInstanceLock()
        lock.acquire(HOLDER)
        try:
            assert lock.path == lock.paths[0]
            assert lock.path.name == LOCK_FILENAME
            assert lock.path.parent.name == "core"  # <WING_HOME>/core/gateway.lock
            assert lock.holder() == HOLDER
        finally:
            lock.release()

    async def test_second_instance_is_refused_and_names_the_holder(self):
        first = GatewayInstanceLock()
        first.acquire(HOLDER)
        try:
            second = GatewayInstanceLock()
            with pytest.raises(InstanceLockedError) as excinfo:
                second.acquire({"pid": os.getpid(), "port": 32524})

            message = str(excinfo.value)
            assert str(first.path.parent) in message  # 哪个数据目录
            assert "pid 4321" in message
            assert "127.0.0.1:32523" in message
            assert "0.8.1" in message
            assert "WING_HOME" in message
            assert excinfo.value.holder == HOLDER
            assert excinfo.value.path == first.path
            # 被拒的那次没抢到 fd、也没覆盖占位者写的身份
            assert second.holder() == HOLDER
            assert first.holder() == HOLDER
            second.release()  # 没拿到锁时幂等空转
        finally:
            first.release()

    async def test_acquire_twice_on_the_same_lock_is_refused(self):
        lock = GatewayInstanceLock()
        lock.acquire(HOLDER)
        try:
            with pytest.raises(RuntimeError):
                lock.acquire(HOLDER)
        finally:
            lock.release()

    async def test_failed_acquire_does_not_keep_the_lock(self):
        """写身份失败（meta 不可序列化）也不能把已经拿到的锁留在手上。"""
        lock = GatewayInstanceLock()
        with pytest.raises(TypeError):
            lock.acquire({"pid": os.getpid(), "bad": object()})

        _assert_lock_is_free()

    async def test_release_frees_the_lock_for_the_next_instance(self):
        first = GatewayInstanceLock()
        first.acquire(HOLDER)
        first.release()
        first.release()  # 幂等

        second = GatewayInstanceLock()
        second.acquire({"pid": 7, "port": 32524})
        try:
            assert second.holder() == {"pid": 7, "port": 32524}  # 覆盖了旧内容
        finally:
            second.release()

    async def test_lock_follows_the_process_not_the_file(self):
        """子进程持锁 → 拿不到；子进程一死（内核放锁）→ 立刻能拿到，没有 stale。"""
        holder = _spawn_lock_holder({"pid": 4321, "host": "127.0.0.1", "port": 32523})
        try:
            with pytest.raises(InstanceLockedError) as excinfo:
                GatewayInstanceLock().acquire({"pid": os.getpid(), "port": 32524})
            assert excinfo.value.holder == {
                "pid": 4321,
                "host": "127.0.0.1",
                "port": 32523,
            }
        finally:
            assert holder.stdin is not None
            holder.stdin.close()
            holder.wait(timeout=10)

        # 锁文件还在磁盘上（进程退出不清理它），但锁已经放开
        assert lock_paths()[0].exists()
        _assert_lock_is_free()

    async def test_empty_lock_file_is_reported_honestly(self):
        """占位者刚拿到锁还没写身份（或被清空）：照样拒绝，且文案不编造 pid/端口。"""
        path = lock_paths()[0]
        path.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        try:
            with pytest.raises(InstanceLockedError) as excinfo:
                GatewayInstanceLock().acquire({"pid": os.getpid(), "port": 32524})
            assert excinfo.value.holder is None
            assert "占位者未写入身份信息" in str(excinfo.value)
        finally:
            os.close(fd)

    async def test_garbage_lock_file_is_reported_honestly(self):
        path = lock_paths()[0]
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("not json at all", encoding="utf-8")
        assert GatewayInstanceLock().holder() is None

        _assert_lock_is_free()  # 内容坏了不影响上锁

    async def test_holder_is_none_when_there_is_no_lock_file(self, tmp_path: Path):
        assert GatewayInstanceLock(tmp_path / "nowhere").holder() is None

    async def test_default_layout_needs_only_the_core_lock(self, tmp_path: Path):
        """默认布局（sessions 就在 core home 里）：一把锁覆盖两片数据，不多写文件。"""
        assert lock_paths(tmp_path / "core", tmp_path / "core" / "sessions") == [
            tmp_path / "core" / LOCK_FILENAME
        ]

    async def test_shared_sessions_root_across_two_wing_homes_is_refused(
        self, tmp_path: Path
    ):
        """``WING_SESSIONS_PATH`` 把会话存储指到 WING_HOME 之外：那个根必须单独上锁。

        否则「两个 WING_HOME + 同一个 sessions 根」照样各起一个网关，把同一份
        ``history.jsonl`` 写成分叉——正是这把锁要消灭的形态。
        """
        sessions = tmp_path / "shared-sessions"
        first = GatewayInstanceLock(tmp_path / "home-a", sessions)
        first.acquire(HOLDER)
        try:
            second = GatewayInstanceLock(tmp_path / "home-b", sessions)
            with pytest.raises(InstanceLockedError) as excinfo:
                second.acquire({"pid": os.getpid(), "port": 32524})

            assert excinfo.value.path == sessions / SESSIONS_LOCK_FILENAME
            message = str(excinfo.value)
            assert str(sessions) in message
            assert "WING_SESSIONS_PATH" in message
            assert excinfo.value.holder == HOLDER  # 身份在拦人的那个文件里也读得到
        finally:
            first.release()

        # 占位者放手后，另一家（home-b）立刻能进
        handover = GatewayInstanceLock(tmp_path / "home-b", sessions)
        handover.acquire({"pid": os.getpid(), "port": 32524})
        handover.release()


# ── GatewayServer.start() 的接入 ──────────────────────────────


def _server(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    """tmp WING_HOME / sessions 根 + 真 ``GatewayServer``（最小配置 ⇒ 正常模式）。"""
    from wing.config import reset_config

    monkeypatch.setenv("WING_HOME", str(tmp_path))
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    reset_config()
    path = tmp_path / "core" / "config.yaml"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(MINIMAL_YAML, encoding="utf-8")
    from wing.gateway.server import GatewayServer

    return GatewayServer()


class TestGatewayServerStart:
    async def test_start_exits_locked_when_the_home_is_already_locked(
        self, tmp_path, monkeypatch, capsys
    ):
        server = _server(tmp_path, monkeypatch)
        holder = GatewayInstanceLock()
        holder.acquire(HOLDER)
        try:
            monkeypatch.setattr(
                "wing.gateway.server._check_port_available", lambda host, port: True
            )
            monkeypatch.setattr(
                "wing.gateway.server.uvicorn.run",
                lambda *a, **kw: pytest.fail(
                    "must not start uvicorn on an already locked WING_HOME"
                ),
            )

            with pytest.raises(SystemExit) as excinfo:
                server.start()

            assert excinfo.value.code == EXIT_CODE_INSTANCE_LOCKED
            out = capsys.readouterr().out
            assert "❌" in out
            assert str(holder.path.parent) in out
            assert "pid 4321" in out
            assert "127.0.0.1:32523" in out
            assert "WING_HOME" in out
        finally:
            holder.release()
        # 被拒的那个 start() 自己没留下锁：占位者一放手，下一个立刻能进
        _assert_lock_is_free()

    async def test_lock_is_checked_before_the_port(self, tmp_path, monkeypatch, capsys):
        """锁与端口同时被占时给的是「谁占着」，不是误导性的「端口已被占用」。"""
        server = _server(tmp_path, monkeypatch)
        holder = GatewayInstanceLock()
        holder.acquire(HOLDER)
        try:
            monkeypatch.setattr(
                "wing.gateway.server._check_port_available", lambda host, port: False
            )

            with pytest.raises(SystemExit) as excinfo:
                server.start()

            assert excinfo.value.code == EXIT_CODE_INSTANCE_LOCKED
            out = capsys.readouterr().out
            assert "pid 4321" in out
            assert "已被占用" not in out
        finally:
            holder.release()

    async def test_start_holds_the_lock_while_uvicorn_runs(self, tmp_path, monkeypatch):
        server = _server(tmp_path, monkeypatch)
        monkeypatch.setattr(
            "wing.gateway.server._check_port_available", lambda host, port: True
        )
        seen: list[dict[str, object] | None] = []

        def _run(app, **kwargs):
            # uvicorn 跑着的时候：锁在手上、身份已写好、别人进不来
            seen.append(GatewayInstanceLock().holder())
            with pytest.raises(InstanceLockedError):
                GatewayInstanceLock().acquire({"pid": 1})

        monkeypatch.setattr("wing.gateway.server.uvicorn.run", _run)

        server.start()

        assert len(seen) == 1 and seen[0] is not None
        assert seen[0]["pid"] == os.getpid()
        assert (seen[0]["host"], seen[0]["port"]) == (server.host, server.port)
        assert isinstance(seen[0]["version"], str) and seen[0]["version"]
        assert isinstance(seen[0]["started_at"], str) and seen[0]["started_at"]
        _assert_lock_is_free()  # uvicorn 返回 = 要退出了，锁必须已放开

    async def test_start_releases_the_lock_when_the_port_is_taken(
        self, tmp_path, monkeypatch, capsys
    ):
        server = _server(tmp_path, monkeypatch)
        monkeypatch.setattr(
            "wing.gateway.server._check_port_available", lambda host, port: False
        )

        with pytest.raises(SystemExit) as excinfo:
            server.start()

        assert excinfo.value.code == 1
        assert "已被占用" in capsys.readouterr().out
        # SystemExit 也不能漏掉放锁
        _assert_lock_is_free()
