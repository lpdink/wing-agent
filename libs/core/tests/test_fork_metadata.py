"""fork 元数据持久化回归测试。

覆盖 fork bug 的结构性修复：fork 时 workspace/forked_from/template_name/
last_interaction 一次写全；重启后 resume 恢复 workspace 与模板；
forked session 首条消息获得标题且不覆盖 forked_from。
"""

from __future__ import annotations

from pathlib import Path

import pytest

from _support import materialize, seed_messages
from wing.schema import Message
from wing.session import SessionManager
from wing.store import FileSessionStore, MemorySessionStore


@pytest.fixture
def file_sm(tmp_path: Path):
    """文件后端 SessionManager。"""
    return SessionManager({"file": FileSessionStore(tmp_path / "sessions")})


class TestForkCarriesEvents:
    @pytest.mark.asyncio
    async def test_fork_copies_chain_events_with_prefix(self, file_sm):
        """fork 拷贝混合链前缀：事件节点随链拷贝，重放视图在新 session 可见。"""
        from wing.event import DiffContentEvent

        source = materialize(file_sm.create_session())
        cm = source.context_manager
        seed_messages(source, "hello", "hi")
        # 在 fork 点之前落盘事件节点（模拟工具执行期间的 diff）
        source.agent.sink.emit(
            DiffContentEvent(
                old_start_line=1,
                new_start_line=1,
                path="f.txt",
                new_text="content",
                tool_call_id="tc-1",
            )
        )
        cm.add_message(Message(role="user", content="question"))

        fork_point = cm.get_context_window()[-1].uuid
        new_session, draft = file_sm.fork_session(source.session_id, fork_point)
        assert draft == "question"

        # 新 session 活跃链：fork 点之前的 Message + 事件节点
        msgs = new_session.context_manager.get_context_window()
        events = new_session.context_manager.get_active_events()
        assert [m.content for m in msgs] == ["hello", "hi"]
        assert len(events) == 1
        assert isinstance(events[0], DiffContentEvent)
        assert events[0].path == "f.txt"

        # fork 深拷贝：源 session 不受新 session 链操作影响
        src_events = source.context_manager.get_active_events()
        assert src_events[0].uuid != events[0].uuid

        await source.agent.shutdown()
        await new_session.agent.shutdown()


class TestForkMetadata:
    @pytest.mark.asyncio
    async def test_fork_persists_complete_metadata(
        self, file_sm: SessionManager, tmp_path: Path
    ):
        """fork 一次性持久化 workspace/forked_from/template_name/last_interaction。"""
        ws = tmp_path / "ws"
        ws.mkdir()
        source = materialize(file_sm.create_session(workspace=str(ws)))
        seed_messages(source, "hello", "hi", "question")

        last_uuid = source.context_manager.get_context_window()[-1].uuid
        forked = file_sm.fork_session(source.session_id, last_uuid)
        assert forked is not None
        new_session, draft = forked
        assert draft == "question"

        meta = source.store.load_metadata(new_session.session_id)
        assert meta is not None
        assert meta.workspace == str(ws)
        assert meta.forked_from == source.session_id
        assert meta.template_name == source.template_name == "default"
        assert meta.last_interaction is not None

    @pytest.mark.asyncio
    async def test_forked_session_resume_after_restart(
        self, file_sm: SessionManager, tmp_path: Path
    ):
        """模拟重启（新 SM 实例）后 resume forked session，workspace 与模板恢复。"""
        ws = tmp_path / "ws"
        ws.mkdir()
        source = materialize(file_sm.create_session(workspace=str(ws)))
        seed_messages(source, "hello", "hi")

        last_uuid = source.context_manager.get_context_window()[-1].uuid
        forked = file_sm.fork_session(source.session_id, last_uuid)
        assert forked is not None
        new_session, _ = forked
        new_sid = new_session.session_id

        # 模拟进程重启：同一 store 根目录，全新 SM 实例
        restarted = SessionManager({"file": FileSessionStore(tmp_path / "sessions")})
        resumed = restarted.resume_session(new_sid)

        assert resumed.session_workspace == str(ws)
        assert resumed.template_name == "default"
        # ContextManager 的 workspace 同步恢复（相对路径 skills/rules 解析依赖它）
        assert resumed.context_manager.workspace == ws.resolve()
        # 消息链完整恢复（fork 复制 target 之前的子链，target 成为 draft）
        assert len(resumed.context_manager.get_context_window()) == 1

    @pytest.mark.asyncio
    async def test_forked_session_first_message_title_preserves_forked_from(
        self, file_sm: SessionManager, tmp_path: Path
    ):
        """forked session 首条消息获得标题，forked_from/workspace 不被覆盖。"""
        ws = tmp_path / "ws"
        ws.mkdir()
        source = materialize(file_sm.create_session(workspace=str(ws)))
        seed_messages(source, "hello", "hi")

        last_uuid = source.context_manager.get_context_window()[-1].uuid
        forked = file_sm.fork_session(source.session_id, last_uuid)
        assert forked is not None
        new_session, _ = forked

        # 首条消息走真实 `post`（停掉 worker：不跑 turn）：子会话生来已物化，
        # 标题与 last_interaction 必须在 `post` 里直接落盘（回归：物化闸门不得
        # 把既有会话的每消息落盘也挡掉）。
        new_session.agent._worker.cancel()
        await new_session.post("my new question")

        meta = source.store.load_metadata(new_session.session_id)
        assert meta is not None
        assert meta.session_name == "my new question"
        assert meta.forked_from == source.session_id
        assert meta.workspace == str(ws)

    @pytest.mark.asyncio
    async def test_fork_does_not_corrupt_source(
        self, file_sm: SessionManager, tmp_path: Path
    ):
        """fork 不污染源 session：uuid 不变，链状态完好，可再次 fork。"""
        source = materialize(file_sm.create_session())
        seed_messages(source, "hello", "hi", "world")

        uuids_before = [m.uuid for m in source.context_manager.get_context_window()]
        target = uuids_before[-1]

        file_sm.fork_session(source.session_id, target)

        uuids_after = [m.uuid for m in source.context_manager.get_context_window()]
        assert uuids_after == uuids_before
        assert source.context_manager._messages.find(target) is not None

        # 二次 fork 仍可用原 uuid 定位
        result = file_sm.fork_session(source.session_id, target)
        assert result is not None

    @pytest.mark.asyncio
    async def test_fork_inherits_memory_backend(self):
        """memory session fork 出 memory session。"""
        sm = SessionManager({"memory": MemorySessionStore()}, default_backend="memory")
        source = materialize(sm.create_session())
        seed_messages(source, "hello", "hi")

        last_uuid = source.context_manager.get_context_window()[-1].uuid
        forked = sm.fork_session(source.session_id, last_uuid)
        assert forked is not None
        new_session, _ = forked
        assert new_session.store.name == "memory"
        assert len(new_session.context_manager.get_context_window()) == 1


class TestResumeTemplate:
    @pytest.mark.asyncio
    async def test_resume_restores_persisted_template(self, tmp_path: Path):
        """resume 默认使用 metadata 中持久化的模板。"""
        from wing.session import AgentTemplate

        store = FileSessionStore(tmp_path / "sessions")
        sm = SessionManager({"file": store})
        # 注入第二个模板
        coder = AgentTemplate(name="coder", model="gpt-4", provider_name="default")
        sm._template_manager._templates["coder"] = coder

        session = materialize(sm.create_session(template_name="coder"))
        seed_messages(session, "hello")
        sid = session.session_id

        # 模拟重启
        restarted = SessionManager({"file": FileSessionStore(tmp_path / "sessions")})
        restarted._template_manager._templates["coder"] = coder
        resumed = restarted.resume_session(sid)
        assert resumed.template_name == "coder"

    @pytest.mark.asyncio
    async def test_resume_rejects_explicit_template(self, tmp_path: Path):
        """resume 不接受显式模板——metadata 是模板的唯一来源。

        要换模板请在恢复后走 session/update（agent 字段）。
        """
        store = FileSessionStore(tmp_path / "sessions")
        sm = SessionManager({"file": store})
        session = materialize(sm.create_session())
        seed_messages(session, "hello")

        with pytest.raises(TypeError):
            sm.resume_session(
                session.session_id,
                template=sm.template_manager.default,  # ty: ignore[unknown-argument]
            )

    @pytest.mark.asyncio
    async def test_resume_metadata_without_template_falls_back_default(
        self, tmp_path: Path
    ):
        """没有 template_name 的 metadata 回退默认模板。"""
        store = FileSessionStore(tmp_path / "sessions")
        sm = SessionManager({"file": store})
        session = materialize(sm.create_session())
        seed_messages(session, "hello")
        materialize(session)
        # 抹掉 template_name（从未显式选过模板）
        meta = store.load_metadata(session.session_id)
        assert meta is not None
        meta.template_name = None
        meta.session_name = "renamed"
        store.save_metadata(session.session_id, meta)

        del sm._sessions[session.session_id]
        resumed = sm.resume_session(session.session_id)
        assert resumed.template_name == "default"


class TestHandWrittenSparseSession:
    """手写的稀疏 metadata（缺席即默认）与规范形 history 一样可 resume / 列表。"""

    @pytest.mark.asyncio
    async def test_resume_sparse_metadata_session(self, tmp_path: Path):
        """手工构造一个只带 name / workspace 的会话（无 template_name 等可选字段）。"""
        import json
        from uuid import uuid4

        root = tmp_path / "sessions"
        sid = "20250101-000000-abcdef01"
        session_dir = root / sid
        session_dir.mkdir(parents=True)

        (session_dir / "metadata.json").write_text(
            json.dumps({"session_name": "old session", "workspace": "/tmp/oldws"}),
            encoding="utf-8",
        )

        u1, u2 = str(uuid4()), str(uuid4())
        records = [
            {
                "role": "user",
                "content": "hello",
                "uuid": u1,
                "parent_uuid": None,
                "unzip_last_uuid": None,
                "ts": "2025-01-01T00:00:00",
            },
            {
                "role": "assistant",
                "content_blocks": [{"type": "text", "text": "hi"}],
                "uuid": u2,
                "parent_uuid": u1,
                "unzip_last_uuid": None,
                "ts": "2025-01-01T00:00:01",
            },
        ]
        (session_dir / "history.jsonl").write_text(
            "\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8"
        )

        sm = SessionManager({"file": FileSessionStore(root)})
        session = sm.resume_session(sid)

        assert session.session_workspace == "/tmp/oldws"
        assert session.session_name == "old session"
        assert session.template_name == "default"  # 无 template_name → 默认
        assert len(session.context_manager.get_context_window()) == 2

        infos = sm.list_sessions()
        assert any(i.id == sid and i.name == "old session" for i in infos)
