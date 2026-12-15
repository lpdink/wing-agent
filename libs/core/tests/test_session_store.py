"""SessionStore 与 MessageLog 的单元测试：file / memory 两个后端。"""

from __future__ import annotations

import hashlib
import io
import json
import uuid
from pathlib import Path
from typing import Any

import pytest

from wing.store import (
    FileSessionStore,
    MemorySessionStore,
    SessionMetadata,
    SessionStore,
)
from wing.store.records import IMAGE_ONLY_TITLE


class _CountingRaw(io.FileIO):
    """raw 层计数：``write`` 每被调用一次 = 一次 write 系统调用。

    数 buffered 层（``BufferedWriter.write`` 被调几次）对「一批到底提交了几次」
    不敏感——逐条写 400 次、一批一次写 1 次，看着红绿分明，但一个把 8 KB 拆成
    两段提交的写法同样能糊过去。数 raw 层量的才是盘上真发生的事。
    """

    def __init__(self, *args, **kwargs) -> None:
        super().__init__(*args, **kwargs)
        self.writes = 0

    def write(self, data) -> int:
        self.writes += 1
        return super().write(data)


class _CrashingRaw(io.FileIO):
    """第 N 次 raw write 上「进程被杀」——sticky：死了之后一次都不再写。

    sticky 是照 SIGKILL 来的：真实进程死后不会再有 ``with`` 退出时 ``close()``
    的 flush 补写，一次性注入会多算一块落盘、把「丢了多少」估乐观。

    ``SystemExit`` 绕开 ``except OSError`` 的回滚分支——SIGKILL 不会跑回滚。
    """

    def __init__(self, *args, crash_at: int, **kwargs) -> None:
        super().__init__(*args, **kwargs)
        self.crash_at = crash_at
        self.writes = 0
        self.dead = False

    def write(self, data) -> int:
        if self.dead:
            raise SystemExit("dead: no more writes")
        self.writes += 1
        if self.writes == self.crash_at:
            self.dead = True
            raise SystemExit("killed mid-batch")
        return super().write(data)


def _patch_open(monkeypatch, raw_factory) -> dict[str, Any]:
    """把 ``wing.store.file.open`` 换成返回 ``BufferedWriter(<raw>)`` 的工厂。

    注入点在 raw 层（``BufferedWriter`` 底下），``append`` 里的 ``open(hist, "ab")``
    走的是模块全局名——与 ENOSPC 那几条测试同一手法。
    """
    import wing.store.file as file_module

    real_open = open
    captured: dict[str, Any] = {}

    def fake_open(path, mode="r", *args, **kwargs):
        if str(path).endswith("history.jsonl") and "a" in mode:
            raw = raw_factory(str(path), mode)
            captured["raw"] = raw
            return io.BufferedWriter(raw)
        return real_open(path, mode, *args, **kwargs)

    monkeypatch.setattr(file_module, "open", fake_open, raising=False)
    return captured


def _chained_records(n: int) -> list[dict]:
    """n 条首尾相接的记录（每条 ~950 B）：一批远超 8 KB 缓冲。"""
    from wing.chain import TrackedList
    from wing.schema import Message

    out: list[dict] = []
    for i in range(n):
        message = Message(role="user", content=f"m{i} " + "x" * 900)
        message.uuid = str(uuid.uuid4())
        if out:
            message.parent_uuid = out[-1]["uuid"]
        out.append(TrackedList._to_record(message))
    return out


def _sid(label: str) -> str:
    """测试用 session id：稳定、唯一、契合后端生成的既定格式。

    存储层把 session id 当路径组件并校验格式（防路径穿越的最终防线）——
    'sid-1' 这类任意字符串不再是合法的存储键。
    """
    digest = hashlib.md5(label.encode()).hexdigest()[:8]
    return f"20250101-000000-{digest}"


@pytest.fixture(params=["file", "memory"])
def store(request: pytest.FixtureRequest, tmp_path: Path) -> SessionStore:
    if request.param == "file":
        return FileSessionStore(tmp_path / "sessions")
    return MemorySessionStore()


class TestMetadata:
    def test_roundtrip_full(self, store: SessionStore):
        meta = SessionMetadata(
            session_name="hello",
            workspace="/tmp/ws",
            last_interaction="2026-07-25T22:00:00",
            forked_from="20260101-000000-aaaaaaaa",
            template_name="coder",
            model_name="qwen3-max",
            provider_name="dashscope",
        )
        store.save_metadata(_sid("1"), meta)
        loaded = store.load_metadata(_sid("1"))
        assert loaded == meta

    def test_model_binding_roundtrip(self, store: SessionStore):
        """模型身份三元组 round-trip：id / provider / 调用名一并读回。"""
        store.save_metadata(
            _sid("model"),
            SessionMetadata(
                model_id="ds-flash", model_name="qwen3-max", provider_name="dashscope"
            ),
        )
        loaded = store.load_metadata(_sid("model"))
        assert loaded is not None
        assert loaded.model_id == "ds-flash"
        assert loaded.model_name == "qwen3-max"
        assert loaded.provider_name == "dashscope"

    def test_half_written_model_binding_kept_as_is(self, store: SessionStore):
        """半写记录原样存取（「单字段视为无记录」是读取侧语义，非存储侧）。"""
        store.save_metadata(_sid("half"), SessionMetadata(model_name="qwen3-max"))
        loaded = store.load_metadata(_sid("half"))
        assert loaded is not None
        assert loaded.model_name == "qwen3-max"
        assert loaded.provider_name is None

    def test_load_missing_returns_none(self, store: SessionStore):
        assert store.load_metadata(_sid("no-such")) is None

    def test_save_empty_is_no_record(self, store: SessionStore):
        store.save_metadata(_sid("2"), SessionMetadata())
        assert store.load_metadata(_sid("2")) is None

    def test_partial_fields(self, store: SessionStore):
        store.save_metadata(_sid("3"), SessionMetadata(workspace="/tmp/ws"))
        loaded = store.load_metadata(_sid("3"))
        assert loaded is not None
        assert loaded.workspace == "/tmp/ws"
        assert loaded.session_name is None
        assert loaded.forked_from is None
        assert loaded.model_name is None
        assert loaded.provider_name is None


class TestFileEdges:
    """文件后端专属：未知字段忽略与损坏文件降级。"""

    def test_metadata_unknown_fields_ignored(self, tmp_path: Path):
        root = tmp_path / "sessions"
        sid = "20260101-000000-aaaaaaaa"
        session_dir = root / sid
        session_dir.mkdir(parents=True)
        (session_dir / "metadata.json").write_text(
            json.dumps({"workspace": "/old/ws", "some_future_field": 42}),
            encoding="utf-8",
        )
        store = FileSessionStore(root)
        loaded = store.load_metadata(sid)
        assert loaded is not None
        assert loaded.workspace == "/old/ws"
        assert loaded.session_name is None

    def test_corrupted_metadata_returns_empty(self, tmp_path: Path):
        root = tmp_path / "sessions"
        session_dir = root / _sid("bad")
        session_dir.mkdir(parents=True)
        (session_dir / "metadata.json").write_text("{not json", encoding="utf-8")
        store = FileSessionStore(root)
        loaded = store.load_metadata(_sid("bad"))
        assert loaded == SessionMetadata()


class TestMessageLog:
    def test_append_load_order(self, store: SessionStore):
        log = store.open_log(_sid("log"))
        records = [
            {"role": "user", "content": f"m{i}", "uuid": f"u{i}"} for i in range(5)
        ]
        log.append(records[:2])
        log.append(records[2:])
        assert list(log.iter_all()) == records

    def test_append_empty_is_nop(self, store: SessionStore):
        log = store.open_log(_sid("empty"))
        log.append([])
        assert list(log.iter_all()) == []

    def test_open_log_same_handle_content(self, store: SessionStore):
        log1 = store.open_log(_sid("shared"))
        log1.append([{"role": "user", "content": "x"}])
        log2 = store.open_log(_sid("shared"))
        assert len(list(log2.iter_all())) == 1


class TestFileLogStreaming:
    """file 后端的流式读契约（加载路径据此把 MiB 级历史的装载峰值降下来）。"""

    def test_iter_all_skips_blank_and_corrupted_lines(self, tmp_path: Path):
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path)
        log.append([{"role": "user", "content": "ok"}])
        hist = tmp_path / "history.jsonl"
        hist.write_text(
            hist.read_text(encoding="utf-8")
            + "\n{not json}\n"
            + json.dumps({"role": "assistant", "content": "tail"})
            + "\n",
            encoding="utf-8",
        )
        assert [r["content"] for r in log.iter_all()] == ["ok", "tail"]

    def test_iter_all_skips_non_dict_json(self, tmp_path: Path):
        """能解析但不是 dict 的行同样跳过——契约是"记录是 dict"。

        放行会让消费方在 ``record.get`` 上炸掉：fork 切片、标题回退
        （进而整个 session 列表接口）都直接吃这个契约。
        """
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path)
        log.append([{"role": "user", "content": "ok"}])
        hist = tmp_path / "history.jsonl"
        hist.write_text(
            hist.read_text(encoding="utf-8") + '123\n"abc"\n[1, 2]\n',
            encoding="utf-8",
        )
        assert [r["content"] for r in log.iter_all()] == ["ok"]

    def test_iter_all_parses_lazily(self, tmp_path: Path, monkeypatch):
        """取第一条只解析第一条——不得预读/物化整份文件。"""
        from types import SimpleNamespace

        import wing.store.file as file_module
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path)
        log.append([{"role": "user", "content": f"m{i}"} for i in range(5)])

        parsed = 0
        real_loads = json.loads

        def counting_loads(line: str, *args, **kwargs):
            nonlocal parsed
            parsed += 1
            return real_loads(line, *args, **kwargs)

        # 只替换本模块的 json 引用（全局 json 模块不被动）
        monkeypatch.setattr(file_module, "json", SimpleNamespace(loads=counting_loads))
        iterator = log.iter_all()
        assert next(iterator)["content"] == "m0"
        assert parsed == 1

    def test_append_serializes_before_writing(self, tmp_path: Path):
        """整批序列化/编码先于任何写入：失败不留半批、不创建文件。

        孤立代理字符（provider 响应的非法转义经 json.loads 原样产出）是
        现实入口：编码必须发生在 open 之前，否则 fork 的前缀批量追加会留下
        "有历史没 metadata"的幽灵会话。
        """
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path)
        log.append([{"role": "user", "content": "keep"}])
        before = (tmp_path / "history.jsonl").read_bytes()

        with pytest.raises(UnicodeEncodeError):
            log.append([{"role": "user", "content": "ok"}, {"content": "\ud800"}])

        assert (tmp_path / "history.jsonl").read_bytes() == before
        assert [r["content"] for r in log.iter_all()] == ["keep"]

    def test_failed_fsync_rolls_back_whole_append(self, tmp_path, monkeypatch):
        import os

        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path)
        log.append([{"role": "user", "content": "keep"}])
        before = (tmp_path / "history.jsonl").read_bytes()

        fsync = os.fsync

        def fail_fsync(fd):
            if os.fstat(fd).st_size > len(before):
                raise OSError("fsync failed after flush")
            fsync(fd)

        with monkeypatch.context() as patch:
            patch.setattr(os, "fsync", fail_fsync)
            with pytest.raises(OSError, match="fsync failed"):
                log.append([{"content": "first"}, {"content": "second"}])

        assert (tmp_path / "history.jsonl").read_bytes() == before
        log.append([{"content": "later"}])
        assert [record["content"] for record in log.iter_all()] == ["keep", "later"]

    def test_out_of_space_append_is_translated(self, tmp_path, monkeypatch):
        """写满磁盘：回滚成功 → OutOfSpaceError（网关回 507 disk_full）。

        与 `test_failed_fsync_rolls_back_whole_append` 同一个失败点，只是 errno 是
        ENOSPC：回滚把盘上那份半批截掉之后，剩下的失败面说的是「写不进去」而不是
        可重试的瞬时抖动。`filename` 是 history 的**目标**路径。
        """
        import errno
        import os

        from wing.common.fs import OutOfSpaceError
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path)
        log.append([{"role": "user", "content": "keep"}])
        before = (tmp_path / "history.jsonl").read_bytes()

        fsync = os.fsync

        def fail_fsync(fd):
            # 只在盘上真的多出字节时失败——回滚那一次 fsync 因此能成功。
            if os.fstat(fd).st_size > len(before):
                raise OSError(errno.ENOSPC, "No space left on device")
            fsync(fd)

        with monkeypatch.context() as patch:
            patch.setattr(os, "fsync", fail_fsync)
            with pytest.raises(OutOfSpaceError) as caught:
                log.append([{"content": "first"}, {"content": "second"}])

        assert caught.value.errno == errno.ENOSPC
        assert caught.value.filename == str(tmp_path / "history.jsonl")
        # 半批已回滚，尾部边界已清（不是 HistoryWriteUncertain 那条"结果未知"的路）
        assert (tmp_path / "history.jsonl").read_bytes() == before
        assert not log.requires_recovery()
        log.append([{"content": "later"}])
        assert [r["content"] for r in log.iter_all()] == ["keep", "later"]

    def test_out_of_space_when_creating_the_history_file_is_translated(
        self, tmp_path, monkeypatch
    ):
        """建目录 / 建文件本身也会满盘（新会话的第一次追加）——同一次翻译。

        这一步原来在 try 之外：ENOSPC 从 `open` 逃出去，网关回的还是纯文本 500。
        """
        import errno

        from wing.common.fs import OutOfSpaceError
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path / "session-dir")

        def boom(*_args, **_kwargs):
            raise OSError(errno.ENOSPC, "No space left on device")

        with monkeypatch.context() as patch:
            patch.setattr("wing.store.file.open", boom, raising=False)
            with pytest.raises(OutOfSpaceError) as caught:
                log.append([{"role": "user", "content": "x"}])

        assert caught.value.filename == str(tmp_path / "session-dir" / "history.jsonl")
        assert caught.value.errno == errno.ENOSPC
        # 什么都没写进去：没有尾部边界要恢复。
        assert not log.requires_recovery()

    def test_other_oserror_when_creating_the_history_file_is_not_translated(
        self, tmp_path, monkeypatch
    ):
        """同一处的其它 errno（权限 / 只读挂载）不冒充磁盘满。"""
        import errno

        from wing.common.fs import OutOfSpaceError
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path / "session-dir")

        def boom(*_args, **_kwargs):
            raise OSError(errno.EACCES, "Permission denied")

        with monkeypatch.context() as patch:
            patch.setattr("wing.store.file.open", boom, raising=False)
            with pytest.raises(OSError) as caught:
                log.append([{"role": "user", "content": "x"}])

        assert not isinstance(caught.value, OutOfSpaceError)
        assert caught.value.errno == errno.EACCES

    def test_full_disk_append_keeps_uncertain_outcome_but_names_the_cause(
        self, tmp_path, monkeypatch
    ):
        """**真满盘**的那条路：flush 失败 → 回滚的 flush 再失败 → HistoryWriteUncertain。

        与上一条（fsync 失败、回滚成功 → OutOfSpaceError/507）是两条不同的路：
        满盘时 `_restore_tail` 第一行 `f.flush()` 必然再 ENOSPC，于是结论是
        「写入结果未知」（盘上可能留了半批，要恢复——不发 507）。**盘满这个事实
        不能丢**：消息里点名 errno 与目标路径，计数器也记（write_uncertain + no_space）。
        """
        import errno

        import wing.store.file as file_module
        from wing.store import HistoryWriteUncertain
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path)
        log.append([{"role": "user", "content": "keep"}])
        hist = tmp_path / "history.jsonl"
        real_open = open

        class FullDisk:
            """写满的盘上的 history 文件：write 照进缓冲，flush 恒 ENOSPC（重试也一样）。"""

            def __init__(self, inner):
                self._inner = inner

            def write(self, data):
                return self._inner.write(data)

            def flush(self):
                raise OSError(errno.ENOSPC, "No space left on device")

            def fileno(self):
                return self._inner.fileno()

            def tell(self):
                return self._inner.tell()

            def __enter__(self):
                return self

            def __exit__(self, *_exc):
                self._inner.close()
                return False

        def fake_open(path, mode="r", *args, **kwargs):
            handle = real_open(path, mode, *args, **kwargs)
            if str(path).endswith("history.jsonl"):
                return FullDisk(handle)
            return handle

        with monkeypatch.context() as patch:
            patch.setattr(file_module, "open", fake_open, raising=False)
            with pytest.raises(HistoryWriteUncertain) as caught:
                log.append([{"role": "user", "content": "next"}])

        message = str(caught.value)
        assert "No space left on device" in message, message
        assert str(hist) in message, message
        # 「结果未知」的语义没变：尾部边界留着，读端只暴露已确认的前缀。
        assert log.requires_recovery()

    def test_tail_recovery_out_of_space_names_the_cause(self, tmp_path, monkeypatch):
        """续写前的尾部恢复自己也会满盘（`_restore_tail` 第一行是 `f.flush()`）。

        与「回滚失败」是相邻但不同的分支：语义仍是「先恢复再写」的
        HistoryWriteUncertain（不是 507），但盘满这个事实要留痕——消息里点名
        errno 与目标路径，盘上的边界不动（下一次还要重试恢复）。
        """
        import errno
        import os

        from wing.store import HistoryWriteUncertain
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path)
        log.append([{"role": "user", "content": "keep"}])
        hist = tmp_path / "history.jsonl"
        inode = hist.stat().st_ino
        real_fsync = os.fsync

        def fail_fsync(fd):
            if os.fstat(fd).st_ino == inode:
                raise OSError("history fsync failed")
            real_fsync(fd)

        def fail_truncate(*_args):
            raise OSError("history truncate failed")

        # 先造出「尾部边界还在」的状态（上一次追加的结果未知）
        with monkeypatch.context() as patch:
            patch.setattr(os, "fsync", fail_fsync)
            patch.setattr(os, "ftruncate", fail_truncate)
            with pytest.raises(HistoryWriteUncertain, match="could not be rolled back"):
                log.append([{"role": "user", "content": "uncertain"}])
        assert log.requires_recovery()

        def boom(self, f, offset):
            raise OSError(errno.ENOSPC, "No space left on device", str(hist))

        with monkeypatch.context() as patch:
            patch.setattr(FileMessageLog, "_restore_tail", boom)
            with pytest.raises(HistoryWriteUncertain) as caught:
                log.append([{"role": "user", "content": "later"}])

        message = str(caught.value)
        assert "requires tail recovery" in message, message
        assert "No space left on device" in message, message
        assert str(hist) in message, message
        assert log.requires_recovery()
        assert b"later" not in hist.read_bytes()

    def test_uncertain_append_limits_shared_reads_until_retry(
        self, tmp_path, monkeypatch
    ):
        import os

        from concurrent.futures import ThreadPoolExecutor

        from wing.store import FileSessionStore, HistoryWriteUncertain

        store = FileSessionStore(tmp_path)
        sid = _sid("uncertain")
        log = store.open_log(sid)
        history = log.path / "history.jsonl"
        log.append([{"role": "user", "content": "keep"}])
        before = history.read_bytes()
        fsync = os.fsync
        inode = history.stat().st_ino

        def fail_history_sync(fd):
            if os.fstat(fd).st_ino == inode:
                raise OSError("history fsync failed")
            fsync(fd)

        def fail_truncate(*args):
            raise OSError("history truncate failed")

        with monkeypatch.context() as patch:
            patch.setattr(os, "fsync", fail_history_sync)
            patch.setattr(os, "ftruncate", fail_truncate)
            with pytest.raises(HistoryWriteUncertain, match="could not be rolled back"):
                log.append([{"role": "user", "content": "uncertain"}])
            assert b"uncertain" in history.read_bytes()

            def cold_read():
                return list(store.open_log(sid).iter_all())

            with ThreadPoolExecutor(max_workers=1) as pool:
                assert [
                    m["content"] for m in pool.submit(cold_read).result(timeout=2)
                ] == ["keep"]
            assert b"uncertain" in history.read_bytes()
            with pytest.raises(HistoryWriteUncertain, match="before archive"):
                store.archive(sid)
            with pytest.raises(HistoryWriteUncertain, match="requires tail recovery"):
                log.append([{"role": "user", "content": "later"}])
            assert b"later" not in history.read_bytes()

        assert list(log.path.iterdir()) == [history]
        marker = log.path / ".history-recovery.json"
        marker.write_text(str(len(before)), encoding="utf-8")

        reopened = store.open_log(sid)
        assert reopened.requires_recovery()
        assert [m["content"] for m in reopened.iter_all()] == ["keep"]
        fresh = FileSessionStore(tmp_path).open_log(sid)
        assert not fresh.requires_recovery()
        assert [m["content"] for m in fresh.iter_all()] == ["keep", "uncertain"]
        assert marker.read_text(encoding="utf-8") == str(len(before))
        reopened.append([{"role": "user", "content": "later"}])
        assert history.read_bytes().startswith(before)
        assert b"uncertain" not in history.read_bytes()
        assert [m["content"] for m in log.iter_all()] == ["keep", "later"]

    def test_append_failure_does_not_create_file(self, tmp_path: Path):
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path / "fresh")
        with pytest.raises(TypeError):
            log.append([{"role": "user", "content": {1}}])
        assert not (tmp_path / "fresh" / "history.jsonl").exists()

    def test_append_commits_a_batch_in_one_write(self, tmp_path, monkeypatch):
        """一批记录 = 一次 write 系统调用（200 条 / ~210 KB，远超 8 KB 缓冲）。

        逐条写时缓冲每满 8 KB 刷一次 → 29 次 raw write；一批一次 write → 1 次。
        批次于是「整批落盘或整批不落」：进程死亡只发生在系统调用边界上。
        """
        from wing.store.file import FileMessageLog

        records = _chained_records(200)
        captured = _patch_open(monkeypatch, lambda p, m: _CountingRaw(p, m))

        log = FileMessageLog(tmp_path)
        log.append(records)

        raw = captured.get("raw")
        assert raw is not None, "append 没走 open(history.jsonl, 'ab') 的写入路径"
        assert raw.writes == 1, f"一批 200 条被拆成 {raw.writes} 次 write"
        assert sum(1 for _ in log.iter_all()) == 200

    def test_crashed_batch_never_leaves_a_lone_compaction_root(
        self, tmp_path, monkeypatch
    ):
        """批次被切开时被杀 → 重启后保留区静默消失；整批一次 write 后不存在这个状态。

        压缩换入的批次是 ``[摘要节点, *relink_tail]``：摘要节点的 ``parent_uuid``
        是 None（新根），叶由「最后一条不是别人 parent 的记录」从盘上推导。半截
        落盘时叶正是摘要节点 → 活跃链 = 摘要 + 已落盘的那几条保留区，剩下的从未
        落盘，且没有任何信号（``load`` 的告警一条都不打，token 数掉下去正是压缩
        该有的样子）。

        注入在 raw 层、sticky（= SIGKILL）；``SystemExit`` 自己接住——逃出测试会被
        pytest 当 error。修法下它**不该发生**：整批一次 write，批内没有第二个系统
        调用可供被杀在中间，这正是要断言的东西。
        """
        from wing.chain import TrackedList
        from wing.schema import Message
        from wing.store.file import FileMessageLog

        session_dir = tmp_path / "sess"
        log = FileMessageLog(session_dir)
        chain = TrackedList(log)
        for i in range(10):
            chain.append(Message(role="user", content=f"compressed-{i} " + "x" * 900))
        for i in range(30):
            chain.append(Message(role="user", content=f"RETAINED-{i} " + "y" * 900))

        # 一次压缩换入的形状：摘要节点（新根）+ 30 条重新挂链的保留区。
        msgs = chain.active_chain
        compact = Message(
            role="user",
            sender="compaction",
            content="SUMMARY",
            parent_uuid=None,
            unzip_last_uuid=msgs[9].uuid,
        )
        compact.uuid = str(uuid.uuid4())
        previous, relink = compact.uuid, []
        for message in msgs[10:]:
            copy = message.model_copy(
                update={"uuid": str(uuid.uuid4()), "parent_uuid": previous}
            )
            relink.append(copy)
            previous = copy.uuid
        batch = [TrackedList._to_record(item) for item in [compact, *relink]]

        captured = _patch_open(monkeypatch, lambda p, m: _CrashingRaw(p, m, crash_at=2))
        crashed = False
        try:
            log.append(batch)
        except SystemExit:
            crashed = True
        raw = captured.get("raw")
        assert raw is not None, "append 没走 open(history.jsonl, 'ab') 的写入路径"
        assert not crashed, (
            f"批次被拆成多次 write（死在第 {raw.writes} 次），崩溃点存在于批内"
        )
        assert not raw.dead

        reloaded = TrackedList.load(FileMessageLog(session_dir), Message)
        active = reloaded.active_chain
        retained = sum(1 for m in active if (m.content or "").startswith("RETAINED-"))
        assert retained == 30, f"保留区只剩 {retained}/30（链 {len(active)} 条）"
        assert len(active) == 31

        # 反事实（钉住动机本身，与崩溃注入无关）：批次只落前 8 条时——基线里
        # 切在第 8 KB 边界上、被杀在第 2 次 write 的正是这个形状——重启后得到的
        # 是一条**看起来正常**的压缩结果：链 8 条、保留区 7/30，load 一条告警
        # 都不打，token 数掉下去正是一次成功压缩该有的样子。
        half = FileMessageLog(tmp_path / "half")
        half.append(batch[:8])
        split = TrackedList.load(FileMessageLog(tmp_path / "half"), Message)
        broken = split.active_chain
        kept = sum(1 for m in broken if (m.content or "").startswith("RETAINED-"))
        assert (len(broken), kept) == (8, 7), f"半批形状变了：链 {len(broken)}/{kept}"


class TestAux:
    def test_write_read_delete(self, store: SessionStore):
        log = store.open_log(_sid("aux"))
        assert log.read_aux("pending_compact") is None
        log.write_aux("pending_compact", {"start_uuid": "a"})
        assert log.read_aux("pending_compact") == {"start_uuid": "a"}
        log.delete_aux("pending_compact")
        assert log.read_aux("pending_compact") is None

    def test_delete_missing_is_nop(self, store: SessionStore):
        log = store.open_log(_sid("aux2"))
        log.delete_aux("never-existed")

    def test_file_corrupted_aux_discarded(self, tmp_path: Path):
        from wing.store.file import FileMessageLog

        log = FileMessageLog(tmp_path / "sid-corrupt")
        log._path.mkdir(parents=True)
        (log._path / "pending_compact.json").write_text("{bad", encoding="utf-8")
        assert log.read_aux("pending_compact") is None
        assert not (log._path / "pending_compact.json").exists()


class TestExists:
    def _seed(self, store: SessionStore, *sids: str):
        for sid in sids:
            store.save_metadata(sid, SessionMetadata(session_name=sid))

    def test_exact_match(self, store: SessionStore):
        self._seed(store, "20260101-111111-aaaaaaaa")
        assert store.exists("20260101-111111-aaaaaaaa") is True

    def test_missing_returns_false(self, store: SessionStore):
        self._seed(store, "20260101-111111-aaaaaaaa")
        assert store.exists(_sid("missing")) is False

    def test_no_fuzzy_matching(self, store: SessionStore):
        """精确匹配：前缀 / 子串 / 通配符都不解析。

        存储层的 id 契约是**闸门**：真正危险的值（穿越 / 点开头 / 控制字符 /
        超长）在入口即 ValueError，绝不进路径拼接；而任意**安全**字符串
        （id 不透明——编排方可自带 UUID 等）一律合法，只是"不存在" → False。
        "不匹配"与"非法输入"是两种拒绝（前者 False、后者 raise）；网络侧
        统一表现为 404（会话层解析闸门先把非法 id 折成"不存在"）。
        """
        self._seed(store, "20260101-111111-aaaaaaaa", "20260202-222222-bbbbbbbb")
        for malformed in ("../20260101", "20260101/111111", ".hidden", "a..b", "\x00"):
            with pytest.raises(ValueError):
                store.exists(malformed)
        # 合法（含非既定时态形态：前缀 / 子串 / 通配符 / 任意编排方 id）但不存在
        # → False（精确匹配，不做前缀解析）
        for safe in ("20260101", "bbbbbbbb", "20260101*aaaaaaaa", "zzz"):
            assert store.exists(safe) is False
        assert store.exists("20260101-111111-bbbbbbbb") is False

    def test_empty_session_not_exists(self, store: SessionStore):
        """仅 open_log 而未写入任何记录的 session 不算存在（两后端一致）。"""
        store.open_log(_sid("empty"))
        assert store.exists(_sid("empty")) is False
        store.open_log(_sid("empty")).append([{"role": "user", "content": "x"}])
        assert store.exists(_sid("empty")) is True


class TestIdResolution:
    """`resolve_stored_id`（纯解析）与 `claim_session_id`（新建认领）。

    两者存在的理由都是"键可能与请求值不同"——大小写 / Unicode 归一化不敏感的文件
    系统上，``team-a`` 与 ``Team-A`` 是同一份日志；会话层只有拿到**真实键**才能保证
    "内存键 == 存储键"（否则两个 Session 会各写一份链到同一目录）。
    """

    def test_resolve_missing_is_none(self, store: SessionStore):
        assert store.resolve_stored_id(_sid("nope")) is None

    def test_resolve_existing_returns_the_key(self, store: SessionStore):
        sid = _sid("present")
        store.save_metadata(sid, SessionMetadata(session_name="x"))
        assert store.resolve_stored_id(sid) == sid

    def test_resolve_invalid_id_raises(self, store: SessionStore):
        """闸门先于一切：脏值不触达存储（同其它入口）。"""
        for bad in ("../escape", ".media", "", "x" * 129, "\ud800"):
            with pytest.raises(ValueError):
                store.resolve_stored_id(bad)
            with pytest.raises(ValueError):
                store.claim_session_id(bad)

    def test_claim_is_verbatim_when_free(self, store: SessionStore):
        """未被占用的 id：认领 = 请求值（两后端一致，id 逐字保留）。"""
        assert store.claim_session_id("Team-A") == "Team-A"
        assert store.claim_session_id("Team-A") == "Team-A"  # 幂等可重入

    def test_memory_keys_stay_verbatim(self):
        """memory 后端没有文件系统别名：两个大小写变体是两个键（不得误伤）。"""
        store = MemorySessionStore()
        assert store.claim_session_id("Team-A") == "Team-A"
        assert store.claim_session_id("team-a") == "team-a"
        assert store.resolve_stored_id("Team-A") is None  # 还没写过痕迹

    def test_file_claim_reuses_an_existing_directory_name(self, tmp_path: Path):
        """目录已存在（残留 / 手工）：认领沿用真实目录名，不另建同路径变体。"""
        store = FileSessionStore(tmp_path / "sessions")
        (tmp_path / "sessions" / "Team-Z").mkdir(parents=True)
        assert store.claim_session_id("Team-Z") == "Team-Z"
        assert store.resolve_stored_id("Player") is None
        assert sorted(p.name for p in (tmp_path / "sessions").iterdir()) == ["Team-Z"]

    def test_exact_file_id_skips_inode_probes(self, tmp_path: Path, monkeypatch):
        root = tmp_path / "sessions"
        store = FileSessionStore(root)
        store.save_metadata("target", SessionMetadata(session_name="x"))
        monkeypatch.setattr("wing.store.file.os.listdir", lambda _: ["other", "target"])

        def unexpected_probe(*_):
            pytest.fail("An exact directory name needs no inode comparison")

        monkeypatch.setattr("wing.store.file._is_same_entry", unexpected_probe)
        assert store.resolve_stored_id("target") == "target"

    @pytest.mark.parametrize("alias_exists", [True, False])
    def test_file_id_without_exact_spelling_probes_inode(
        self, tmp_path: Path, monkeypatch, alias_exists: bool
    ):
        root = tmp_path / "sessions"
        store = FileSessionStore(root)
        store.save_metadata("target", SessionMetadata(session_name="x"))
        # Simulate enumeration with a case-variant entry on any filesystem.
        monkeypatch.setattr("wing.store.file.os.listdir", lambda _: ["other", "Target"])

        def same_entry(candidate, target):
            return (
                alias_exists and candidate.name == "Target" and target.name == "target"
            )

        monkeypatch.setattr("wing.store.file._is_same_entry", same_entry)
        assert store.resolve_stored_id("target") == ("Target" if alias_exists else None)

    def test_file_resolve_sees_alias_on_this_filesystem(self, tmp_path: Path):
        """真实 FS 上的别名探针：不敏感（macOS/Windows）→ 返回真名；敏感 → None。"""
        root = tmp_path / "sessions"
        store = FileSessionStore(root)
        (root / "Team-A").mkdir(parents=True)
        variant = Path(str(root / "team-a"))
        if variant.is_dir():  # 大小写不敏感的文件系统
            assert store.resolve_stored_id("team-a") == "Team-A"
        else:
            assert store.resolve_stored_id("team-a") is None

    def test_file_claim_arbitrates_aliases_via_mkdir(self, tmp_path: Path):
        """`mkdir` 成败决定键：不敏感 FS 上变体拿到同一键，敏感 FS 上各用各的。"""
        root = tmp_path / "sessions"
        root.mkdir(parents=True)
        (root / "Team-A").mkdir()
        variant_is_alias = (root / "team-a").is_dir()
        store = FileSessionStore(root)
        key = store.claim_session_id("team-a")
        if variant_is_alias:
            assert key == "Team-A"
            assert sorted(p.name for p in root.iterdir()) == ["Team-A"]
        else:
            assert key == "team-a"
            assert sorted(p.name for p in root.iterdir()) == ["Team-A", "team-a"]


class TestListSummaries:
    def test_batch_rejects_invalid_ids(self, store: SessionStore):
        with pytest.raises(ValueError, match="invalid session id"):
            list(store.read_summaries_for_ids({".."}))

    def test_empty_sessions_are_enumerated_but_need_a_title_or_tag_to_list(
        self, store: SessionStore
    ) -> None:
        sid = _sid("meta-only")
        unused = _sid("unwritten")
        store.claim_session_id(unused)
        store.open_log(unused)
        store.save_metadata(sid, SessionMetadata(template_name="default"))
        assert list(store.iter_session_ids()) == [sid]
        assert store.list_summaries() == []

        store.save_metadata(sid, SessionMetadata(session_name="x"))
        (summary,) = store.list_summaries()
        assert summary.id == sid
        assert summary.metadata.session_name == "x"
        assert summary.first_user_message is None
        assert list(store.read_summaries_for_ids({sid})) == [summary]

    def test_tagged_session_without_messages_is_listed(self, store: SessionStore):
        """带标签的会话即使还没有首条消息也列出（"创建即打标"的窗口期可查）。"""
        sid = _sid("tagged")
        store.save_metadata(sid, SessionMetadata(tags=["favorite"]))
        summaries = store.list_summaries()
        assert [s.id for s in summaries] == [sid]
        assert summaries[0].metadata.tags == ["favorite"]
        assert summaries[0].first_user_message is None

    def test_name_from_metadata(self, store: SessionStore):
        store.save_metadata(_sid("1"), SessionMetadata(session_name="titled"))
        store.open_log(_sid("1")).append([{"role": "user", "content": "first"}])
        summaries = store.list_summaries()
        assert len(summaries) == 1
        assert summaries[0].id == _sid("1")
        assert summaries[0].metadata.session_name == "titled"
        assert summaries[0].first_user_message is None

    def test_first_user_message_fallback(self, store: SessionStore):
        store.save_metadata(_sid("2"), SessionMetadata(workspace="/ws"))
        store.open_log(_sid("2")).append(
            [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hello " * 30},
            ]
        )
        summaries = store.list_summaries()
        assert len(summaries) == 1
        assert summaries[0].metadata.session_name is None
        assert summaries[0].first_user_message is not None
        assert len(summaries[0].first_user_message) <= 100
        assert summaries[0].first_user_message.startswith("hello")

    def test_image_only_first_message_is_skipped(self, store: SessionStore):
        """首条是纯图消息（content 空、media 非空）：跳过它继续找后面的文本。"""
        sid = _sid("image-first")
        store.save_metadata(sid, SessionMetadata(workspace="/ws"))
        store.open_log(sid).append(
            [
                {"role": "user", "content": "", "media": [{"id": "a" * 64}]},
                {"role": "assistant", "content": "ok"},
                {"role": "user", "content": "later text"},
            ]
        )

        summaries = store.list_summaries()

        assert len(summaries) == 1
        assert summaries[0].first_user_message == "later text"

    @pytest.mark.parametrize("sender", ["agent", "user", None])
    def test_title_uses_the_first_eligible_sender(self, store: SessionStore, sender):
        sid = _sid("first-eligible")
        store.save_metadata(sid, SessionMetadata(workspace="/ws"))
        store.open_log(sid).append(
            [
                {"role": "user", "content": "wake envelope", "sender": "wake"},
                {"role": "user", "content": "tools changed", "sender": "system"},
                {"role": "user", "content": "summary", "sender": "compaction"},
                {"role": "user", "content": "merged batch", "sender": "mixed"},
                {
                    "role": "user",
                    "content": "[Compact] original text",
                    "sender": sender,
                },
            ]
        )

        (summary,) = store.list_summaries()
        assert summary.first_user_message == "[Compact] original text"

    def test_image_only_session_gets_marker_title(self, store: SessionStore):
        """整条链只有纯图 user 消息：回退名是短标记——会话不再因"无名"被隐藏。"""
        sid = _sid("image-only")
        store.save_metadata(sid, SessionMetadata(workspace="/ws"))
        store.open_log(sid).append(
            [{"role": "user", "content": "", "media": [{"id": "b" * 64}]}]
        )

        summaries = store.list_summaries()

        assert len(summaries) == 1, "只有图片的会话必须在列表里被列出"
        assert summaries[0].first_user_message == IMAGE_ONLY_TITLE


class TestMemoryNoDisk:
    """memory 后端的任何操作都不产生文件。"""

    def test_full_lifecycle_no_files(self, tmp_path: Path):
        sentinel = tmp_path / "should-never-exist"
        store = MemorySessionStore()

        store.save_metadata(
            _sid("m"), SessionMetadata(session_name="m", workspace="/w")
        )
        log = store.open_log(_sid("m"))
        log.append([{"role": "user", "content": "hi", "uuid": "u1"}])
        log.write_aux("pending_compact", {"start_uuid": "u1"})
        assert log.read_aux("pending_compact") is not None
        assert store.list_summaries()
        assert store.exists(_sid("m")) is True

        assert not sentinel.exists()
        # tmp_path 下没有任何 wing 产生的内容
        assert list(tmp_path.iterdir()) == []


class TestFileLayout:
    """文件后端磁盘布局：每会话一个目录，重放只靠 history.jsonl（无 newest.json 快照）。"""

    def test_layout_files(self, tmp_path: Path):
        root = tmp_path / "sessions"
        store = FileSessionStore(root)
        store.save_metadata(
            _sid("l"), SessionMetadata(session_name="l", workspace="/w")
        )
        log = store.open_log(_sid("l"))
        log.append([{"role": "user", "content": "hi"}])
        log.write_aux("pending_compact", {"k": "v"})

        session_dir = root / _sid("l")
        assert (session_dir / "metadata.json").exists()
        assert (session_dir / "history.jsonl").exists()
        assert not (session_dir / "newest.json").exists()
        assert (session_dir / "pending_compact.json").exists()

        meta = json.loads((session_dir / "metadata.json").read_text())
        assert meta == {"session_name": "l", "workspace": "/w"}

        lines = (session_dir / "history.jsonl").read_text().strip().splitlines()
        assert len(lines) == 1
        assert json.loads(lines[0])["content"] == "hi"

    def test_history_append_only(self, tmp_path: Path):
        store = FileSessionStore(tmp_path / "sessions")
        log = store.open_log(_sid("a"))
        log.append([{"role": "user", "content": "1"}])
        log.append([{"role": "assistant", "content": "2"}])
        lines = (tmp_path / "sessions" / _sid("a") / "history.jsonl").read_text()
        assert lines.count("\n") == 2


class TestListSummariesResilience:
    """坏 metadata（合法 JSON / 非法 schema）不能噎死整个列表（r2 复核 S-1 回归）。"""

    def test_schema_invalid_metadata_does_not_break_listing(self, tmp_path: Path):
        """no-history 目录：不再因先读 metadata 而抛 ValidationError。"""
        root = tmp_path / "sessions"
        bad = root / _sid("schema-bad")
        bad.mkdir(parents=True)
        (bad / "metadata.json").write_text(
            json.dumps({"tags": "abc"}), encoding="utf-8"
        )

        store = FileSessionStore(root)
        assert store.list_summaries() == []  # 降级为"无 metadata"，而不是 raise

    def test_schema_invalid_metadata_with_history_still_listed(self, tmp_path: Path):
        """带 history 的坏 metadata：按"损坏数据 warning + 空"政策降级，条目保留。"""
        root = tmp_path / "sessions"
        sid = _sid("schema-bad-history")
        session_dir = root / sid
        session_dir.mkdir(parents=True)
        (session_dir / "history.jsonl").write_text(
            json.dumps({"role": "user", "content": "hello", "uuid": "u1"}) + "\n",
            encoding="utf-8",
        )
        (session_dir / "metadata.json").write_text(
            json.dumps({"tags": 42}), encoding="utf-8"
        )

        store = FileSessionStore(root)
        summaries = store.list_summaries()
        assert [s.id for s in summaries] == [sid]
        assert summaries[0].metadata.tags is None
        assert summaries[0].first_user_message == "hello"
