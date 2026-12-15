"""文件后端 metadata 解析缓存的单元测试。

``FileSessionStore._load_metadata_at`` 把 ``json.loads`` 的结果按
``(mtime_ns, size, ino)`` 缓存（**键 = 会话目录**），每次调用仍
``model_validate`` 出一个新对象。这里钉住四组不变量：

1. **读路径不重复解析**——同一份文件第二次调用不再 ``json.loads``（351 个会话
   全量 list 的大头就是重读「与上一次逐字节相同」的文件）；
2. **缓存里不交出模型对象**——调用方拿到的对象随便原地改，下一次读仍是盘上的
   值（写穿在结构上不可能）；
3. **失效**——写路径显式失效（``save_metadata``，含失败路径）、``mtime_ns +
   size + ino`` 三元组兜底外部改写、目录被删 / 被归档 rename 后条目被清；
4. **降级照旧**——损坏 / 缺失 / 读不动都不抛，且坏文件不入缓存（每次重解析 +
   重告警）。

性能口径不进断言（时间断言在负载机上会假红）：``json.loads`` 的**次数**用计数
替身钉，不测时间。
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import threading
from pathlib import Path
from types import ModuleType
from typing import Any

import pytest

from wing.store import FileSessionStore, SessionMetadata, TagMeta
from wing.store import file as file_module


def _sid(label: str) -> str:
    """测试用 session id（稳定、唯一、合规的存储键形态）。"""
    digest = hashlib.md5(label.encode()).hexdigest()[:8]
    return f"20250101-000000-{digest}"


class _CountingJson:
    """``json`` 模块的计数替身：只数 ``loads`` 次数，其余属性原样转发。"""

    def __init__(self, real: ModuleType) -> None:
        self._real = real
        self.loads_calls = 0

    def loads(self, *args: Any, **kwargs: Any) -> Any:
        self.loads_calls += 1
        return self._real.loads(*args, **kwargs)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._real, name)


@pytest.fixture
def store(tmp_path: Path) -> FileSessionStore:
    return FileSessionStore(tmp_path / "sessions")


def _write_metadata_raw(store: FileSessionStore, session_id: str, text: str) -> Path:
    """直接写盘（绕过 ``save_metadata``）：模拟外部写入 / 手工改坏的文件。"""
    directory = store._root / session_id
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / "metadata.json"
    path.write_text(text, encoding="utf-8")
    return path


def _write_metadata(store: FileSessionStore, session_id: str, **record: Any) -> Path:
    return _write_metadata_raw(store, session_id, json.dumps(record))


def _loaded_name(store: FileSessionStore, session_id: str) -> str | None:
    """读回 metadata 的 ``session_name``（缺文件即断言失败，不做 Optional 传播）。"""
    metadata = store.load_metadata(session_id)
    assert metadata is not None
    return metadata.session_name


class TestParsedDictCache:
    """读路径每次 ``model_validate`` 出新对象，解析结果按 stat 键复用。"""

    def test_read_summary_reuses_parsed_dict(
        self, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ):
        """同一 session 连续两次 ``read_summary`` 只 ``json.loads`` 一次。"""
        sid = _sid("hit")
        _write_metadata(store, sid, session_name="cached")
        counting = _CountingJson(json)
        monkeypatch.setattr(file_module, "json", counting)

        first = store.read_summary(sid)
        second = store.read_summary(sid)

        assert first is not None and second is not None
        assert first.metadata.session_name == "cached"
        assert second.metadata.session_name == "cached"
        assert counting.loads_calls == 1

    def test_cached_metadata_is_a_fresh_object_each_time(self, store: FileSessionStore):
        """改从缓存取到的 metadata → 再 load 仍是盘上的值（缓存里没有模型对象）。"""
        sid = _sid("fresh")
        store.save_metadata(
            sid,
            SessionMetadata(
                session_name="n",
                tags=["pin"],
                tag_meta={"pin": TagMeta(added_at="2026-01-01T00:00:00")},
            ),
        )

        first = store.load_metadata(sid)
        assert first is not None
        assert first.tags is not None and first.tag_meta is not None
        first.session_name = "mutated"
        first.tags.append("crew")
        first.tag_meta["pin"].added_at = "2030-01-01T00:00:00"
        first.tag_meta["crew"] = TagMeta(added_at="2030-01-01T00:00:00")

        again = store.load_metadata(sid)
        assert again is not None
        assert again is not first
        assert again.session_name == "n"
        assert again.tags == ["pin"]
        assert list(again.tag_meta or {}) == ["pin"]
        assert (again.tag_meta or {})["pin"].added_at == "2026-01-01T00:00:00"


class TestInvalidation:
    """失效：写路径显式失效 + stat 三元组兜底 + 目录消失。"""

    def test_external_rewrite_is_seen(self, store: FileSessionStore):
        """外部改写（mtime / size 变）→ 下一次读解析新内容。"""
        sid = _sid("rewrite")
        _write_metadata(store, sid, session_name="before")
        assert _loaded_name(store, sid) == "before"

        _write_metadata(store, sid, session_name="after-longer")
        assert _loaded_name(store, sid) == "after-longer"

    def test_save_metadata_invalidates_even_with_unchanged_stat_key(
        self, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ):
        """同进程写后立刻读：三元组**完全没变**也拿到新值（写路径显式失效）。

        判据：把「靠 stat 键兜底」这条路堵死——同长度内容 + 原地覆盖（inode 不变）
        + mtime 回拨到写前的纳秒值，只有写路径的 ``pop`` 能让下一次读看到新值。
        """
        sid = _sid("same-key")
        store.save_metadata(sid, SessionMetadata(session_name="aaa"))
        path = store._root / sid / "metadata.json"
        before = path.stat()
        assert _loaded_name(store, sid) == "aaa"

        def _in_place(target: Path, data: Any) -> None:
            Path(target).write_text(json.dumps(data), encoding="utf-8")

        monkeypatch.setattr(file_module, "atomic_write_json", _in_place)
        store.save_metadata(sid, SessionMetadata(session_name="bbb"))
        os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))

        after = path.stat()
        assert (after.st_mtime_ns, after.st_size, after.st_ino) == (
            before.st_mtime_ns,
            before.st_size,
            before.st_ino,
        )
        assert _loaded_name(store, sid) == "bbb"

    def test_failed_save_still_invalidates(
        self, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ):
        """写失败路径也失效：抛错时盘上内容未知，缓存不能再供旧值。"""
        sid = _sid("fail")
        store.save_metadata(sid, SessionMetadata(session_name="aaa"))
        assert _loaded_name(store, sid) == "aaa"

        counting = _CountingJson(json)
        monkeypatch.setattr(file_module, "json", counting)

        def _boom(target: Path, data: Any) -> None:
            raise OSError("no space left on device")

        monkeypatch.setattr(file_module, "atomic_write_json", _boom)
        with pytest.raises(OSError):
            store.save_metadata(sid, SessionMetadata(session_name="bbb"))

        # 缓存条目已被丢弃 → 下一次读重新解析（盘上仍是 aaa）
        assert _loaded_name(store, sid) == "aaa"
        assert counting.loads_calls == 1

    def test_removed_dir_drops_entry(self, store: FileSessionStore):
        """会话目录被删 / 被归档 rename 走 → 旧路径条目被清，读回 None。"""
        sid = _sid("gone")
        store.save_metadata(sid, SessionMetadata(session_name="gone"))
        assert store.load_metadata(sid) is not None
        live_dir = store._root / sid
        assert live_dir in store._metadata_cache

        store.archive(sid)  # os.rename(live → .archive/<id>)

        assert store.load_metadata(sid) is None
        assert live_dir not in store._metadata_cache
        # 归档区读的是同一个函数、另一条目录键
        archived = store.load_archived_metadata(sid)
        assert archived is not None and archived.session_name == "gone"


class TestCorruptedMetadata:
    """坏文件 / 读不动：降级语义照旧，且坏文件不进缓存。"""

    def test_corrupted_json_is_not_cached(
        self,
        store: FileSessionStore,
        wing_warnings: list[str],
        monkeypatch: pytest.MonkeyPatch,
    ):
        """JSON 解析失败：每次调用各自一条 WARNING + 空对象（不入缓存）。"""
        sid = _sid("corrupt")
        _write_metadata_raw(store, sid, "{not json")
        counting = _CountingJson(json)
        monkeypatch.setattr(file_module, "json", counting)

        assert store.load_metadata(sid) == SessionMetadata()
        assert store.load_metadata(sid) == SessionMetadata()

        assert counting.loads_calls == 2
        assert len([m for m in wing_warnings if "Corrupted metadata.json" in m]) == 2

    def test_schema_mismatch_is_not_cached(
        self,
        store: FileSessionStore,
        wing_warnings: list[str],
        monkeypatch: pytest.MonkeyPatch,
    ):
        """能 json.loads 但过不了 schema：同一条降级，刚入表的条目要被清掉。"""
        sid = _sid("bad-schema")
        _write_metadata(store, sid, session_name="x", creation="not-a-creation-object")
        counting = _CountingJson(json)
        monkeypatch.setattr(file_module, "json", counting)

        assert store.load_metadata(sid) == SessionMetadata()
        assert store.load_metadata(sid) == SessionMetadata()

        assert counting.loads_calls == 2
        assert len([m for m in wing_warnings if "Corrupted metadata.json" in m]) == 2

    def test_stat_failure_returns_none_without_warning(
        self,
        store: FileSessionStore,
        wing_warnings: list[str],
        monkeypatch: pytest.MonkeyPatch,
    ):
        """``stat`` 失败 → None（与旧的 ``path.exists()`` 同一出口）且不告警。"""
        sid = _sid("stat-fail")
        store.save_metadata(sid, SessionMetadata(session_name="x"))
        real_stat = Path.stat

        def _deny(self: Path, *args: Any, **kwargs: Any) -> os.stat_result:
            if self.name == "metadata.json":
                raise PermissionError("denied")
            return real_stat(self, *args, **kwargs)

        monkeypatch.setattr(Path, "stat", _deny)

        assert store.load_metadata(sid) is None
        assert wing_warnings == []

    def test_read_failure_after_stat_still_degrades(
        self,
        store: FileSessionStore,
        wing_warnings: list[str],
        monkeypatch: pytest.MonkeyPatch,
    ):
        """stat 成功但读不动：仍走损坏降级（不是未捕获异常）。"""
        sid = _sid("read-fail")
        store.save_metadata(sid, SessionMetadata(session_name="x"))

        def _deny(self: Path, *args: Any, **kwargs: Any) -> str:
            raise PermissionError("denied")

        monkeypatch.setattr(Path, "read_text", _deny)

        assert store.load_metadata(sid) == SessionMetadata()
        assert any("Corrupted metadata.json" in m for m in wing_warnings)


class TestBoundedCache:
    """缓存有界：live 命名空间按本轮扫到的目录裁剪，总数另有插入点的硬上界。"""

    def test_list_summaries_drops_live_entries_whose_dir_is_gone(
        self, store: FileSessionStore
    ):
        """live 命名空间按本轮扫到的目录裁剪：已经不在的目录条目被清掉。"""
        kept = _sid("kept")
        gone = _sid("gone")
        for sid in (kept, gone):
            _write_metadata(store, sid, session_name=sid)
            store.load_metadata(sid)  # 入缓存
        gone_dir = store._root / gone
        assert gone_dir in store._metadata_cache

        shutil.rmtree(gone_dir)  # 目录被手工删掉（list_summaries 不会碰它）

        assert [s.id for s in store.list_summaries()] == [kept]
        assert gone_dir not in store._metadata_cache
        assert store._root / kept in store._metadata_cache

    def test_list_summaries_keeps_archive_entries(self, store: FileSessionStore):
        """归档区条目不在 live 扫描的 ``seen`` 里——裁剪不能把它们一并清掉。

        归档列表 / 启动回填（``backfill_catalog``）逐条读归档 metadata：每轮 live
        列表都把它们清空的话，归档侧每次都要重读重解析。
        """
        live = _sid("live")
        archived = _sid("archived")
        store.save_metadata(live, SessionMetadata(session_name=live))
        store.save_metadata(archived, SessionMetadata(session_name=archived))
        store.archive(archived)
        archived_dir = store._root / ".archive" / archived
        store.load_archived_metadata(archived)
        assert archived_dir in store._metadata_cache

        summaries = store.list_summaries()

        assert [s.id for s in summaries] == [live]
        assert store._root / live in store._metadata_cache
        assert archived_dir in store._metadata_cache

    def test_cache_is_capped_at_insert(
        self, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ):
        """硬上界在**插入点**兜：只放不裁的读者（单条 ``load_metadata``）也有界。

        归档元数据读的正是这条路（``load_archived_metadata`` 逐条读），而它们永远
        不在 live 扫描的 ``seen`` 里——上界只有插入点能约束。
        """
        monkeypatch.setattr(FileSessionStore, "_METADATA_CACHE_MAX", 2)
        ids = [_sid(f"cap-{i}") for i in range(5)]
        for sid in ids:
            _write_metadata(store, sid, session_name=sid)

        # 只有 load_metadata（没有任何 list_summaries 触发裁剪）
        names = [_loaded_name(store, sid) for sid in ids]

        assert names == ids
        assert len(store._metadata_cache) == 2

    def test_cap_keeps_the_most_recent_entries(
        self, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ):
        """淘汰的是最早插入的条目，刚写入的不会被自己挤掉。"""
        monkeypatch.setattr(FileSessionStore, "_METADATA_CACHE_MAX", 2)
        ids = [_sid(f"fifo-{i}") for i in range(3)]
        for sid in ids:
            _write_metadata(store, sid, session_name=sid)
            store.load_metadata(sid)

        assert set(store._metadata_cache) == {store._root / sid for sid in ids[1:]}

    def test_concurrent_list_summaries_is_safe(
        self, store: FileSessionStore, monkeypatch: pytest.MonkeyPatch
    ):
        """并发冒烟：两个线程同时扫 + 一个线程写失效，不抛 dict 迭代错误。

        没有锁 / 快照裁剪的话，一边 ``list(cache)`` 一边被别的线程 ``pop`` 就会
        ``dictionary changed size during iteration``。
        """
        monkeypatch.setattr(FileSessionStore, "_METADATA_CACHE_MAX", 4)
        ids = [_sid(f"race-{i}") for i in range(8)]
        for sid in ids:
            _write_metadata(store, sid, session_name=sid)

        errors: list[BaseException] = []
        barrier = threading.Barrier(3)

        def _scan() -> None:
            try:
                barrier.wait(timeout=10)
                for _ in range(25):
                    store.list_summaries()
            except BaseException as exc:  # noqa: BLE001 — 记录后统一断言
                errors.append(exc)

        def _write() -> None:
            try:
                barrier.wait(timeout=10)
                for i in range(25):
                    store.save_metadata(
                        ids[i % len(ids)],
                        SessionMetadata(session_name=f"w{i}"),
                    )
            except BaseException as exc:  # noqa: BLE001 — 记录后统一断言
                errors.append(exc)

        threads = [
            threading.Thread(target=_scan),
            threading.Thread(target=_scan),
            threading.Thread(target=_write),
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=30)

        assert errors == []
