"""归档区（archive）的存储契约：``FileSessionStore`` 的移动 / 索引 / 重建 / 压缩。

被守的语义（``SessionStore.archive / unarchive / list_archived /
compress_archived``）：

- 归档 = **纯 rename**：目录从 live 区移入 ``.archive/``，字节不变；
- **冷存储压缩**（后台 job 调 ``compress_archived``）：归档区里仍是 plain 的
  ``history.jsonl``（≥8 KB）被压成 ``history.jsonl.gz``；读路径透明认两种形态
  （**plain 优先**），``unarchive`` 解压回原样——**解压后字节与压缩前逐字一致**；
  中间文件叫 ``history.jsonl.tmp``，不在任何判据 / 读路径里；
- 索引（``.archive/index.json``）是列表的唯一读取口；缺失 / 损坏 → 按归档目录
  重建（``archived_at`` 留空——重建不知道当时的时刻，不发明数字）；目录已消失
  的条目被剔除并自愈；
- store 只守「状态机不允许的输入大声失败」：live / 归档双存在 → ``RuntimeError``，
  目录不存在 → ``FileNotFoundError``（幂等由会话层负责，不在这里静默吞）；
- 坏 ``.gz`` 不静默也不打挂列表：归档读口记 ``archive_corrupt`` 并降级为无标题；
  ``unarchive`` 解压不成就不动目录（不半恢复）；
- ``.archive`` 是存储保留命名空间：不可寻址成会话、不进会话列表；
- memory 后端不具备归档能力（``archivable=False``；方法未被实现）。
"""

from __future__ import annotations

import gzip
import json
import os
import shutil
import threading
import time
from pathlib import Path

import pytest

from wing.store import (
    ArchivedSession,
    FileSessionStore,
    MemorySessionStore,
    SessionMetadata,
)
from wing.store.file import ArchiveCorrupt, FileMessageLog  # 实现细节：直测耐久语义
import wing.store.file as file_module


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
    tags: list[str] | None = None,
    records: list[dict] | None = None,
) -> None:
    """在 live 区写一个最小会话（metadata + history）。"""
    store.save_metadata(
        session_id, SessionMetadata(session_name=name, tags=tags or None)
    )
    store.open_log(session_id).append(
        records
        if records is not None
        else [{"role": "user", "content": "hello", "uuid": "u1"}]
    )


def _history_bytes(root: Path) -> bytes:
    return (root / "s1" / "history.jsonl").read_bytes()


def _index(store: FileSessionStore) -> list[dict]:
    return json.loads(
        (store.root / ".archive" / "index.json").read_text(encoding="utf-8")
    )["sessions"]


#: 大于压缩门槛（8 KB）的历史素材：更小的历史压了不省，会被跳过。
_BIG_CONTENT = "x" * 9_000


def _seed_large(
    store: FileSessionStore, session_id: str, *, name: str | None = None
) -> None:
    """写一个 history ≥8 KB 的会话（压缩原语的素材）。"""
    _seed(
        store,
        session_id,
        name=name,
        records=[
            {"role": "user", "content": "hello", "uuid": "u1"},
            {"role": "assistant", "content": _BIG_CONTENT, "uuid": "u2"},
        ],
    )


def _archived_dir(root: Path, session_id: str) -> Path:
    return root / ".archive" / session_id


def _archived_history(root: Path, session_id: str) -> bytes:
    """归档目录里的 history 字节（**形态无关**：plain 在就读 plain，否则解压 .gz）。"""
    session_dir = _archived_dir(root, session_id)
    plain = session_dir / "history.jsonl"
    if plain.exists():
        return plain.read_bytes()
    return gzip.decompress((session_dir / "history.jsonl.gz").read_bytes())


class TestArchiveRoundtrip:
    def test_archive_moves_dir_and_registers_index(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """归档：目录移动 + 索引登记（标题 / tags / 归档时间）；字节零变化。"""
        _seed(store, "s1", name="my session", tags=["task=x"])
        before = _history_bytes(root)

        store.archive("s1")

        assert not (root / "s1").exists()
        assert _archived_history(root, "s1") == before
        assert store.is_archived("s1") is True
        assert store.resolve_archived_id("s1") == "s1"

        entries = _index(store)
        assert len(entries) == 1
        entry = entries[0]
        assert entry["id"] == "s1"
        assert entry["name"] == "my session"
        assert entry["tags"] == ["task=x"]
        assert isinstance(entry["archived_at"], str) and entry["archived_at"]

    def test_title_falls_back_to_first_user_message(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """无名会话的归档条目带标题回退素材（与 live 区列表同一口径）。"""
        _seed(store, "s1", name=None)

        store.archive("s1")

        assert _index(store)[0]["name"] == "hello"

    def test_unarchive_restores_and_prunes_index(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """恢复：目录移动回来 + 索引条目删除；再次恢复前 live 区完整可读。"""
        _seed(store, "s1", name="my session")
        before = _history_bytes(root)
        store.archive("s1")

        store.unarchive("s1")

        assert (root / "s1" / "history.jsonl").read_bytes() == before
        assert store.is_archived("s1") is False
        assert _index(store) == []

    def test_archive_is_reserved_namespace(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """``.archive`` 与 ``.media`` 同类：不可寻址、不进会话列表、不算会话。"""
        _seed(store, "s1")
        store.archive("s1")

        ids = [s.id for s in store.list_summaries()]
        assert ids == []
        with pytest.raises(ValueError):
            store.resolve_stored_id(".archive")
        with pytest.raises(ValueError):
            store.exists(".archive")


class TestArchiveConflicts:
    def test_archive_missing_dir_raises(
        self, root: Path, store: FileSessionStore
    ) -> None:
        with pytest.raises(FileNotFoundError):
            store.archive("nope")

    def test_unarchive_missing_dir_raises(
        self, root: Path, store: FileSessionStore
    ) -> None:
        with pytest.raises(FileNotFoundError):
            store.unarchive("nope")

    def test_both_dirs_exist_raises(self, root: Path, store: FileSessionStore) -> None:
        """双存在异常态（手工拷贝等）：不猜谁对，两个方向都大声失败。"""
        _seed(store, "s1")
        store.archive("s1")
        (root / "s1").mkdir(parents=True, exist_ok=True)

        with pytest.raises(RuntimeError):
            store.archive("s1")
        with pytest.raises(RuntimeError):
            store.unarchive("s1")


class TestArchiveIndexRebuild:
    def test_missing_index_rebuilds_from_dirs(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """索引缺失（含从未写过）→ 按归档目录重建；archived_at 留空。"""
        _seed(store, "s1", name="my session")
        store.archive("s1")
        (root / ".archive" / "index.json").unlink()

        entries = store.list_archived()

        assert [e.id for e in entries] == ["s1"]
        assert entries[0].name == "my session"
        assert entries[0].archived_at is None
        # 重建落盘：下次读取走索引。
        assert _index(store)[0]["id"] == "s1"

    def test_corrupt_index_rebuilds(self, root: Path, store: FileSessionStore) -> None:
        _seed(store, "s1")
        store.archive("s1")
        (root / ".archive" / "index.json").write_text("{ not json", encoding="utf-8")

        assert [e.id for e in store.list_archived()] == ["s1"]

    def test_stale_entries_are_dropped_and_healed(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """条目对应的目录被手工删除 → 不再投影，索引自愈。"""
        _seed(store, "s1")
        _seed(store, "s2")
        store.archive("s1")
        store.archive("s2")
        shutil.rmtree(root / ".archive" / "s1")

        assert [e.id for e in store.list_archived()] == ["s2"]
        assert [e["id"] for e in _index(store)] == ["s2"]

    def test_index_batch_defers_and_applies_once(
        self, root: Path, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """批量窗口：块内攒、块尾一次落盘；空窗口不落盘；嵌套不改变语义。"""
        writes = 0
        real_write = store._write_archive_index

        def counting_write(entries) -> None:
            nonlocal writes
            writes += 1
            real_write(entries)

        monkeypatch.setattr(store, "_write_archive_index", counting_write)

        _seed(store, "a")
        _seed(store, "b")
        with store.index_batch():
            store.archive("a")
            store.archive("b")
            assert writes == 0, "块内不得落盘"
        assert writes == 1, "块尾一次落盘"
        assert sorted(e.id for e in store.list_archived()) == ["a", "b"]

        # 空窗口不落盘；恢复（删除条目）同样攒到块尾。
        with store.index_batch():
            pass
        assert writes == 1
        with store.index_batch():
            store.unarchive("a")
        assert writes == 2
        assert [e.id for e in store.list_archived()] == ["b"]

        # 嵌套：内层窗口不改变外层语义（外层兜底）。
        _seed(store, "c")
        with store.index_batch():
            store.archive("c")
            with store.index_batch():
                pass
            assert writes == 2
        assert writes == 3

    def test_archivable_content_predicate_is_narrower_than_exists(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """元数据持久化后，标题、标签或历史才使会话具备归档内容。"""
        store.save_metadata("meta-only", SessionMetadata(template_name="default"))
        assert store.exists("meta-only") is True
        assert store.has_archivable_content("meta-only") is False

        store.save_metadata("titled", SessionMetadata(session_name="Named"))
        assert store.has_archivable_content("titled") is True

        store.save_metadata("tagged", SessionMetadata(tags=["favorite"]))
        assert store.has_archivable_content("tagged") is True

        _seed(store, "chatty")
        assert store.has_archivable_content("chatty") is True
        assert store.has_archivable_content("../escape") is False

    def test_sealed_log_drops_writes(self, root: Path) -> None:
        """`MessageLog.seal`：封盘后 append / write_aux 都是 no-op（目录不重建）。"""
        log = FileMessageLog(root / "s1")
        log.append([{"role": "user", "content": "x"}])
        assert (root / "s1" / "history.jsonl").exists()

        log.seal()
        log.append([{"role": "user", "content": "y"}])
        log.write_aux("pending_compact", {"x": 1})

        assert [r["content"] for r in log.iter_all()] == ["x"]
        assert not (root / "s1" / "pending_compact.json").exists()

    def test_index_batch_replays_ops_in_order(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """窗口内的操作按序重放（last-wins）：不留重复条目，删除不被先前的
        upsert 盖回来。"""
        _seed(store, "a")
        store.archive("a")
        with store.index_batch():
            store.unarchive("a")  # remove
            store.archive("a")  # upsert
            store.unarchive("a")  # remove
            store.archive("a")  # upsert —— 最后一次是 upsert，且只留一条
        assert [e.id for e in store.list_archived()] == ["a"]
        assert len(_index(store)) == 1, _index(store)

        # 窗口内"归档后恢复"：条目必须消失（顺序语义，不是集合语义）。
        _seed(store, "b")
        with store.index_batch():
            store.archive("b")
            store.unarchive("b")
        assert [e.id for e in store.list_archived()] == ["a"]

    def test_batch_without_index_and_only_removals_writes_nothing(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """没有索引 + 窗口内只有删除 → 不落盘（读取路径不创造存储痕迹）。"""
        _seed(store, "a")
        store.archive("a")
        index = root / ".archive" / "index.json"
        index.unlink()  # 模拟索引丢失

        with store.index_batch():
            store.unarchive("a")

        assert not index.exists()

    def test_duplicate_index_entries_are_deduped_and_healed(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """手改索引造出重复条目：列表按磁盘真名去重并自愈落盘。"""
        _seed(store, "a")
        store.archive("a")
        index = root / ".archive" / "index.json"
        payload = json.loads(index.read_text(encoding="utf-8"))
        payload["sessions"].append(payload["sessions"][0])
        index.write_text(json.dumps(payload), encoding="utf-8")

        assert [e.id for e in store.list_archived()] == ["a"]
        assert len(_index(store)) == 1, _index(store)

    def test_index_with_a_dirty_id_is_ignored_not_projected(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """索引被手改出非法 id：不投影、不炸（逐条丢弃）。"""
        index = root / ".archive" / "index.json"
        index.parent.mkdir(parents=True)
        index.write_text(
            json.dumps({"sessions": [{"id": "../escape"}, {"id": "ghost"}]}),
            encoding="utf-8",
        )

        assert store.list_archived() == []

    def test_untracked_dirs_are_adopted_on_list(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """目录存在而索引未登记（手工拷入 / 索引写失败的窗口）→ 列表当场收编。"""
        _seed(store, "s1")
        store.archive("s1")
        # 手工"搬"一个新目录进归档区（源目录直接构造）。
        _seed(store, "s2")
        (root / "s2").rename(root / ".archive" / "s2")

        assert sorted(e.id for e in store.list_archived()) == ["s1", "s2"]
        # 收编落盘：下一次读取不再重复收编（索引里已有 s2）。
        assert sorted(e["id"] for e in _index(store)) == ["s1", "s2"]

    def test_untracked_non_session_dir_is_never_adopted(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """无标题、标签和历史的目录在收编和索引重建时都被跳过。"""
        _seed(store, "s1")
        store.archive("s1")
        # 只含模板元数据的目录没有可归档内容。
        ghost = root / ".archive" / "ghost-dir"
        ghost.mkdir()
        (ghost / "metadata.json").write_text(
            json.dumps({"template_name": "default"}), encoding="utf-8"
        )

        assert [e.id for e in store.list_archived()] == ["s1"]
        (root / ".archive" / "index.json").unlink()  # 重建路径
        assert [e.id for e in store.list_archived()] == ["s1"]

    def test_index_id_is_projected_as_the_on_disk_name(
        self, root: Path, store: FileSessionStore, monkeypatch
    ) -> None:
        """索引被写成别名（大小写 / Unicode 变体）时，列表展示磁盘真名。"""
        _seed(store, "Team-A")
        store.archive("Team-A")
        index = root / ".archive" / "index.json"
        payload = json.loads(index.read_text(encoding="utf-8"))
        payload["sessions"][0]["id"] = "team-a"  # 手改出的别名
        index.write_text(json.dumps(payload), encoding="utf-8")
        # 不依赖宿主 FS 是否大小写敏感：直接把解析固定成别名 → 真名。
        monkeypatch.setattr(
            store,
            "resolve_archived_id",
            lambda sid, **_: "Team-A" if sid == "team-a" else None,
        )

        assert [e.id for e in store.list_archived()] == ["Team-A"]

    def test_resolve_archived_id_projects_aliases_from_a_preread_snapshot(
        self, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """``names`` 快照路径的两条判据：别名照旧投影真名；快照里没有 → None。

        这是 ``list_archived`` 对账循环真正走的那条路（上面的别名测试把
        ``resolve_archived_id`` 整个 monkeypatch 掉了，进不到 ``_on_disk_name``）。
        不依赖宿主 FS：只替换别名判据。
        """
        _seed(store, "target")
        store.archive("target")
        monkeypatch.setattr(
            file_module,
            "_is_same_entry",
            lambda candidate, target: (
                candidate.name == "Target" and target.name == "target"
            ),
        )

        assert (
            store.resolve_archived_id("target", names=frozenset({"other", "Target"}))
            == "Target"
        )
        # 快照里没有该目录（陈条目）→ 剔除判据在快照路径上同样成立。
        assert store.resolve_archived_id("target", names=frozenset({"other"})) is None

    def test_dropped_and_adopted_entries_heal_together(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """一次列表里同时剔除消失的条目、收编未登记的目录（索引自愈）。"""
        _seed(store, "s1")
        _seed(store, "s2")
        store.archive("s1")
        store.archive("s2")
        shutil.rmtree(root / ".archive" / "s1")  # s1 目录消失
        _seed(store, "s3")
        (root / "s3").rename(root / ".archive" / "s3")  # s3 未登记

        assert sorted(e.id for e in store.list_archived()) == ["s2", "s3"]
        assert sorted(e["id"] for e in _index(store)) == ["s2", "s3"]

    def test_list_archived_lists_the_archive_dir_once(
        self, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """归档目录整批只列一次：50 条条目不在对账循环里各列一遍（O(N²) → O(N)）。

        计数预算 ≤ 2 次的构成：1 次快照（``_archive_dir_names``）+ 1 次
        ``_scan_archive_entries`` 的 ``root.iterdir()``（收编路径）= 2。将来把快照
        传进 ``_scan_archive_entries`` 把上限压到 1 次时，就按这条改断言。

        两条计数口径：``os.listdir`` 与 ``os.scandir`` **合并计数**，且下限 ``>= 1``。
        ``Path.iterdir`` 在 3.12 落到 ``os.listdir``、3.13+ 的 pathlib 改写后落到
        ``os.scandir``；两种都数，将来换系统调用（例如后续的 ``os.scandir`` 替
        ``Path.is_dir()``）才不会让 O(N²) 回归悄悄漏过去（只数一种时计数会掉到 0/1，
        断言恒绿）。
        """
        for i in range(50):
            _seed(store, f"s{i:02d}")
            store.archive(f"s{i:02d}")
        archive = store._archive_root()
        real_listdir, real_scandir = os.listdir, os.scandir
        calls = 0

        def counts(path) -> bool:  # 只数归档目录；其它路径一律透传
            return isinstance(path, (str, os.PathLike)) and Path(path) == archive

        def counting_listdir(path="."):
            nonlocal calls
            if counts(path):
                calls += 1
            return real_listdir(path)

        def counting_scandir(path="."):
            nonlocal calls
            if counts(path):
                calls += 1
            return real_scandir(path)

        monkeypatch.setattr(os, "listdir", counting_listdir)
        monkeypatch.setattr(os, "scandir", counting_scandir)

        assert len(store.list_archived()) == 50
        assert 1 <= calls <= 2, f"readdir({archive}) x{calls}"

    def test_transient_listdir_failure_never_rewrites_archived_at(
        self, root: Path, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """归档目录瞬时不可读（EMFILE / EIO）→ 与基线同为抛错，索引字节不变。

        绝不能「吞掉错误 → 每条 real=None → 收编路径重新收编 → ``archived_at``
        全部抹成 None 落盘」：那是不可逆的元数据丢失，基线（逐条 ``os.listdir``
        没有 try）永远走不到。只有 ``FileNotFoundError`` 可以吞成空集。
        """
        for i in range(3):
            _seed(store, f"s{i}")
            store.archive(f"s{i}")
        index = root / ".archive" / "index.json"
        before = index.read_bytes()
        archive = store._archive_root()
        real_listdir = os.listdir
        failed = False

        def flaky_listdir(path="."):
            nonlocal failed
            if Path(path) == archive and not failed:  # 只让归档目录的第一次列目录失败
                failed = True
                raise PermissionError(13, "Too many open files")
            return real_listdir(path)

        monkeypatch.setattr(os, "listdir", flaky_listdir)

        with pytest.raises(OSError):
            store.list_archived()
        assert failed
        assert index.read_bytes() == before
        assert all(e["archived_at"] is not None for e in _index(store))

    def test_vanished_archive_root_empties_the_list_and_heals_the_index(
        self, root: Path, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """归档区读索引后消失（``FileNotFoundError``）→ 空列表、索引自愈成空。

        这是 ``_archive_dir_names`` **唯一**吞掉的异常：基线里每条
        ``target.is_dir()`` 全 False（根本不进 ``os.listdir``），同样剔光条目并写回
        空索引——逐字同结果。
        """
        _seed(store, "s1")
        store.archive("s1")
        real_read = store._read_archive_index

        def read_then_remove():
            entries = real_read()
            shutil.rmtree(root / ".archive")
            return entries

        monkeypatch.setattr(store, "_read_archive_index", read_then_remove)

        assert store.list_archived() == []
        assert _index(store) == []


class TestArchiveCompression:
    """归档区的冷存储压缩：``compress_archived`` + 读侧两形态 + 恢复解压。"""

    def test_compress_replaces_plain_with_gz_and_reads_the_same_records(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """压缩后盘上只剩 ``.gz``，``iter_all`` 的记录逐条与压缩前一致。"""
        _seed_large(store, "s1", name="my session")
        before = list(store.open_log("s1").iter_all())
        store.archive("s1")

        assert store.compress_archived() == 1

        archived = _archived_dir(root, "s1")
        assert not (archived / "history.jsonl").exists()
        assert (archived / "history.jsonl.gz").exists()
        assert not (archived / "history.jsonl.tmp").exists()
        assert list(FileMessageLog(archived).iter_all()) == before
        # 压缩 / 校验不改变 metadata 与索引。
        metadata = store.load_archived_metadata("s1")
        assert metadata is not None and metadata.session_name == "my session"
        assert [e.id for e in store.list_archived()] == ["s1"]

    def test_compress_skips_small_and_already_compressed(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """<8 KB 不压（压了不省）；已压缩是 no-op（幂等）。"""
        _seed(store, "small")  # ~50 字节
        _seed_large(store, "big")
        store.archive("small")
        store.archive("big")

        assert store.compress_archived() == 1
        assert (_archived_dir(root, "small") / "history.jsonl").exists()
        assert not (_archived_dir(root, "small") / "history.jsonl.gz").exists()
        assert (_archived_dir(root, "big") / "history.jsonl.gz").exists()

        # 幂等：再跑一轮什么都不压。
        assert store.compress_archived() == 0
        assert store.compress_archived() == 0

    def test_compress_respects_file_and_byte_budgets(
        self, root: Path, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """预算先到先停：``limit`` 个文件 / 字节预算，剩下的下一轮继续。"""
        for session_id in ("a", "b", "c"):
            _seed_large(store, session_id)
            store.archive(session_id)

        assert store.compress_archived(limit=2) == 2
        assert store.compress_archived(limit=2) == 1
        assert store.compress_archived(limit=2) == 0
        assert store.compress_archived(limit=0) == 0

        # 字节预算：把预算设为 1 字节，一轮只能吃下第一个文件。
        monkeypatch.setattr("wing.store.file._COMPRESS_BYTE_BUDGET", 1)
        _seed_large(store, "d")
        _seed_large(store, "e")
        store.archive("d")
        store.archive("e")
        assert store.compress_archived(limit=10) == 1
        assert store.compress_archived(limit=10) == 1
        assert store.compress_archived(limit=10) == 0

    def test_compress_is_noop_without_archive_dir(self, tmp_path: Path) -> None:
        """没有归档区（没有归档过任何会话）→ 0，且不创造归档目录。"""
        store = FileSessionStore(tmp_path / "fresh")
        assert store.compress_archived() == 0
        assert not (tmp_path / "fresh" / ".archive").exists()

    def test_validation_failure_keeps_plain_untouched(
        self, root: Path, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """校验不过（解压字节数不符 / 读不动）→ 只删 tmp，plain 原样保留。"""
        import wing.store.file as file_store

        _seed_large(store, "size-mismatch")
        _seed_large(store, "unreadable")
        store.archive("size-mismatch")
        store.archive("unreadable")
        real = file_store._decompressed_size

        def _fake(path: Path) -> int:
            if "size-mismatch" in str(path):
                return 1  # 解压字节数对不上原始 plain 的 st_size
            if "unreadable" in str(path):
                raise EOFError("truncated gzip stream")
            return real(path)

        monkeypatch.setattr(file_store, "_decompressed_size", _fake)

        assert store.compress_archived() == 0
        for session_id in ("size-mismatch", "unreadable"):
            archived = _archived_dir(root, session_id)
            assert (archived / "history.jsonl").exists()
            assert not (archived / "history.jsonl.gz").exists()
            assert not (archived / "history.jsonl.tmp").exists()

    def test_io_failure_on_one_session_does_not_stop_the_round(
        self, root: Path, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """一条会话 I/O 失败（并发 unarchive / 写不动）→ 跳过它、其余照压。"""
        import wing.store.file as file_store

        for session_id in ("gone", "ok"):
            _seed_large(store, session_id)
            store.archive(session_id)
        real = file_store._write_gzip

        def _fake(target: Path, source: Path) -> None:
            if "gone" in str(target):
                raise FileNotFoundError("session dir vanished")
            real(target, source)

        monkeypatch.setattr(file_store, "_write_gzip", _fake)

        assert store.compress_archived() == 1
        assert (_archived_dir(root, "gone") / "history.jsonl").exists()
        assert not (_archived_dir(root, "gone") / "history.jsonl.gz").exists()
        assert (_archived_dir(root, "ok") / "history.jsonl.gz").exists()

        # 下一轮重试 gone：这次它写得动了，照常压掉。
        monkeypatch.setattr(file_store, "_write_gzip", real)
        assert store.compress_archived() == 1
        assert (_archived_dir(root, "gone") / "history.jsonl.gz").exists()
        assert not (_archived_dir(root, "gone") / "history.jsonl").exists()
        assert store.compress_archived() == 0

    def test_restore_does_not_wait_for_a_compress_in_progress(
        self, root: Path, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """恢复不等一份 history 的压缩：写 tmp + 校验在锁外（[S] 判据）。

        压缩的耗时部分（gzip + 全量解压校验）与文件大小成正比；把它放在锁外，
        事件循环上的 ``unarchive`` 等锁的时间就恒为微秒级。
        """
        import wing.store.file as file_store

        _seed_large(store, "s1")
        before = _history_bytes(root)
        store.archive("s1")

        entered = threading.Event()
        release = threading.Event()
        real_write = file_store._write_gzip

        def slow_write_gzip(target: Path, source: Path) -> None:
            entered.set()
            release.wait(timeout=10)
            real_write(target, source)

        monkeypatch.setattr(file_store, "_write_gzip", slow_write_gzip)
        compressed: list[int] = []
        worker = threading.Thread(
            target=lambda: compressed.append(store.compress_archived())
        )
        worker.start()
        assert entered.wait(timeout=10)

        # 压缩卡在锁外（写 tmp）：恢复必须立刻完成，不等这份 history 压完。
        store.unarchive("s1")
        live = root / "s1"
        assert (live / "history.jsonl").read_bytes() == before
        assert not (live / "history.jsonl.gz").exists()

        release.set()
        worker.join(timeout=10)
        # 压缩线程醒来发现会话已被搬走 → 跳过（旧路径打不开，按 I/O 失败跳过）。
        assert compressed == [0]
        assert (live / "history.jsonl").read_bytes() == before

    def test_crashed_dual_form_is_healed_when_the_gz_matches(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """压缩在 replace 与「删 plain」之间崩掉 → 下一轮校验一致就删 plain（自愈）。"""
        _seed_large(store, "s1")
        before = _history_bytes(root)
        store.archive("s1")
        assert store.compress_archived() == 1
        archived = _archived_dir(root, "s1")
        # 复现崩溃残留：两份都在，且 .gz 与原 plain 逐字节相同。
        (archived / "history.jsonl").write_bytes(before)

        assert store.compress_archived() == 0

        assert not (archived / "history.jsonl").exists()
        assert gzip.decompress((archived / "history.jsonl.gz").read_bytes()) == before

    def test_dual_form_with_foreign_gz_keeps_plain(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """两形态并存但内容不同（手工拷入的无关 ``.gz``）→ 不动 plain。"""
        _seed_large(store, "s1")
        before = _history_bytes(root)
        store.archive("s1")
        archived = _archived_dir(root, "s1")
        (archived / "history.jsonl.gz").write_bytes(
            gzip.compress(b'{"role": "user", "content": "stale"}\n')
        )

        assert store.compress_archived() == 0

        assert (archived / "history.jsonl").read_bytes() == before
        assert (archived / "history.jsonl.gz").exists()

    def test_plain_wins_when_both_forms_exist(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """两形态并存（压缩中崩溃的窗口）→ 读 plain（它是唯一事实源）。"""
        _seed(store, "s1")
        before = [r for r in store.open_log("s1").iter_all()]
        store.archive("s1")
        archived = _archived_dir(root, "s1")
        (archived / "history.jsonl.gz").write_bytes(
            gzip.compress(b'{"role": "user", "content": "stale"}\n')
        )

        assert list(FileMessageLog(archived).iter_all()) == before

    def test_tmp_file_is_not_session_content(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """``history.jsonl.tmp`` 不算内容：exists / 归档准入 / 读路径 / 收编都不认。"""
        # live 区：只有 tmp 的目录不是会话。
        store.claim_session_id("s2")
        (root / "s2" / "history.jsonl.tmp").write_bytes(b'{"role": "user"}\n')
        assert store.exists("s2") is False
        assert store.has_archivable_content("s2") is False

        # 归档区：只有 tmp 的目录不被收编、也不产出记录。
        ghost = _archived_dir(root, "ghost")
        ghost.mkdir(parents=True)
        (ghost / "history.jsonl.tmp").write_bytes(b'{"role": "user"}\n')
        assert store._has_session_content(ghost, SessionMetadata()) is False
        assert store.list_archived() == []
        assert list(FileMessageLog(ghost).iter_all()) == []

    def test_exists_and_archivable_content_accept_gz(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """``exists`` / ``has_archivable_content`` 认 ``.gz``（第二个精确名字）。"""
        session_dir = root / "s3"
        session_dir.mkdir(parents=True)
        (session_dir / "history.jsonl.gz").write_bytes(
            gzip.compress(b'{"role": "user", "content": "hi"}\n')
        )

        assert store.exists("s3") is True
        assert store.has_archivable_content("s3") is True
        assert store.read_summary("s3") is not None

    def test_archivable_content_accepts_compressed_archive_dir(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """归档索引重建的准入判据认压缩形态（无 metadata 的压缩归档仍可列出）。"""
        _seed_large(store, "s1")
        store.archive("s1")
        assert store.compress_archived() == 1
        (root / ".archive" / "index.json").unlink()

        entries = store.list_archived()

        assert [e.id for e in entries] == ["s1"]
        assert entries[0].name == "hello"

    def test_unarchive_restores_compressed_history_byte_for_byte(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """``.gz`` → unarchive：live 是 plain、逐字节一致，且能继续 append。"""
        _seed_large(store, "s1", name="my session")
        before = _history_bytes(root)
        store.archive("s1")
        assert store.compress_archived() == 1

        store.unarchive("s1")

        live = root / "s1"
        assert (live / "history.jsonl").read_bytes() == before
        assert not (live / "history.jsonl.gz").exists()
        assert not (live / "history.jsonl.tmp").exists()
        # 恢复后照常追加（live 区的尾部恢复契约不受影响）。
        store.open_log("s1").append(
            [{"role": "user", "content": "after", "uuid": "u3"}]
        )
        assert [r["content"] for r in store.open_log("s1").iter_all()][-1] == "after"

    def test_unarchive_prefers_plain_and_cleans_leftovers(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """plain 与 ``.gz`` 与 ``.tmp`` 都在（崩溃残留）→ plain 胜出，顺手清垃圾。"""
        _seed_large(store, "s1")
        before = _history_bytes(root)
        store.archive("s1")
        archived = _archived_dir(root, "s1")
        (archived / "history.jsonl.gz").write_bytes(
            gzip.compress(b'{"role": "user", "content": "stale"}\n')
        )
        (archived / "history.jsonl.tmp").write_bytes(b"half written")

        store.unarchive("s1")

        live = root / "s1"
        assert (live / "history.jsonl").read_bytes() == before
        assert not (live / "history.jsonl.gz").exists()
        assert not (live / "history.jsonl.tmp").exists()

    def test_unarchive_cleans_job_tmp_left_in_archive(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """压缩 job / 上一次崩溃留下的中间文件跟着目录搬进 live 区 → 顺手清掉。"""
        _seed(store, "s1")
        store.archive("s1")
        archived = _archived_dir(root, "s1")
        (archived / "history.jsonl.tmp").write_bytes(b"partial")
        (archived / "history.jsonl.tmp.99999.99999").write_bytes(b"crashed unpack")

        store.unarchive("s1")

        live = root / "s1"
        assert (live / "history.jsonl").exists()
        assert not (live / "history.jsonl.tmp").exists()
        assert not (live / "history.jsonl.tmp.99999.99999").exists()

    def test_unarchive_refuses_corrupt_gz_without_half_restore(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """坏 ``.gz`` → 不半恢复：目录留在归档区，live 区不出现，错误抛给调用方。"""
        _seed_large(store, "s1", name="my session")
        store.archive("s1")
        archived = _archived_dir(root, "s1")
        gz = archived / "history.jsonl.gz"
        gz.write_bytes(gzip.compress((archived / "history.jsonl").read_bytes())[:20])
        (archived / "history.jsonl").unlink()

        with pytest.raises(ArchiveCorrupt):
            store.unarchive("s1")

        assert store.is_archived("s1") is True
        assert not (root / "s1").exists()
        assert gz.exists()
        assert not (archived / "history.jsonl").exists()
        assert not (archived / "history.jsonl.tmp").exists()

    def test_unarchive_waits_for_the_compress_in_flight(
        self, root: Path, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """压缩 job（线程）持锁时 unarchive 必须等——否则会丢数据（红线）。

        没有互斥时的丢法：压缩 `os.replace(tmp→.gz)` 之后、`plain.unlink()` 之前，
        unarchive 走「plain 已在 → 删残留 .gz」分支删掉刚生成的 `.gz`，压缩线程再
        删掉 plain → 目录里两份 history 都没了，恢复却仍返回成功。
        """
        import wing.store.file as file_store

        _seed_large(store, "s1")
        before = _history_bytes(root)
        store.archive("s1")

        entered = threading.Event()
        release = threading.Event()
        real_fsync_dir = file_store._fsync_dir
        calls = {"n": 0}

        def slow_fsync_dir(path: Path) -> None:
            calls["n"] += 1
            if calls["n"] == 1:  # replace 之后、plain.unlink() 之前
                entered.set()
                release.wait(timeout=10)
            real_fsync_dir(path)

        monkeypatch.setattr(file_store, "_fsync_dir", slow_fsync_dir)
        compressed: list[int] = []
        worker = threading.Thread(
            target=lambda: compressed.append(store.compress_archived())
        )
        worker.start()
        assert entered.wait(timeout=10)

        restored: list[bool] = []
        restorer = threading.Thread(
            target=lambda: (store.unarchive("s1"), restored.append(True))
        )
        restorer.start()
        time.sleep(0.2)
        assert restorer.is_alive(), "unarchive 必须在归档目录的互斥锁上等待压缩"

        release.set()
        worker.join(timeout=10)
        restorer.join(timeout=10)

        assert compressed == [1]
        assert restored == [True]
        assert (root / "s1" / "history.jsonl").read_bytes() == before
        assert not (root / "s1" / "history.jsonl.gz").exists()
        assert not (root / "s1" / "history.jsonl.tmp").exists()

    def test_compress_cannot_interleave_with_a_restore(
        self, root: Path, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """unarchive 持锁时压缩线程不得插手——否则 live 区会出现 ``.gz``（红线）。"""
        import wing.store.file as file_store

        _seed_large(store, "s1")
        before = _history_bytes(root)
        store.archive("s1")
        assert store.compress_archived() == 1

        entered = threading.Event()
        release = threading.Event()
        real_discard = file_store._discard
        paused = {"done": False}

        def slow_discard(path: Path) -> None:
            real_discard(path)
            if path.name == "history.jsonl.gz" and not paused["done"]:
                paused["done"] = True
                entered.set()
                release.wait(timeout=10)

        monkeypatch.setattr(file_store, "_discard", slow_discard)
        restorer = threading.Thread(target=lambda: store.unarchive("s1"))
        restorer.start()
        assert entered.wait(timeout=10)

        compressed: list[int] = []
        worker = threading.Thread(
            target=lambda: compressed.append(store.compress_archived())
        )
        worker.start()
        time.sleep(0.2)
        assert worker.is_alive(), "压缩必须在归档目录的互斥锁上等待 unarchive"

        release.set()
        restorer.join(timeout=10)
        worker.join(timeout=10)

        assert compressed == [0], "恢复中的会话不该被重新压成 .gz"
        live = root / "s1"
        assert (live / "history.jsonl").read_bytes() == before
        assert not (live / "history.jsonl.gz").exists()

    def test_rebuild_after_full_compression_keeps_titles(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """全部压缩后删索引 → 重建的 name 与压缩前**逐条一致**（含标题回退）。"""
        _seed_large(store, "s1")  # 无名：标题要走 .gz 的标题回退
        _seed_large(store, "s2", name="Title Two")
        store.archive("s1")
        store.archive("s2")
        before = {e.id: e.name for e in store.list_archived()}
        assert before == {"s1": "hello", "s2": "Title Two"}

        assert store.compress_archived() == 2
        (root / ".archive" / "index.json").unlink()
        after = {e.id: e.name for e in store.list_archived()}

        assert after == before

    def test_corrupt_gz_entry_does_not_break_the_listing(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """一条截断的 ``.gz`` 不影响其余条目（重建路径）：它降级为无标题。"""
        _seed_large(store, "good")
        _seed_large(store, "bad")
        store.archive("good")
        store.archive("bad")
        assert store.compress_archived() == 2
        gz = _archived_dir(root, "bad") / "history.jsonl.gz"
        gz.write_bytes(gz.read_bytes()[:12])
        (root / ".archive" / "index.json").unlink()

        entries = {e.id: e.name for e in store.list_archived()}

        assert entries == {"good": "hello", "bad": None}

    def test_corrupt_gz_entry_does_not_break_the_adopt_path(
        self, root: Path, store: FileSessionStore
    ) -> None:
        """索引还在、坏条目由收编路径被看见时同样不炸（含已有索引的列表）。"""
        _seed(store, "s1", name="kept")
        store.archive("s1")
        bad = _archived_dir(root, "bad")
        bad.mkdir(parents=True)
        (bad / "history.jsonl.gz").write_bytes(gzip.compress(b'{"a": 1}\n')[:12])

        entries = {e.id: e.name for e in store.list_archived()}

        assert entries == {"s1": "kept", "bad": None}


class TestMemoryStoreHasNoArchive:
    def test_capability_flag_and_methods(self) -> None:
        memory = MemorySessionStore()
        assert memory.archivable is False
        assert memory.is_archived("s1") is False
        assert memory.resolve_archived_id("s1") is None
        with pytest.raises(NotImplementedError):
            memory.archive("s1")
        with pytest.raises(NotImplementedError):
            memory.unarchive("s1")
        with pytest.raises(NotImplementedError):
            memory.list_archived()
        # 冷存储压缩的默认实现是 no-op（memory 后端没有冷存储可压）。
        assert memory.compress_archived() == 0

    def test_archived_session_model_roundtrip(self) -> None:
        """条目模型容忍未知字段（前向兼容：新版本写的索引旧版本能读）。"""
        entry = ArchivedSession.model_validate(
            {"id": "s1", "future_field": 1, "tags": ["pin"]}
        )
        assert entry.id == "s1"
        assert entry.tags == ["pin"]
