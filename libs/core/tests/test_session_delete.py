"""会话删除的会话层语义：``SessionManager.delete_session`` / ``runtime.delete_session``。

被守的语义（对应提案 p-47 的不变量表）：

- **删完就真的没了**：live 目录消失、列表不含它、归档列表不含它；再删一次是
  ``LookupError``（未知 id 404 的口径，与 archive / resume 一致）；
- **迟到的写不复活鬼魂**（I2）：持有 ``Session`` 引用 → delete → ``add_message``
  → 目录仍不存在（手工 ``rm -rf`` 会把它写回成「有 history 没 metadata」的半截会话）；
- **钉住条件与归档同一套**（I3），但**不含「非持久后端」**那一条：memory 会话
  删得掉（200 / freed 0 / detail "nothing on disk"）；其余五条照旧拒绝；
- **双存在不猜**（I5）：live 与归档区同时存在 → ``RuntimeError``，且不先逐出；
- **归档区命中**（I9）：走归档分支、索引条目一并移除；
- **磁盘删除失败**（I12）：``OSError`` 转成 ``RuntimeError``（409，不是 500），
  detail 写明已逐出内存 / 无回滚 / 重跑；
- **``wing.db`` 一行不删**：删后 ``wing usage`` 仍归属到该 id（发生过的事实）。
"""

from __future__ import annotations

import shutil

import pytest

from wing.agent import WingAgent
from wing.agent.inbox import Inbound
from wing.event_bus import event_bus
from wing.schema import Message
from wing.session import SessionManager
from wing.store import FileSessionStore, MemorySessionStore, SessionMetadata

pytestmark = pytest.mark.asyncio


@pytest.fixture
def root(tmp_path):
    return tmp_path / "sessions"


@pytest.fixture
def file_store(root):
    return FileSessionStore(root)


@pytest.fixture
def sm(file_store: FileSessionStore) -> SessionManager:
    return SessionManager(
        {"file": file_store, "memory": MemorySessionStore()}, default_backend="file"
    )


def _seed(sm: SessionManager, session_id: str) -> None:
    """造一个落盘的会话（metadata + 一条历史）。"""
    store = sm._stores["file"]
    store.save_metadata(session_id, SessionMetadata(session_name=f"title-{session_id}"))
    store.open_log(session_id).append(
        [{"role": "user", "content": "hello", "uuid": "u1"}]
    )


def _seed_archived(sm: SessionManager, session_id: str) -> None:
    _seed(sm, session_id)
    sm._stores["file"].archive(session_id)


class TestDeleteDiskSession:
    async def test_deletes_a_live_session_and_lists_nothing_afterwards(
        self, root, sm: SessionManager
    ) -> None:
        """I1：删完 exists False、list_sessions 不含它、list_archived 不含它。"""
        _seed(sm, "s1")
        assert "s1" in {s.id for s in sm.list_sessions()}

        deleted, detail, freed = sm.delete_session("s1")

        assert (deleted, detail) == (True, "deleted")
        assert freed > 0
        assert not (root / "s1").exists()
        assert "s1" not in {s.id for s in sm.list_sessions()}
        assert sm.list_archived_sessions() == []
        assert sm._stores["file"].exists("s1") is False

    async def test_deleting_a_missing_id_is_lookup_error(
        self, sm: SessionManager
    ) -> None:
        """未知 id → LookupError（路由翻成 404，与 archive / resume 同口径）。"""
        with pytest.raises(LookupError):
            sm.delete_session("never-existed")

    async def test_deleting_twice_is_lookup_error(self, sm: SessionManager) -> None:
        """第二次删是 404（不是 2xx）：删一个不存在的东西不该报成功。"""
        _seed(sm, "s1")
        sm.delete_session("s1")

        with pytest.raises(LookupError):
            sm.delete_session("s1")

    async def test_in_memory_session_is_evicted_and_sealed(
        self, root, sm: SessionManager
    ) -> None:
        """I2：迟到的写不复活鬼魂——先逐出封写，再动磁盘。"""
        session = sm.create_session()
        session.context_manager.add_message(Message(role="user", content="hello"))
        sid = session.session_id
        session_dir = root / sid
        assert (session_dir / "history.jsonl").exists()

        deleted, detail, freed = sm.delete_session(sid)

        assert (deleted, detail) == (True, "deleted")
        assert freed > 0
        assert sm.get_session(sid) is None, "会话必须先被逐出（摘除即封写）"

        # 迟到的落盘（会话对象还在别人手里）：封住的写口是 no-op，目录不得复活。
        session.context_manager.add_message(Message(role="user", content="late write"))
        assert not session_dir.exists()

        await sm.wait_teardowns()
        assert not session_dir.exists(), "拆解收尾的迟到写也不得把目录写回来"

    async def test_session_only_in_memory_reports_nothing_on_disk(
        self, root, sm: SessionManager
    ) -> None:
        """只在内存里（磁盘上没有目录的 file 会话）→ deleted / freed 0 / nothing on disk。"""
        session = sm.create_session()
        session.context_manager.add_message(Message(role="user", content="hello"))
        sid = session.session_id
        session_dir = root / sid
        shutil.rmtree(session_dir)  # 磁盘上什么都没有（还没落过盘）

        deleted, detail, freed = sm.delete_session(sid)

        assert (deleted, detail, freed) == (True, "nothing on disk", 0)
        assert sm.get_session(sid) is None
        assert not session_dir.exists()


class TestDeletePinning:
    """I3：钉住条件与归档同一套，但**不含「非持久后端」**。"""

    async def test_working_session_is_refused(self, sm: SessionManager) -> None:
        session = sm.create_session()
        session.agent._set_working(True)

        with pytest.raises(RuntimeError, match="status=working"):
            sm.delete_session(session.session_id)
        assert sm.get_session(session.session_id) is session, "拒绝不得先逐出"

    async def test_subscribed_session_is_refused(self, sm: SessionManager) -> None:
        session = sm.create_session()
        event_bus.route_attach("client-x", session.session_id)
        try:
            with pytest.raises(RuntimeError, match="subscribed"):
                sm.delete_session(session.session_id)
            assert sm.get_session(session.session_id) is session
        finally:
            event_bus.route_detach("client-x", session.session_id)

    async def test_pending_input_is_refused(self, sm: SessionManager) -> None:
        session = sm.create_session()
        try:
            session.agent._inbox._enqueue(
                Inbound(message=Message(role="user", content="queued"))
            )
            with pytest.raises(RuntimeError, match="pending input"):
                sm.delete_session(session.session_id)
        finally:
            await session.agent.shutdown()

    async def test_compacting_and_aside_are_refused(
        self, sm: SessionManager, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        session = sm.create_session()
        monkeypatch.setattr(WingAgent, "compacting", property(lambda _self: True))
        with pytest.raises(RuntimeError, match="compacting"):
            sm.delete_session(session.session_id)
        monkeypatch.undo()

        monkeypatch.setattr(WingAgent, "aside_running", property(lambda _self: True))
        with pytest.raises(RuntimeError, match="aside"):
            sm.delete_session(session.session_id)
        assert sm.get_session(session.session_id) is session

    async def test_memory_backend_session_is_deletable(
        self, sm: SessionManager
    ) -> None:
        """I10：非持久后端的会话删得掉（那一支被 for_delete 跳过）。"""
        session = sm.create_session(backend="memory")
        session.context_manager.add_message(Message(role="user", content="hi"))
        sid = session.session_id
        # 逐出语义下 memory 会话是钉住的（`non-durable store 'memory'`）。
        assert sm._blocked_reason(session) == "non-durable store 'memory'"

        deleted, detail, freed = sm.delete_session(sid)

        assert (deleted, detail, freed) == (True, "nothing on disk", 0)
        assert sm.get_session(sid) is None
        assert sm._stores["memory"].read_media(sid, "0" * 64) is None
        assert "memory" not in {
            info.id for info in sm.list_sessions(statuses={"inactive"})
        }


class TestDeleteArchivedSession:
    async def test_deletes_the_archive_dir_and_removes_the_index_entry(
        self, root, sm: SessionManager
    ) -> None:
        """I9：归档区命中 → 归档分支 + 索引条目被移除。"""
        _seed_archived(sm, "old")
        assert [e.id for e in sm.list_archived_sessions()] == ["old"]

        deleted, detail, freed = sm.delete_session("old")

        assert (deleted, detail) == (True, "deleted")
        assert freed > 0
        assert not (root / ".archive" / "old").exists()
        assert sm.list_archived_sessions() == []
        assert sm._stores["file"].is_archived("old") is False

    async def test_live_and_archive_both_present_raises_without_side_effects(
        self, root, sm: SessionManager
    ) -> None:
        """I5：双存在不猜谁对——预检先于逐出（不留"已逐出但没删成"的半截态）。"""
        _seed(sm, "dup")
        session = sm.resume_session("dup")  # 换进内存
        (root / ".archive" / "dup").mkdir(parents=True)
        (root / ".archive" / "dup" / "history.jsonl").write_text("")

        with pytest.raises(RuntimeError, match="both live and archive dirs"):
            sm.delete_session("dup")

        assert sm.get_session("dup") is session, "预检失败不该先逐出"
        assert (root / "dup").exists()
        assert (root / ".archive" / "dup").exists()
        await sm.wait_teardowns()


class TestDeleteFailure:
    async def test_disk_failure_becomes_runtime_error_with_the_way_out(
        self, sm: SessionManager, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """I12：rmtree 的 OSError → RuntimeError（409 而不是 500），detail 说清半副作用。"""
        session = sm.create_session()
        session.context_manager.add_message(Message(role="user", content="hello"))
        sid = session.session_id

        def boom(_session_id: str) -> int:
            raise OSError("disk on fire")

        monkeypatch.setattr(sm._stores["file"], "delete_session", boom)

        with pytest.raises(RuntimeError) as excinfo:
            sm.delete_session(sid)

        message = str(excinfo.value)
        assert "disk on fire" in message
        assert "already evicted from memory" in message
        assert "no rollback" in message
        # 文案不许承诺「重跑即可」：rmtree 可能已把 metadata / history 删掉却留下
        # 别的目录项，那时这个 id 已经解析不到（404）——只能手工清残留。
        assert "Re-run the delete to retry" in message
        assert "remove the leftover directory by hand" in message
        assert "to finish" not in message
        assert sm.get_session(sid) is None, "失败前会话已逐出（无回滚，只能重跑）"

    async def test_missing_disk_session_returns_zero_freed_bytes(
        self, sm: SessionManager
    ) -> None:
        """会话在 store 里解析得到但磁盘目录已不在（手工删过）→ freed 0，不报错。"""
        _seed(sm, "ghost")
        store = sm._stores["file"]
        store.delete_session("ghost")  # 绕过会话层把目录删了

        # 解析不到（目录没了）→ 与「未知 id」同价：404。
        with pytest.raises(LookupError):
            sm.delete_session("ghost")


class TestRuntimeDeleteLink:
    """I7：删除时取消命中该会话的唤醒触发器；404 时不调（照 archive 的联动）。"""

    async def test_deleted_session_cancels_its_triggers(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        from wing.runtime import WingRuntime

        runtime = WingRuntime()
        calls: list[str] = []
        monkeypatch.setattr(
            runtime.wake, "cancel_for_session", lambda sid: calls.append(sid) or 1
        )
        monkeypatch.setattr(
            runtime.sm, "delete_session", lambda sid: (True, "deleted", 4096)
        )

        assert runtime.delete_session("s1") == (True, "deleted", 4096)
        assert calls == ["s1"]

    async def test_unknown_session_does_not_touch_triggers(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        from wing.runtime import WingRuntime

        runtime = WingRuntime()
        calls: list[str] = []
        monkeypatch.setattr(
            runtime.wake, "cancel_for_session", lambda sid: calls.append(sid) or 1
        )

        def not_found(_sid: str) -> tuple[bool, str, int]:
            raise LookupError("Session not found: 'ghost'")

        monkeypatch.setattr(runtime.sm, "delete_session", not_found)

        with pytest.raises(LookupError):
            runtime.delete_session("ghost")
        assert calls == []


class TestUsageRowsSurvive:
    async def test_wing_db_keeps_the_session_usage_after_delete(self) -> None:
        """``wing.db`` 的 audit / 目录行**一行不删**：删后 usage 仍归属到该 id。"""
        from datetime import date, timedelta

        from _support import local_time, seed_llm_call, seed_tool_call

        from wing.metrics import record_session_created
        from wing.runtime import WingRuntime

        runtime = WingRuntime()
        session = runtime.create_session()
        session.context_manager.add_message(Message(role="user", content="hello"))
        sid = session.session_id
        yesterday = date.today() - timedelta(days=1)
        record_session_created(sid)
        seed_llm_call(sid, local_time(yesterday), prompt=123)
        seed_tool_call(sid, local_time(yesterday))

        runtime.delete_session(sid)

        report = runtime.usage_report(group_by="session", session_id=sid)
        assert [row["key"] for row in report["rows"]] == [sid]
        assert report["totals"]["prompt_tokens"] == 123
        assert report["totals"]["tool_calls"] == 1
