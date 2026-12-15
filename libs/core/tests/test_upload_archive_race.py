"""上传（worker 线程）× 归档（loop 线程）：会话目录只允许一个写者（issue #338）。

`POST /api/session/files` 是**唯一**把会话目录的写搬到 worker 线程的路径
（`asyncio.to_thread`，大文件 I/O 不阻塞事件循环），而 `archive` / `unarchive`
的 rename 在 loop 线程——两个并发窗口都会让 `atomic_write_bytes` 的
`mkdir(parents=True)` 把已经 rename 走的 live 目录**重建**出来：

- **S1**：worker 已在 `write_file` 里（持锁、正要写盘）时归档；
- **S2**：worker 已解析出 live 目录、还没进 `write_file` 时归档。

双存在的后果不可自愈：`unarchive` 撞双存在检查永久 409、自动 sweep 只会跳过它。
两个窗口各一条用例，**外加** manager 层的错误口径（S2 命中时上传必须与「归档后
才发起的上传」逐字同一句话：`SessionArchivedError` → 404 + `session_archived`）。
"""

from __future__ import annotations

import threading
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
    SessionMetadata,
)

SID = "20260101-000000-racetest"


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


def _race(
    store: FileSessionStore, monkeypatch: pytest.MonkeyPatch, window: str
) -> list[BaseException]:
    """把 worker 停在窗口上，让归档在它停住的那一段里跑完，再放行。"""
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

    errors: list[BaseException] = []

    def upload() -> None:
        try:
            store.write_file(SID, "a.txt", b"bytes")
        except BaseException as e:  # noqa: BLE001 - 断言里看类型
            errors.append(e)

    thread = threading.Thread(target=upload)
    thread.start()
    try:
        assert entered.wait(5), "worker 没停在预期位置"
        store.archive(SID)  # loop 线程：evict 之后的 rename
        gate.set()
        thread.join(10)
    finally:
        gate.set()
    assert not thread.is_alive(), "worker 没在放行后退出"
    return errors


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
        assert errors and isinstance(errors[0], LookupError), errors
    else:
        # 写先完成：字节随目录一起进归档区，上传本身是成功的。
        assert not errors, errors
        assert (archived / "files" / "a.txt").read_bytes() == b"bytes"
    # 双存在会让恢复永久 409；修好之后恢复必须成功且只有一份。
    assert store.unarchive(SID) is None
    assert (store.root / SID).is_dir()
    assert not archived.exists()


@pytest.mark.asyncio
async def test_upload_in_the_archive_window_reads_as_archived(
    isolated_runtime: WingRuntime, monkeypatch: pytest.MonkeyPatch
) -> None:
    """S2 走到 ``SessionManager.upload_file``：答复口径与「归档后上传」逐字一致。

    模拟窗口：store 的 ``write_file`` 先真的把这个会话归档、再走真实实现——真实
    实现会在锁内看见目录已不在而抛 ``LookupError``。manager 必须把它折成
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
