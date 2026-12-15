"""上传（worker 线程）× 归档（loop 线程）：会话目录只允许一个写者（issue #338）。

`POST /api/session/files` 是**唯一**把会话目录的写搬到 worker 线程的路径
（`asyncio.to_thread`，大文件 I/O 不阻塞事件循环），而 `archive` / `unarchive`
的 rename 在 loop 线程——两个并发窗口都会让 `atomic_write_bytes` 的
`mkdir(parents=True)` 把已经 rename 走的 live 目录**重建**出来：

- **S1**：worker 已在 `write_file` 里（持锁、正要写盘）时归档；
- **S2**：worker 已解析出 live 目录、还没进 `write_file` 时归档。

双存在的后果不可自愈：`unarchive` 撞双存在检查永久 409、自动 sweep 只会跳过它。
两条窗口各一条用例，外加反向的 `unarchive` 临界区（同一把锁的另一半）与 manager
层的错误口径（S2 命中时上传必须与「归档后才发起的上传」逐字同一句话：
`SessionArchivedError` → 404 + `session_archived`）。
"""

from __future__ import annotations

import os
import threading
from collections.abc import Callable
from pathlib import Path

import pytest
from _support import sessions_root

import wing.store.file as file_module
from wing.runtime import WingRuntime
from wing.schema import Message
from wing.session import SessionArchivedError
from wing.store import (
    FileSessionStore,
    SessionCreation,
    SessionDirMissing,
    SessionMetadata,
)

SID = "20260101-000000-racetest"

#: 「被锁挡住」的观察窗口：在这段时间里对端必须还没跑完。
_BLOCKED_WINDOW = 0.2


def _seed(store: FileSessionStore) -> None:
    """在磁盘上造一个"是会话"的 id（有 metadata + history 才可被解析）。"""
    store.save_metadata(
        SID,
        SessionMetadata(
            session_name="race",
            creation=SessionCreation(
                created_at="2026-01-01T00:00:00", workspace="/tmp"
            ),
            last_interaction="2026-01-01T00:00:00",
        ),
    )
    store.open_log(SID).append([{"role": "user", "content": "hi", "uuid": "u1"}])


def _start(target: Callable[[], None]) -> threading.Thread:
    thread = threading.Thread(target=target)
    thread.start()
    return thread


def _join(thread: threading.Thread, what: str) -> None:
    thread.join(10)
    assert not thread.is_alive(), f"{what} 没在放行后退出"


def _race(
    store: FileSessionStore, monkeypatch: pytest.MonkeyPatch, window: str
) -> list[BaseException]:
    """把 worker 停在窗口上，让归档在它停住的那一段里跑，再放行。

    **两个动作各在自己的线程上**：S1 里 worker 持着 `_file_lock` 不撒手，主线程
    若直接调 `store.archive` 就会在锁上死等、唯一的放行来源变成 `gate` 的超时——
    既慢又什么都没测到。这里改成「先断言归档确实被挡住，再放行」。
    """
    _seed(store)
    gate, entered = threading.Event(), threading.Event()
    real_write_file = FileSessionStore.write_file
    real_atomic = file_module.atomic_write_bytes

    if window == "s1":  # worker 已在 write_file 内（持锁），卡在写盘前

        def blocked_atomic(path: Path, data: bytes) -> None:
            entered.set()
            gate.wait(5)
            real_atomic(path, data)

        monkeypatch.setattr(file_module, "atomic_write_bytes", blocked_atomic)
    else:  # worker 已解析出 live 目录，还没进 write_file

        def blocked_write_file(
            self: FileSessionStore, session_id: str, filename: str, data: bytes
        ):
            entered.set()
            gate.wait(5)
            return real_write_file(self, session_id, filename, data)

        monkeypatch.setattr(FileSessionStore, "write_file", blocked_write_file)

    upload_errors: list[BaseException] = []
    archive_errors: list[BaseException] = []

    def upload() -> None:
        try:
            store.write_file(SID, "a.txt", b"bytes")
        except BaseException as e:  # noqa: BLE001 - 断言里看类型
            upload_errors.append(e)

    def archive() -> None:
        try:
            store.archive(SID)
        except BaseException as e:  # noqa: BLE001 - 断言里看类型
            archive_errors.append(e)

    worker = _start(upload)
    try:
        assert entered.wait(5), "worker 没停在预期位置"
        mover = _start(archive)
        if window == "s1":
            # 互斥本身：worker 还持着 `_file_lock`，归档必须被挡在锁外。
            mover.join(_BLOCKED_WINDOW)
            assert mover.is_alive(), "归档没被在途的写挡住（_file_lock 没覆盖 rename）"
        else:
            # S2：归档必须在 worker 停在闸门上时跑完（worker 才看得见目录已不在）。
            _join(mover, "归档")
        gate.set()
        _join(mover, "归档")
        _join(worker, "上传")
    finally:
        gate.set()
    assert not archive_errors, archive_errors
    return upload_errors


@pytest.mark.parametrize("window", ["s1", "s2"])
def test_upload_cannot_resurrect_an_archived_session(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, window: str
) -> None:
    store = FileSessionStore(tmp_path / "sessions")
    errors = _race(store, monkeypatch, window)

    live = store.root / SID
    archived = store.root / ".archive" / SID
    assert archived.is_dir()
    assert not live.exists(), f"live 目录被写回来了（{window}）"
    if window == "s2":
        # 归档先完成：上传必须在锁内看见目录已不在（而不是把它写回来）。
        assert errors and isinstance(errors[0], SessionDirMissing), errors
    else:
        # 写先完成：字节随目录一起进归档区，上传本身是成功的。
        assert not errors, errors
        assert (archived / "files" / "a.txt").read_bytes() == b"bytes"
    # 双存在会让恢复永久 409；修好之后恢复必须成功且只有一份。
    assert store.unarchive(SID) is None
    assert (store.root / SID).is_dir()
    assert not archived.exists()


def test_unarchive_holds_the_lock_against_an_in_flight_upload(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """恢复的「检查 + rename」也在这把锁里：在途上传不得穿过它。

    `unarchive` 的 `target.exists()` 检查与 `os.rename` 若在锁外，并发写可以在
    两者之间把 live 目录重建出来（检查通过之后目录又出现），rename 撞 ENOTEMPTY。
    这里把闸门装在恢复那一次 rename 上：恢复停在临界区里时 worker 必须还跑不完；
    恢复完成后 worker 才进来，此时目录已回来 → 上传成功、字节落在恢复后的 live 目录。
    """
    store = FileSessionStore(tmp_path / "sessions")
    _seed(store)
    store.archive(SID)
    entering, gate = threading.Event(), threading.Event()
    real_rename = os.rename

    def blocked_rename(
        src: str | os.PathLike[str], dst: str | os.PathLike[str]
    ) -> None:
        if Path(src) == store.root / ".archive" / SID:  # 只拦恢复那一次 rename
            entering.set()
            gate.wait(5)
        real_rename(src, dst)

    monkeypatch.setattr(file_module.os, "rename", blocked_rename)

    unarchive_errors: list[BaseException] = []
    upload_errors: list[BaseException] = []

    def unarchive() -> None:
        try:
            store.unarchive(SID)
        except BaseException as e:  # noqa: BLE001 - 断言里看类型
            unarchive_errors.append(e)

    def upload() -> None:
        try:
            store.write_file(SID, "a.txt", b"bytes")
        except BaseException as e:  # noqa: BLE001 - 断言里看类型
            upload_errors.append(e)

    restorer = _start(unarchive)
    try:
        assert entering.wait(5), "恢复没停在临界区里"
        worker = _start(upload)
        worker.join(_BLOCKED_WINDOW)
        assert worker.is_alive(), (
            "写没被恢复的临界区挡住（_file_lock 没覆盖 unarchive）"
        )
        gate.set()
        _join(restorer, "恢复")
        _join(worker, "上传")
    finally:
        gate.set()

    assert not unarchive_errors, unarchive_errors
    assert not upload_errors, upload_errors
    assert (store.root / SID / "files" / "a.txt").read_bytes() == b"bytes"
    assert not (store.root / ".archive" / SID).exists()


@pytest.mark.asyncio
async def test_upload_in_the_archive_window_reads_as_archived(
    isolated_runtime: WingRuntime, monkeypatch: pytest.MonkeyPatch
) -> None:
    """S2 走到 ``SessionManager.upload_file``：答复口径与「归档后上传」逐字一致。

    模拟窗口：store 的 ``write_file`` 先真的把这个会话归档、再走真实实现——真实
    实现会在锁内看见目录已不在而抛 ``SessionDirMissing``。manager 必须把它折成
    ``SessionArchivedError``（路由 404 + ``session_archived``），而不是重建目录。
    """
    session = isolated_runtime.create_session(session_id=SID)
    session.context_manager.add_message(Message(role="user", content="hi"))
    real_write_file = FileSessionStore.write_file

    def archived_first(
        self: FileSessionStore, session_id: str, filename: str, data: bytes
    ):
        self.archive(session_id)  # 归档抢在锁之前完成
        return real_write_file(self, session_id, filename, data)

    monkeypatch.setattr(FileSessionStore, "write_file", archived_first)

    with pytest.raises(SessionArchivedError):
        isolated_runtime.upload_file(SID, b"x", name="notes.txt")

    assert not (sessions_root() / SID).exists(), "live 目录被写回来了"
    assert (sessions_root() / ".archive" / SID).is_dir()
