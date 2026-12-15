"""会话删除的存储契约：``FileSessionStore.delete_session`` / ``MemorySessionStore``。

被守的语义（``SessionStore.delete_session``）：

- **永久删除**：会话目录（live 或归档区）连同 media / files 一起消失，回执
  ``freed_bytes`` = 目录树里文件的字节合计（磁盘上什么都没有 → 0）；
- **不猜双存在**：live 与归档区同时存在 → ``RuntimeError``（不删任何一边，
  与 ``archive`` 同一句）；
- **别名按磁盘真名删**：大小写 / Unicode 归一化不敏感的 FS 上，请求值与目录名
  不同也删对那一份（``_on_disk_name``）；
- **归档条目一并移除**：删归档会话时索引条目跟着走（不是等下次 list 自愈）；
- **不跟随符号链接**：回执不把链到会话目录之外的树算进来（更不会删它）；
- memory 后端同名方法pop 四张表、恒返回 0。
"""

from __future__ import annotations

import json
import os
from pathlib import Path

import pytest

from wing.media import media_id
from wing.store import FileSessionStore, MemorySessionStore, SessionMetadata


@pytest.fixture
def root(tmp_path: Path) -> Path:
    return tmp_path / "sessions"


@pytest.fixture
def store(root: Path) -> FileSessionStore:
    return FileSessionStore(root)


def _seed(
    store: FileSessionStore,
    session_id: str,
    *,
    name: str | None = None,
    records: list[dict] | None = None,
) -> None:
    """在 live 区写一个最小会话（metadata + history）。"""
    store.save_metadata(session_id, SessionMetadata(session_name=name))
    store.open_log(session_id).append(
        records
        if records is not None
        else [{"role": "user", "content": "hello", "uuid": "u1"}]
    )


def _index(store: FileSessionStore) -> list[dict]:
    return json.loads(
        (store.root / ".archive" / "index.json").read_text(encoding="utf-8")
    )["sessions"]


class TestFileDelete:
    def test_deletes_the_live_dir_and_reports_the_freed_bytes(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """删 live 会话：目录消失、回执 = 目录树里文件的字节合计。"""
        _seed(store, "s1", name="my session")
        expected = sum(
            f.stat().st_size for f in (root / "s1").rglob("*") if f.is_file()
        )

        freed = store.delete_session("s1")

        assert freed == expected > 0
        assert not (root / "s1").exists()
        assert store.exists("s1") is False
        assert store.resolve_stored_id("s1") is None
        assert [s.id for s in store.list_summaries()] == []
        assert store.list_archived() == []

    def test_missing_session_returns_zero(self, store: FileSessionStore) -> None:
        """磁盘上什么都没有（内存 draft / 已删过）→ 0，不是错误。"""
        assert store.delete_session("nope") == 0

    def test_alias_id_deletes_the_on_disk_dir(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """别名 id（大小写不敏感 FS）：按磁盘真名删，不新建一个空壳。"""
        _seed(store, "Team-A")
        if not (root / "team-a").is_dir():
            pytest.skip("case-sensitive filesystem: no alias to resolve")

        freed = store.delete_session("team-a")

        assert freed > 0
        assert not (root / "Team-A").exists()
        assert [p.name for p in root.iterdir()] == []

    def test_delete_forgets_the_in_process_history_tail(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """删除清掉进程内的 tail 边界：同 id 复用的新会话不会继承「写结果未知」。"""
        _seed(store, "s1")
        log = store.open_log("s1")
        # 一条「写结果未知」的 append 会在 `_history_tails` 里留下以**会话目录**
        # 为键的边界（生产中由 HistoryWriteUncertain 那条路径留下）。
        store._history_tails.offsets[log.path] = (
            root / "s1" / "history.jsonl"
        ).stat().st_size + 1
        assert log.requires_recovery() is True

        store.delete_session("s1")

        assert store._history_tails.offsets == {}
        # 同 id 复用：新会话照常可读可写（不会命中 size < offset 抛
        # HistoryWriteUncertain，直到进程重启）。
        _seed(store, "s1")
        reborn = store.open_log("s1")
        assert reborn.requires_recovery() is False
        assert [r["uuid"] for r in reborn.iter_all()] == ["u1"]
        reborn.append([{"role": "user", "content": "again", "uuid": "u2"}])
        assert [r["uuid"] for r in store.open_log("s1").iter_all()] == ["u1", "u2"]

    def test_archived_session_is_deleted_and_its_index_entry_removed(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """归档区命中：目录与索引条目一起走（I6），列表不再投影它。"""
        _seed(store, "s1", name="old chat")
        store.archive("s1")
        assert [e["id"] for e in _index(store)] == ["s1"]

        freed = store.delete_session("s1")

        assert freed > 0
        assert not (root / ".archive" / "s1").exists()
        assert store.is_archived("s1") is False
        assert _index(store) == [], "归档索引条目必须一并移除（不是等 list 自愈）"
        assert store.list_archived() == []

    def test_both_dirs_exist_raises_without_deleting_either(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """双存在异常态：不猜谁对，两边一个字节都不动。"""
        _seed(store, "s1")
        store.archive("s1")
        (root / "s1").mkdir(parents=True)
        (root / "s1" / "history.jsonl").write_text("", encoding="utf-8")

        with pytest.raises(RuntimeError, match="both live and archive"):
            store.delete_session("s1")

        assert (root / "s1").is_dir()
        assert (root / ".archive" / "s1").is_dir()
        assert [e["id"] for e in _index(store)] == ["s1"]

    def test_symlink_target_is_not_followed_or_deleted(
        self, root: Path, store: FileSessionStore, tmp_path: Path
    ) -> None:
        """符号链接：不跟进去（回执不谎报）、更不删链到的那棵树。"""
        _seed(store, "s1")
        outside = tmp_path / "outside"
        outside.mkdir()
        (outside / "payload.bin").write_bytes(b"x" * 4096)
        try:
            os.symlink(outside, root / "s1" / "linked")
        except OSError:  # pragma: no cover —— 无权限建链的宿主
            pytest.skip("symlinks unavailable")

        freed = store.delete_session("s1")

        assert not (root / "s1").exists()
        assert outside.is_dir() and (outside / "payload.bin").exists()
        assert freed < 4096, "回执把链到外部的字节算进来了（不跟随才不谎报）"

    def test_delete_keeps_the_id_addressable_for_a_fresh_session(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """删完之后同一个 id 是可再用的（目录不在了，认领成功）。"""
        _seed(store, "s1")
        assert store.delete_session("s1") > 0

        assert store.claim_session_id("s1") == "s1"
        _seed(store, "s1")
        assert [s.id for s in store.list_summaries()] == ["s1"]

    def test_media_and_files_go_with_the_session(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """会话粒度的删除：media / files 一起走（对象粒度仍无单删 API）。"""
        _seed(store, "s1")
        store.write_media("s1", media_id(b"media-bytes"), b"media-bytes")
        ref = store.write_file("s1", "note.txt", b"file-bytes")
        assert ref.path is not None and Path(ref.path).is_file()

        freed = store.delete_session("s1")

        assert not (root / "s1").exists()
        assert not Path(ref.path).exists()
        assert freed > len(b"file-bytes")
        assert store.read_media("s1", media_id(b"media-bytes")) is None


class TestMemoryDelete:
    def test_pops_all_four_tables_and_reports_zero_bytes(self) -> None:
        store = MemorySessionStore()
        store.save_metadata("s1", SessionMetadata(session_name="mem"))
        store.open_log("s1").append([{"role": "user", "content": "hi", "uuid": "u1"}])
        store.write_media("s1", media_id(b"media"), b"media")
        store.write_file("s1", "note.txt", b"file")
        assert store.exists("s1") is True

        assert store.delete_session("s1") == 0

        assert store.exists("s1") is False
        assert store.read_media("s1", media_id(b"media")) is None
        assert store._files.get("s1") is None
        assert [s.id for s in store.list_summaries()] == []

    def test_missing_session_returns_zero(self) -> None:
        assert MemorySessionStore().delete_session("nope") == 0
