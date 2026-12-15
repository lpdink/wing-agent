# wing/gateway/instance_lock.py — 一个 WING_HOME 一个网关（进程级实例锁）

"""网关实例锁：对 ``<wing_home>/gateway.lock`` 取 ``flock(LOCK_EX|LOCK_NB)``。

**为什么需要它**：端口探针（``server._check_port_available``）管的是「同一个
``host:port`` 上还有没有监听」，不是「同一个数据目录还有没有 writer」。uvicorn
优雅关闭的第一件事就是关监听套接字，然后才等回合收尾——端口一自由，探针就说
「空闲」，第二个网关于是合法地起在同一个 ``WING_HOME`` 上，和还在收尾的旧进程
一起把同一会话的 history 写成分叉（两个 loop 各自 append，``parent_uuid`` 取自
各自的 ``_last_uuid``）。锁认的是**数据目录的身份**，不是端口的身份。

**为什么是 flock 而不是 pidfile**：锁随进程死亡由内核释放，不需要判活（pid 复用 /
残留文件那套经典坑一个都不存在）。进程被杀后 ``gateway.lock`` 还在，但锁已经放开
——下个实例照常拿到并覆盖锁文件内容。

**谁在用**：``GatewayServer.start()``（正常启动与 setup mode 走同一条路：同一个
``WING_HOME`` 上「正常实例 + 修复模式实例」同样会共写 config/db）。放在 ``start()``
而不是 ``__init__``：``GatewayServer`` 在测试里大量被直接构造（``TestClient`` 驱动，
从不按 uvicorn 的方式跑），锁放构造器会把那些用例互相打成「第二个实例」。
"""

from __future__ import annotations

import json
import os
from collections.abc import Mapping
from pathlib import Path

from wing.config import get_wing_home

try:  # POSIX：flock 在这里；Windows 没有 fcntl
    import fcntl
except ImportError:  # pragma: no cover - 非 POSIX 平台
    fcntl = None

#: 锁文件名（相对 ``<wing_home>``）。
LOCK_FILENAME = "gateway.lock"

#: 读锁文件的上限（字节）：内容是几十字节的 JSON，读到垃圾也不该无界分配。
_HOLDER_READ_LIMIT = 64 * 1024


def lock_path(home: Path | None = None) -> Path:
    """锁文件路径：``<wing_home>/gateway.lock``（``home=None`` ⇒ ``get_wing_home()``）。"""
    return (get_wing_home() if home is None else home) / LOCK_FILENAME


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


def describe_holder(holder: Mapping[str, object] | None) -> str:
    """占位者的一句话点名（pid / ``host:port`` / 版本）；缺项省略，全缺说不详。

    这是用户唯一能看到的「为什么起不来」：它必须同时给出**谁占着**与**两条出口**
    （等它退出 / 换一个 ``WING_HOME``）——被锁拦下一次却不知道为什么，比双写更难查。
    """
    parts: list[str] = []
    if holder:
        if (pid := holder.get("pid")) is not None:
            parts.append(f"pid {pid}")
        host, port = holder.get("host"), holder.get("port")
        if host is not None and port is not None:
            parts.append(f"{host}:{port}")
        if (version := holder.get("version")) is not None:
            parts.append(str(version))
    detail = "，".join(parts) if parts else "占位者未写入身份信息"
    return (
        f"另一个 wing-gateway 正在使用这个 WING_HOME（{detail}）。\n"
        "   它可能已经关掉端口但还没退出（在等回合收尾）：等它退出，"
        "或换一个 WING_HOME 再起。"
    )


class InstanceLockedError(RuntimeError):
    """同一个 ``WING_HOME`` 上已经有一个活着的网关。

    ``holder`` 是占位者写进锁文件的身份（``pid`` / ``host`` / ``port`` /
    ``version`` / ``commit`` / ``started_at``）；锁文件空着或内容不可解析时为
    ``None``（占位者刚拿到锁还没来得及写）。
    """

    def __init__(self, holder: Mapping[str, object] | None, path: Path) -> None:
        self.holder: dict[str, object] | None = dict(holder) if holder else None
        self.path = path
        super().__init__(describe_holder(holder))


class GatewayInstanceLock:
    """一个 ``WING_HOME`` 一个网关：``<wing_home>/gateway.lock`` 上的排他锁。

    用法（生命周期 = 进程，或直到 :meth:`release`）::

        lock = GatewayInstanceLock()
        lock.acquire({"pid": os.getpid(), "host": "127.0.0.1", "port": 32523, ...})
        try:
            ...
        finally:
            lock.release()

    成功后 fd 一直开着：**锁由内核跟着进程走**，进程被 SIGKILL 也自动放开。
    """

    def __init__(self, home: Path | None = None) -> None:
        self.path = lock_path(home)
        self._fd: int | None = None

    def acquire(self, meta: Mapping[str, object]) -> None:
        """取锁并把 ``meta`` 写进锁文件（给下一个人点名用）。

        Raises:
            InstanceLockedError: 锁已被另一个活着的进程持有（异常里带占位者身份）。
            RuntimeError: 本平台没有 ``fcntl``（不静默降级成「无锁启动」）。
        """
        if self._fd is not None:
            raise RuntimeError(f"instance lock already held: {self.path}")
        if fcntl is None:  # pragma: no cover - 非 POSIX 平台
            raise RuntimeError(
                "gateway instance lock needs POSIX flock, but fcntl is unavailable; "
                "refusing to start without the lock"
            )
        fd = self._open()
        try:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise InstanceLockedError(_read_holder_fd(fd), self.path) from None
            _write_holder(fd, meta)
        except BaseException:
            os.close(fd)  # 关 fd 即放锁：失败路径（含写身份失败）不把锁留在手上
            raise
        self._fd = fd

    def release(self) -> None:
        """放锁（幂等）：关掉那个 fd 即放锁——flock 绑定在 open file description 上。

        正常退出、``SystemExit``（端口被占用那条路）与异常路径都要走到这里。
        """
        fd, self._fd = self._fd, None
        if fd is None:
            return
        os.close(fd)

    def holder(self) -> dict[str, object] | None:
        """当前锁文件里写的占位者身份（只读；诊断用，不取锁）。"""
        return read_holder(self.path)

    def _open(self) -> int:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        return os.open(self.path, os.O_RDWR | os.O_CREAT, 0o600)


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
