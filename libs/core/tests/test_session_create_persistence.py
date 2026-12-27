"""创建持久化、首条消息与摘除的存储边界。"""

from __future__ import annotations

import json
import shutil
from pathlib import Path
from typing import Any

import pytest

from _support import seed_messages
from wing.agent import WingAgent
from wing.db import get_database
from wing.hooks import hooks
from wing.runtime import WingRuntime
from wing.session import AgentOverride, Session, SessionManager, TagMutation
from wing.store import FileSessionStore, MemorySessionStore, SessionMetadata

# ============================================================
# fixtures
# ============================================================


@pytest.fixture
def root(tmp_path: Path) -> Path:
    """文件后端存储根目录。"""
    return tmp_path / "sessions"


@pytest.fixture
def sm(root: Path) -> SessionManager:
    return SessionManager({"file": FileSessionStore(root)})


def _restart(root: Path) -> SessionManager:
    """同一存储根上的新 manager（模拟网关重启）。"""
    return SessionManager({"file": FileSessionStore(root)})


def _raw(root: Path, session_id: str) -> dict[str, Any]:
    return json.loads((root / session_id / "metadata.json").read_text(encoding="utf-8"))


async def _post(session: Any, content: str = "hello") -> None:
    """投递一条用户消息（停掉 worker：这些用例不跑 turn、不打网络）。"""
    session.agent._worker.cancel()
    await session.post(content)


def _catalog_rows() -> list[Any]:
    return get_database().query("SELECT * FROM session_catalog")


# ============================================================
# 创建时持久化
# ============================================================


class TestCreation:
    @pytest.mark.asyncio
    async def test_create_persists_an_unlisted_session(
        self, sm: SessionManager, root: Path
    ) -> None:
        """自动 id 的空会话当场写入元数据和用量目录。"""
        session = sm.create_session()

        sid = session.session_id
        assert _raw(root, sid)["template_name"] == "default"
        assert not (root / sid / "history.jsonl").exists()
        assert sm.list_sessions() == []
        assert [row["session_id"] for row in _catalog_rows()] == [sid]

    @pytest.mark.asyncio
    async def test_explicit_id_persists_and_resumes_empty_session(
        self, sm: SessionManager, root: Path
    ) -> None:
        """显式 ID 的空会话可以由新 manager 恢复。"""
        session = sm.create_session(session_id="20250102-030405-abcdef")

        assert (root / session.session_id).is_dir()
        assert _raw(root, session.session_id)["template_name"] == "default"
        assert FileSessionStore(root).exists(session.session_id)
        assert (
            _restart(root).resume_session(session.session_id).session_id
            == session.session_id
        )
        assert sm.list_sessions() == []

    @pytest.mark.asyncio
    async def test_memory_backend_saves_metadata_at_creation(self) -> None:
        store = MemorySessionStore()
        manager = SessionManager({"memory": store}, default_backend="memory")
        session = manager.create_session(tags=["crew"], thinking=False)

        sid = session.session_id
        assert store.exists(sid)
        metadata = store.load_metadata(sid)
        assert metadata is not None
        assert metadata.template_name == "default"
        assert metadata.tags == ["crew"]
        assert metadata.thinking is False
        assert metadata.last_interaction is None
        assert list(store.open_log(sid).iter_all()) == []

    @pytest.mark.asyncio
    async def test_hook_injection_persists_at_creation(
        self, sm: SessionManager, root: Path
    ) -> None:
        """创建 hook 在注册前修改会话，提交后可查且保留注入结果。"""
        visibility: list[tuple[Session | None, bool]] = []

        def hook_inject(session: Session, **_: object) -> None:
            sid = session.session_id
            visibility.append((sm.get_session(sid), sm.session_exists(sid)))
            session.context_manager.append_to_system_prompt("<os>probe</os>")

        hooks.on("before_session_start")(hook_inject)
        try:
            session = sm.create_session()
            sid = session.session_id
            assert visibility == [(None, False)]
            assert sm.get_session(sid) is session and sm.session_exists(sid)
            assert _raw(root, sid)["append_system_prompt"] == "<os>probe</os>"
        finally:
            assert hooks.off("before_session_start", hook_inject)

    @pytest.mark.asyncio
    async def test_creation_hook_cannot_reenter_initialization(
        self, sm: SessionManager, root: Path
    ) -> None:
        attempts: list[str] = []
        staged: list[tuple[str | None, bool]] = []

        def reenter(session: Session, **_: object) -> None:
            assert attempts == []
            attempts.append(session.session_id)
            with pytest.raises(RuntimeError, match="creation is already in progress"):
                session.initialize_creation(
                    parent_session_id="other-parent",
                    tags=TagMutation(tags=["unexpected"]),
                    agent_override=None,
                    thinking=True,
                    title=None,
                )
            session.set_title("Title from the original hook")
            staged.append(
                (session.session_name, session.store.exists(session.session_id))
            )

        hooks.on("before_session_start")(reenter)
        try:
            session = sm.create_session(
                parent_session_id="original-parent", thinking=False
            )
        finally:
            assert hooks.off("before_session_start", reenter)

        sid = session.session_id
        assert attempts == [sid]
        assert staged == [("Title from the original hook", False)]
        original = _raw(root, sid)
        assert original["parent_session_id"] == "original-parent"
        assert original["thinking"] is False
        assert original["session_name"] == "Title from the original hook"
        assert "tags" not in original

        with pytest.raises(RuntimeError, match="or registered"):
            session.initialize_creation(
                parent_session_id="other-parent",
                tags=TagMutation(tags=["unexpected"]),
                agent_override=None,
                thinking=True,
                title=None,
            )
        assert _raw(root, sid) == original
        (row,) = _catalog_rows()
        assert (
            row["session_id"] == sid and row["parent_session_id"] == "original-parent"
        )

    @pytest.mark.asyncio
    async def test_explicit_actions_before_the_first_message_persist(
        self, sm: SessionManager, root: Path
    ) -> None:
        """覆盖、标签和模型切换均在首条消息前持久化。"""
        session = sm.create_session(
            agent_override=AgentOverride(model_id="qwen3-max"), tags=["crew"]
        )
        sid = session.session_id
        created = _raw(root, sid)
        assert created["model_id"] == "qwen3-max"
        assert created["tags"] == ["crew"]

        await session.update_state(model_id="gpt-4o-mini")

        raw = _raw(root, sid)
        assert raw["model_id"] == "gpt-4o-mini"
        assert raw["tags"] == ["crew"]
        assert "session_name" not in raw
        assert _catalog_rows()[0]["model_id"] == "qwen3-max"

    @pytest.mark.asyncio
    async def test_catalog_row_is_written_once(self, sm: SessionManager) -> None:
        """创建时登记血缘，首条消息保留原目录行。"""
        session = sm.create_session(parent_session_id="root-a")
        rows = _catalog_rows()
        await _post(session, "hi")
        assert _catalog_rows() == rows
        assert [row["session_id"] for row in rows] == [session.session_id]
        assert rows[0]["parent_session_id"] == "root-a"


# ============================================================
# 第一条消息：一次落盘
# ============================================================


class TestTheFirstMessage:
    @pytest.mark.asyncio
    async def test_one_write_carries_title_lineage_and_template(
        self, sm: SessionManager, root: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """标题 / 血缘 / 模板 / last_interaction 合并进**一次** metadata 写。"""
        session = sm.create_session(
            workspace=str(root.parent), parent_session_id="root-a", tags=["crew"]
        )
        sid = session.session_id

        writes: list[dict[str, Any]] = []
        original = session.store.save_metadata

        def spy(session_id: str, metadata: Any) -> None:
            writes.append(metadata.model_dump(exclude_none=True))
            original(session_id, metadata)

        monkeypatch.setattr(session.store, "save_metadata", spy)
        await _post(session, "first words")

        assert len(writes) == 1
        raw = _raw(root, sid)
        assert raw["session_name"] == "first words"
        assert raw["parent_session_id"] == "root-a"
        assert raw["tags"] == ["crew"]
        assert raw["template_name"] == "default"
        assert raw["last_interaction"]

    @pytest.mark.asyncio
    async def test_history_appears_with_the_first_message(
        self, sm: SessionManager, root: Path
    ) -> None:
        """第一次追加消息才创建历史文件。"""
        session = sm.create_session()
        sid = session.session_id
        assert not (root / sid / "history.jsonl").exists()

        seed_messages(session, "hello")

        lines = (root / sid / "history.jsonl").read_text(encoding="utf-8").splitlines()
        assert any(json.loads(line).get("content") == "hello" for line in lines)


# ============================================================
# 写失败与摘除
# ============================================================


class TestWriteFailures:
    def test_synchronous_create_preserves_the_initialization_failure(
        self, isolated_runtime: WingRuntime, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        runtime = isolated_runtime
        sid = "sync-create-failure"
        failure = ValueError("initial metadata rejected")
        sessions: list[Session] = []

        def capture(session: Session, **_: object) -> None:
            sessions.append(session)

        def reject_metadata(
            store: FileSessionStore, session_id: str, metadata: SessionMetadata
        ) -> None:
            raise failure

        hooks.on("before_session_start")(capture)
        try:
            with monkeypatch.context() as patch:
                # The usual worker needs a loop. Isolate that dependency to test
                # the real initialization and cleanup paths from a sync caller.
                patch.setattr(WingAgent, "_spawn_worker", lambda agent: None)
                patch.setattr(FileSessionStore, "save_metadata", reject_metadata)
                with pytest.raises(
                    ValueError, match="initial metadata rejected"
                ) as caught:
                    runtime.create_session(session_id=sid)
        finally:
            assert hooks.off("before_session_start", capture)

        assert caught.value is failure
        (session,) = sessions
        assert session.session_id == sid
        assert runtime.get_session(sid) is None
        assert not runtime.session_exists(sid)
        assert _catalog_rows() == []
        session.set_title("Late title after failed creation")
        assert session.session_name == "Late title after failed creation"
        assert session.store.load_metadata(sid) is None

    @pytest.mark.asyncio
    async def test_detaching_in_creation_hook_prevents_commit(
        self, sm: SessionManager, root: Path
    ) -> None:
        sid = "detached-during-create"
        rejected: list[Session] = []

        def detach(session: Session, **_: object) -> None:
            session.set_title("Aborted title")
            session.detach()
            rejected.append(session)

        hooks.on("before_session_start")(detach)
        try:
            with pytest.raises(RuntimeError, match="session detached during creation"):
                sm.create_session(session_id=sid, parent_session_id="aborted-parent")
        finally:
            assert hooks.off("before_session_start", detach)

        await sm.wait_teardowns()
        (aborted,) = rejected
        assert aborted.agent._worker.done()
        assert sm.iter_sessions() == []
        assert not (root / sid / "metadata.json").exists()
        assert _catalog_rows() == []
        with pytest.raises(LookupError):
            _restart(root).resume_session(sid)

        retry = sm.create_session(session_id=sid, parent_session_id="retry-parent")
        assert retry is not aborted
        assert _raw(root, sid)["parent_session_id"] == "retry-parent"
        assert "session_name" not in _raw(root, sid)
        (row,) = _catalog_rows()
        assert row["session_id"] == sid and row["parent_session_id"] == "retry-parent"

    @pytest.mark.asyncio
    async def test_failed_create_can_retry(
        self, root: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        store = FileSessionStore(root)
        sm = SessionManager({"file": store})
        sid = "retry-create"

        def fail(session_id: str, metadata: Any) -> None:
            raise OSError("simulated disk full")

        with monkeypatch.context() as patch:
            patch.setattr(store, "save_metadata", fail)
            with pytest.raises(OSError, match="disk full"):
                sm.create_session(session_id=sid, tags=["crew"], thinking=True)

        await sm.wait_teardowns()
        assert sm.iter_sessions() == []
        assert sm.list_sessions() == []
        assert not store.exists(sid)
        assert _catalog_rows() == []

        session = sm.create_session(session_id=sid, tags=["crew"], thinking=True)
        assert session.session_id == sid
        assert _raw(root, sid)["tags"] == ["crew"]
        assert _raw(root, sid)["thinking"] is True
        assert [row["session_id"] for row in _catalog_rows()] == [sid]

    @pytest.mark.asyncio
    @pytest.mark.parametrize("original", [None, "original"])
    async def test_failed_title_update_does_not_leak_into_tags(
        self,
        sm: SessionManager,
        root: Path,
        monkeypatch: pytest.MonkeyPatch,
        original: str | None,
    ) -> None:
        session = sm.create_session(title=original)
        sid = session.session_id
        changes: list[str] = []
        session.on_list_change = changes.append

        def fail(session_id: str, metadata: SessionMetadata) -> None:
            assert metadata.session_name == "retry"
            assert session.session_name == original
            raise OSError("simulated disk full")

        with monkeypatch.context() as patch:
            patch.setattr(session.store, "save_metadata", fail)
            with pytest.raises(OSError, match="disk full"):
                session.set_title("retry")

        assert changes == []
        assert session.session_name == original
        assert _raw(root, sid).get("session_name") == original
        sm.set_session_tags(sid, add=["kept"])
        assert _raw(root, sid).get("session_name") == original
        session.set_title("retry")
        assert session.session_name == "retry"
        saved = _raw(root, sid)
        assert saved["session_name"] == "retry"
        assert saved["tags"] == ["kept"]

    @pytest.mark.asyncio
    async def test_list_notification_failure_keeps_saved_title(
        self, sm: SessionManager, root: Path
    ) -> None:
        session = sm.create_session(title="original")

        def fail(session_id: str) -> None:
            assert session.session_name == "saved"
            assert _raw(root, session_id)["session_name"] == "saved"
            raise OSError("notification failed")

        # 通知异常要让调用方看到，但通知发生在提交之后，不能撤销改名。
        session.on_list_change = fail
        with pytest.raises(OSError, match="notification failed"):
            session.set_title("saved")
        assert session.session_name == "saved"
        assert _raw(root, session.session_id)["session_name"] == "saved"

    @pytest.mark.asyncio
    async def test_failed_tag_update_can_retry(
        self, sm: SessionManager, root: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        session = sm.create_session(tags=["original"])
        sid = session.session_id
        before = _raw(root, sid)

        def fail(session_id: str, metadata: Any) -> None:
            raise OSError("simulated disk full")

        with monkeypatch.context() as patch:
            patch.setattr(session.store, "save_metadata", fail)
            with pytest.raises(OSError, match="disk full"):
                sm.set_session_tags(sid, add=["new"], remove=["original"])

        assert session.tags == ["original"]
        assert _raw(root, sid) == before
        mutation = sm.set_session_tags(sid, add=["new"], remove=["original"])
        assert mutation.tags == ["new"]
        assert _raw(root, sid)["tags"] == ["new"]
        assert set(_raw(root, sid)["tag_meta"]) == {"new"}

    @pytest.mark.asyncio
    async def test_failed_post_leaves_the_empty_session_intact(
        self, sm: SessionManager, root: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        session = sm.create_session()
        sid = session.session_id
        session.agent._worker.cancel()
        before = _raw(root, sid)
        rows = _catalog_rows()

        def fail(session_id: str, metadata: Any) -> None:
            raise OSError("simulated disk full")

        with monkeypatch.context() as patch:
            patch.setattr(session.store, "save_metadata", fail)
            with pytest.raises(OSError, match="disk full"):
                await session.post("first")

        assert _raw(root, sid) == before
        assert session.last_interaction is None
        assert session.session_name is None
        assert not session.agent.has_pending_input
        await session.post("again")

        assert _raw(root, sid)["session_name"] == "again"
        assert _catalog_rows() == rows

    @pytest.mark.asyncio
    async def test_detached_session_cannot_recreate_storage(
        self, sm: SessionManager, root: Path
    ) -> None:
        session = sm.create_session()
        sid = session.session_id
        rows = _catalog_rows()
        session.agent._worker.cancel()
        session.detach()
        shutil.rmtree(root / sid)

        await session.post("too late")

        assert not (root / sid).exists()
        assert _catalog_rows() == rows


class TestExistingSessions:
    @pytest.mark.asyncio
    async def test_resume_writes_explicit_actions_immediately(
        self, sm: SessionManager, root: Path
    ) -> None:
        """恢复会话后显式动作仍立即落盘。"""
        session = sm.create_session()
        await _post(session)
        sid = session.session_id

        resumed = _restart(root).resume_session(sid)
        await resumed.update_state(model_id="qwen3-max")

        raw = _raw(root, sid)
        assert raw["model_id"] == "qwen3-max"

    @pytest.mark.asyncio
    async def test_fork_child_persists_model_and_title(
        self, sm: SessionManager, root: Path
    ) -> None:
        """fork 的子会话生来带着历史：显式动作与首条消息都立即落盘。"""
        source = sm.create_session()
        await _post(source, "hello")
        seed_messages(source, "hello", "hi")
        window = source.context_manager.get_context_window()
        assert window, "source must have a message to fork at"
        target = window[-1].uuid
        assert target is not None

        visible: list[tuple[Session | None, bool]] = []

        def inspect_fork(session: Session, **_: object) -> None:
            sid = session.session_id
            visible.append((sm.get_session(sid), session.store.exists(sid)))

        hooks.on("before_session_start")(inspect_fork)
        try:
            forked = sm.fork_session(source.session_id, target)
        finally:
            assert hooks.off("before_session_start", inspect_fork)
        assert forked is not None
        child, _ = forked
        assert visible == [(child, True)]
        assert (root / child.session_id / "metadata.json").exists()

        await child.update_state(model_id="qwen3-max")
        assert _raw(root, child.session_id)["model_id"] == "qwen3-max"

        # 子会话首条消息写入标题，保留 fork 来源。
        child.agent._worker.cancel()
        await child.post("child first words")
        raw = _raw(root, child.session_id)
        assert raw["session_name"] == "child first words"
        assert raw["forked_from"] == source.session_id
