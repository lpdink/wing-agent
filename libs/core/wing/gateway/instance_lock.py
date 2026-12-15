# wing/gateway/instance_lock.py — 一份数据目录一个网关（进程级实例锁）

"""网关实例锁：对数据目录取 ``flock(LOCK_EX|LOCK_NB)``。

**为什么需要它**：端口探针（``server._check_port_available``）管的是「同一个
``host:port`` 上还有没有监听」，不是「同一份数据还有没有 writer」。uvicorn
优雅关闭的第一件事就是关监听套接字，然后才等回合收尾——端口一自由，探针就说
「空闲」，第二个网关于是合法地起在同一份数据上，和还在收尾的旧进程一起把同一
会话的 history 写成分叉（两个 loop 各自 append，``parent_uuid`` 取自各自的
``_last_uuid``）。锁认的是**数据目录的身份**，不是端口的身份。

**锁哪两处**：会被这个进程写的数据分两片，各自上锁——

- ``<core_home>/gateway.lock``：``$WING_HOME/core``（默认 ``~/.wing/core``）里的
  config / ``wing.db`` / logs。这一片由 ``WING_HOME`` 认人。
- ``<sessions_root>/.gateway.lock``：会话存储根（``loader.get_sessions_path()``，
  ``WING_SESSIONS_PATH`` > ``$WING_HOME/core/sessions``）——**唯一会被写成分叉的
  落盘面**。``WING_SESSIONS_PATH`` 能把会话存储指到 ``WING_HOME`` 之外，于是两个
  不同的 ``WING_HOME`` 仍可能共享同一个 sessions 根，所以那个根必须单独上锁
  （默认布局下 sessions 在 core_home 里、已被第一把锁覆盖，此时只锁前者）。

**为什么是 flock 而不是 pidfile**：锁随进程死亡由内核释放，不需要判活（pid 复用 /
残留文件那套经典坑一个都不存在）。进程被杀后锁文件还在，但锁已经放开——下个实例
照常拿到并覆盖锁文件内容。

**谁在用**：``GatewayServer.start()``（正常启动与 setup mode 走同一条路：同一份数据
上「正常实例 + 修复模式实例」同样会共写 config/db）。放在 ``start()`` 而不是
``__init__``：``GatewayServer`` 在测试里大量被直接构造（``TestClient`` 驱动，
从不按 uvicorn 的方式跑），锁放构造器会把那些用例互相打成「第二个实例」。
"""

from __future__ import annotations

import json
import os
from collections.abc import Mapping
from pathlib import Path

from wing.config import get_sessions_path, get_wing_home

try:  # POSIX：flock 在这里；Windows 没有 fcntl
    import fcntl
except ImportError:  # pragma: no cover - 非 POSIX 平台
    fcntl = None

#: core home 的锁文件名（相对 ``<core_home>``）。
LOCK_FILENAME = "gateway.lock"

#: sessions 根的锁文件名。点开头 = 存储自己的命名空间（同 ``.media`` / ``.archive``，
#: 见 ``common.utils.is_valid_session_id``）：它永远不会被当成一个会话 id 枚举出来。
SESSIONS_LOCK_FILENAME = ".gateway.lock"

#: 进程退出码：同一个数据目录已被另一个活着的网关占着。
#:
#: 刻意**不是** 2——argparse 的用法错误与 ``wing`` 的 ``EXIT_CODE_USAGE`` 都是 2，
#: 读日志的人会把「有人占着」误读成「参数写错了」。75 = sysexits ``EX_TEMPFAIL``：
#: 临时性失败，等占位者退出后重试。
EXIT_CODE_INSTANCE_LOCKED = 75

#: 读锁文件的上限（字节）：内容是几十字节的 JSON，读到垃圾也不该无界分配。
_HOLDER_READ_LIMIT = 64 * 1024


def lock_paths(
    core_home: Path | None = None, sessions_root: Path | None = None
) -> list[Path]:
    """要上锁的文件（顺序即取锁顺序；第一项是主锁文件，``holder()`` 读的就是它）。

    ``core_home`` 缺省 ``get_wing_home()``，``sessions_root`` 缺省
    ``get_sessions_path()``。默认布局（sessions 在 core home 里）只有一把锁——第二把
    是给 ``WING_SESSIONS_PATH`` 把会话存储指到别处的情形准备的。
    """
    core = get_wing_home() if core_home is None else core_home
    sessions = get_sessions_path() if sessions_root is None else sessions_root
    paths = [core / LOCK_FILENAME]
    if sessions.resolve() != (core / "sessions").resolve():
        paths.append(sessions / SESSIONS_LOCK_FILENAME)
    return paths


def _decode_holder(raw: bytes) -> dict[str, object] | None:
    """锁文件内容 → 占位者身份；空文件 / 非 JSON / 不是对象 → ``None``。"""
    try:
        data = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    return data if isinstance(data, dict) else None


def read_holder(path: Path) -> dict[str, object] | None:
    """只读锁文件里的占位者身份（诊断用，**不**取锁）；读不到 → ``None``。"""
    try:
        with path.open("rb") as handle:
            return _decode_holder(handle.read(_HOLDER_READ_LIMIT))
    except OSError:
        return None


def describe_holder(holder: Mapping[str, object] | None, lock_file: Path) -> str:
    """占位者的一句话点名（数据目录 / pid / ``host:port`` / 版本）：缺项省略，全缺说不详。

    这是用户唯一能看到的「为什么起不来」：它必须同时给出**哪个数据目录**、**谁占着**
    与**两条出口**（等它退出 / 换一个数据目录）——默认 home 与显式 ``WING_HOME`` 在
    屏幕上长得一样时，「换一个 WING_HOME 再起」是句无从下手的建议。
    """
    directory = lock_file.parent
    if lock_file.name == SESSIONS_LOCK_FILENAME:
        where, escape = "同一份会话存储", "换一个 WING_SESSIONS_PATH 再起"
    else:
        where, escape = "这个 WING_HOME", "换一个 WING_HOME 再起"
    parts = [str(directory)]
    if holder:
        if (pid := holder.get("pid")) is not None:
            parts.append(f"pid {pid}")
        host, port = holder.get("host"), holder.get("port")
        if host is not None and port is not None:
            parts.append(f"{host}:{port}")
        if (version := holder.get("version")) is not None:
            parts.append(str(version))
    if len(parts) == 1:
        parts.append("占位者未写入身份信息")
    return (
        f"另一个 wing-gateway 正在使用{where}（{'，'.join(parts)}）。\n"
        f"   它可能已经关掉端口但还没退出（在等回合收尾）：等它退出，或{escape}。"
    )


class InstanceLockedError(RuntimeError):
    """同一份数据目录上已经有一个活着的网关。

    ``holder`` 是占位者写进锁文件的身份（``pid`` / ``host`` / ``port`` /
    ``version`` / ``commit`` / ``started_at``）；锁文件空着或内容不可解析时为
    ``None``（占位者刚拿到锁还没来得及写）。``path`` 是拦住我们的那个锁文件。
    """

    def __init__(self, holder: Mapping[str, object] | None, path: Path) -> None:
        self.holder: dict[str, object] | None = dict(holder) if holder else None
        self.path = path
        super().__init__(describe_holder(holder, path))


class GatewayInstanceLock:
    """一份数据目录一个网关：``lock_paths()`` 上的一把或两把排他锁。

    用法（生命周期 = 进程，或直到 :meth:`release`）::

        lock = GatewayInstanceLock()
        lock.acquire({"pid": os.getpid(), "host": "127.0.0.1", "port": 32523, ...})
        try:
            ...
        finally:
            lock.release()

    成功后 fd 一直开着：**锁由内核跟着进程走**，进程被 SIGKILL 也自动放开。
    """

    def __init__(
        self,
        core_home: Path | None = None,
        sessions_root: Path | None = None,
    ) -> None:
        self.paths = lock_paths(core_home, sessions_root)
        self.path = self.paths[0]
        self._fds: list[int] = []

    def acquire(self, meta: Mapping[str, object]) -> None:
        """取锁并把 ``meta`` 写进每个锁文件（谁被拦住，谁就能点名占位者）。

        Raises:
            InstanceLockedError: 某一把锁已被另一个活着的进程持有（异常里带占位者）。
            RuntimeError: 本平台没有 ``fcntl``（不静默降级成「无锁启动」）。
        """
        if self._fds:
            raise RuntimeError(f"instance lock already held: {self.path}")
        try:
            for path in self.paths:
                fd = self._lock(path)
                self._fds.append(fd)
                _write_holder(fd, meta)
        except BaseException:
            self.release()  # 关掉已经拿到的 fd（关 fd 即放锁）
            raise

    def release(self) -> None:
        """放锁（幂等）：关掉那几个 fd 即放锁——flock 绑定在 open file description 上。

        正常退出、``SystemExit``（端口被占用那条路）与异常路径都要走到这里。
        """
        fds, self._fds = self._fds, []
        for fd in fds:
            os.close(fd)

    def holder(self) -> dict[str, object] | None:
        """主锁文件里写的占位者身份（只读；诊断用，不取锁）。"""
        return read_holder(self.path)

    def _lock(self, path: Path) -> int:
        """对 ``path`` 取排他锁并返回 fd；被占则抛 :class:`InstanceLockedError`。"""
        if fcntl is None:  # pragma: no cover - 非 POSIX 平台
            raise RuntimeError(
                "gateway instance lock needs POSIX flock, but fcntl is unavailable; "
                "refusing to start without the lock"
            )
        fd = _open_lock_file(path)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            holder = _read_holder_fd(fd)
            os.close(fd)
            raise InstanceLockedError(holder, path) from None
        except BaseException:
            os.close(fd)
            raise
        return fd


def _open_lock_file(path: Path) -> int:
    """打开（必要时创建）锁文件。

    ``O_NOFOLLOW``：锁文件若被换成符号链接就拒绝打开——否则后面的 ``ftruncate``
    会截断链接指向的那个文件。
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    flags = os.O_RDWR | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0)
    return os.open(path, flags, 0o600)


def _read_holder_fd(fd: int) -> dict[str, object] | None:
    """从**已持有**的 fd 读占位者身份（同一次 open，不另起 fd 去抢锁）。"""
    try:
        os.lseek(fd, 0, os.SEEK_SET)
        raw = os.read(fd, _HOLDER_READ_LIMIT)
    except OSError:
        return None
    return _decode_holder(raw)


def _write_holder(fd: int, meta: Mapping[str, object]) -> None:
    """截断 + 覆盖写入占位者身份（JSON，UTF-8）。"""
    payload = json.dumps(dict(meta), ensure_ascii=False, sort_keys=True).encode("utf-8")
    os.lseek(fd, 0, os.SEEK_SET)
    os.ftruncate(fd, 0)
    while payload:
        payload = payload[os.write(fd, payload) :]
