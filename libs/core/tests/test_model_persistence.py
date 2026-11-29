"""模型身份三元组（model_id + provider + name）持久化与 resume 还原的回归测试。

覆盖：
  - 显式动作落盘：模型切换 / 创建 override / 模板切换 / fork 快照
  - 跨进程重启（同一存储根目录新建 SessionManager）后的 resume 还原
  - 降级容错：provider 不可解析、半写记录
  - 降级容错与「未显式动作不写记录」
  - 恢复后同步/初始化事件携带还原后的模型
"""

from __future__ import annotations

import json
import logging
from collections.abc import Iterator
from pathlib import Path

import pytest

from _support import materialize, seed_messages
from wing.config import ModelCapabilities, ModelSpec
from wing.event import SessionInitEvent, SessionStateChangedEvent, SyncSessionEvent
from wing.event_bus import event_bus
from wing.session import AgentTemplate, AgentOverride, SessionManager
from wing.store import FileSessionStore, SessionMetadata


@pytest.fixture
def root(tmp_path: Path) -> Path:
    """文件后端存储根目录（Gateway 的 session 目录）。"""
    return tmp_path / "sessions"


@pytest.fixture
def sm(root: Path) -> SessionManager:
    return SessionManager({"file": FileSessionStore(root)})


@pytest.fixture(autouse=True)
def _clean_event_bus():
    """隔离 EventBus（全局单例），避免订阅跨测试串味。"""
    event_bus._subscribers.clear()
    event_bus._routing.clear()
    yield
    event_bus._subscribers.clear()
    event_bus._routing.clear()


@pytest.fixture
def received() -> Iterator[list]:
    """收集所有事件的全局订阅者。"""
    events: list = []
    event_bus.subscribe(events.append)
    yield events
    event_bus.unsubscribe(events.append)


@pytest.fixture
def wing_logs() -> Iterator[list[logging.LogRecord]]:
    """捕获 wing logger 的 WARNING 记录（log.propagate=False，需自挂 handler）。"""
    records: list[logging.LogRecord] = []

    class _Sink(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            records.append(record)

    handler = _Sink(level=logging.WARNING)
    logger = logging.getLogger("wing")
    logger.addHandler(handler)
    yield records
    logger.removeHandler(handler)


def _restart(root: Path) -> SessionManager:
    """在同一存储根目录上新建 SessionManager——模拟 Gateway 重启。"""
    return SessionManager({"file": FileSessionStore(root)})


def _metadata(root: Path, sid: str) -> SessionMetadata:
    loaded = FileSessionStore(root).load_metadata(sid)
    assert loaded is not None, f"metadata not found for {sid}"
    return loaded


class TestExplicitSwitchPersists:
    """模型切换（session/update）落盘并在重启后还原。"""

    @pytest.mark.asyncio
    async def test_switch_model_id_restored_after_restart(self, sm, root):
        """按 id 切换：provider 随映射而来，三元组一次落盘，重启后 id 优先还原。"""
        session = materialize(sm.create_session())
        sid = session.session_id
        assert session.model_id == "gpt-4"  # 模板默认模型的 id

        await session.update_state(model_id="qwen3-max")

        meta = _metadata(root, sid)
        assert (meta.model_id, meta.model_name, meta.provider_name) == (
            "qwen3-max",
            "qwen3-max",
            "alt",
        )

        # 重启：同一 store 根目录上的新 SessionManager
        restored = _restart(root).resume_session(sid)
        assert restored.agent.model == "qwen3-max"
        assert restored.agent.model_provider.name == "alt"
        assert restored.model_id == "qwen3-max"

    @pytest.mark.asyncio
    async def test_switch_within_provider_keeps_provider(
        self, sm, root, _isolate_config
    ):
        session = materialize(sm.create_session())
        sid = session.session_id
        provider_name = session.agent.model_provider.name

        _isolate_config.providers[0].models = [
            ModelSpec(name="gpt-4"),
            ModelSpec(name="gpt-4.1"),
        ]
        await session.update_state(model_id="gpt-4.1")

        meta = _metadata(root, sid)
        assert meta.model_id == "gpt-4.1"
        assert meta.model_name == "gpt-4.1"
        assert meta.provider_name == provider_name == "default"

        restored = _restart(root).resume_session(sid)
        assert restored.agent.model == "gpt-4.1"
        assert restored.agent.model_provider.name == provider_name


class TestCreateOverridePersists:
    """创建时的 AgentOverride 是显式动作，同样落盘。"""

    @pytest.mark.asyncio
    async def test_create_with_override_records_and_restores(self, sm, root):
        session = sm.create_session(
            agent_override=AgentOverride(model_id="gpt-4o-mini")
        )
        materialize(session)
        sid = session.session_id

        meta = _metadata(root, sid)
        assert (meta.model_id, meta.model_name, meta.provider_name) == (
            "gpt-4o-mini",
            "gpt-4o-mini",
            "alt",
        )

        restored = _restart(root).resume_session(sid)
        assert restored.agent.model == "gpt-4o-mini"
        assert restored.agent.model_provider.name == "alt"
        assert restored.model_id == "gpt-4o-mini"


class TestTemplateSwitchPersists:
    """模板切换覆写模型记录（新模板的生效模型）。"""

    @pytest.mark.asyncio
    async def test_template_switch_overwrites_record(self, sm, root):
        session = materialize(sm.create_session())
        sid = session.session_id
        # 先留下一个旧的显式记录，验证会被模板切换覆写
        await session.update_state(model_id="qwen3-max")

        template = AgentTemplate(name="coder", model="claude-x", provider_name="alt")
        await session.switch_template(template)

        meta = _metadata(root, sid)
        assert meta.template_name == "coder"
        # 模板未带 model_id → identify 反查补全（alt 声明了 claude-x）
        assert (meta.model_id, meta.model_name, meta.provider_name) == (
            "claude-x",
            "claude-x",
            "alt",
        )

        # coder 不在 config 中 → resume 回落默认模板，但模型记录优先还原
        restored = _restart(root).resume_session(sid)
        assert restored.agent.model == "claude-x"
        assert restored.agent.model_provider.name == "alt"
        assert restored.model_id == "claude-x"


class TestForkSnapshot:
    """fork 记录源 session 在 fork 时刻的生效模型（快照）。"""

    @pytest.mark.asyncio
    async def test_fork_after_switch_records_source_model(self, sm, root):
        source = materialize(sm.create_session())
        await source.update_state(model_id="qwen3-max")
        seed_messages(source, "hello", "question")
        target = source.context_manager.get_context_window()[-1].uuid

        child, _ = sm.fork_session(source.session_id, target)
        assert child is not None

        meta = _metadata(root, child.session_id)
        assert (meta.model_id, meta.model_name, meta.provider_name) == (
            "qwen3-max",
            "qwen3-max",
            "alt",
        )

        restored = _restart(root).resume_session(child.session_id)
        assert restored.agent.model == "qwen3-max"
        assert restored.agent.model_provider.name == "alt"

    @pytest.mark.asyncio
    async def test_fork_without_switch_snapshots_effective_model(self, sm, root):
        source = materialize(sm.create_session())
        seed_messages(source, "hello", "question")
        target = source.context_manager.get_context_window()[-1].uuid

        child, _ = sm.fork_session(source.session_id, target)
        assert child is not None

        # 即使源从未显式切换，子 session 也记录 fork 时刻的生效模型
        meta = _metadata(root, child.session_id)
        assert meta.model_id == source.model_id == "gpt-4"
        assert meta.model_name == source.agent.model
        assert meta.provider_name == source.agent.model_provider.name


class TestDegradation:
    """记录不可用时的降级：不阻断 resume，且不丢记录。"""

    @pytest.mark.asyncio
    async def test_unknown_provider_falls_back_and_keeps_record(
        self, sm, root, wing_logs
    ):
        session = materialize(sm.create_session())
        sid = session.session_id
        session.store.save_metadata(
            sid,
            SessionMetadata(model_name="ghost-model", provider_name="ghost"),
        )

        restored = _restart(root).resume_session(sid)

        assert restored.agent.model == sm.template_manager.default.model
        assert any("cannot restore model" in r.getMessage() for r in wing_logs)
        # 记录保留：config 修复后仍能还原
        meta = _metadata(root, sid)
        assert (meta.model_id, meta.model_name, meta.provider_name) == (
            None,
            "ghost-model",
            "ghost",
        )

    @pytest.mark.asyncio
    async def test_undeclared_snapshot_restores_with_warning(
        self, sm, root, wing_logs, _isolate_config
    ):
        """provider 在、快照调用名不在其声明内：仍然还原（反查补不到 id），只打 warning。"""
        # 目录声明必须仍然覆盖模板引用的 model id（否则模板解析就该失败）
        _isolate_config.providers[0].models = [
            ModelSpec(name="gpt-4"),
            ModelSpec(name="only-this-model"),
        ]

        session = materialize(sm.create_session())
        sid = session.session_id
        session.store.save_metadata(
            sid,
            SessionMetadata(
                model_name="not-in-list",
                provider_name=_isolate_config.providers[0].name,
            ),
        )

        restored = _restart(root).resume_session(sid)

        assert restored.agent.model == "not-in-list"
        assert restored.model_id is None
        assert any("not declared by provider" in r.getMessage() for r in wing_logs)

    @pytest.mark.asyncio
    async def test_object_declared_model_restores_without_warning(
        self, sm, root, wing_logs, _isolate_config
    ):
        """对象形态声明（id 缺省 = name）：按 id 切换 → 重启后 id 命中，不告警。"""
        _isolate_config.providers[0].models = [
            ModelSpec(name="gpt-4"),
            ModelSpec(
                name="obj-model",
                display_name="Object Model",
                capabilities=ModelCapabilities(vision=True),
            ),
        ]

        session = materialize(sm.create_session())
        sid = session.session_id
        await session.update_state(model_id="obj-model")

        restored = _restart(root).resume_session(sid)

        assert restored.agent.model == "obj-model"
        assert restored.model_id == "obj-model"
        assert not [
            r for r in wing_logs if "not declared by provider" in r.getMessage()
        ]

    @pytest.mark.asyncio
    async def test_object_declared_model_not_in_list_restores_with_warning(
        self, sm, root, wing_logs, _isolate_config
    ):
        """对象形态声明被删（id 未命中、快照调用名也不在声明内）：仍只 warning 不阻断。"""
        _isolate_config.providers[0].models = [
            ModelSpec(name="gpt-4"),
            ModelSpec(name="obj-model"),
        ]

        session = materialize(sm.create_session())
        sid = session.session_id
        await session.update_state(model_id="obj-model")

        # 模型被移出声明（id 与调用名同时消失）：快照兜底 + warning
        _isolate_config.providers[0].models = [ModelSpec(name="gpt-4")]

        restored = _restart(root).resume_session(sid)

        assert restored.agent.model == "obj-model"
        assert any("is not in config" in r.getMessage() for r in wing_logs)
        assert any("not declared by provider" in r.getMessage() for r in wing_logs)

    @pytest.mark.asyncio
    async def test_partial_record_treated_as_no_record(self, sm, root):
        session = materialize(sm.create_session())
        sid = session.session_id
        session.store.save_metadata(sid, SessionMetadata(model_name="half-written"))

        restored = _restart(root).resume_session(sid)
        assert restored.agent.model == sm.template_manager.default.model


class TestPersistFailureIsBestEffort:
    """落盘失败不改变「切换已生效」的事实（写侧与读侧一样宽容）。"""

    @pytest.mark.asyncio
    async def test_metadata_write_failure_does_not_break_switch(
        self, received, wing_logs, monkeypatch
    ):
        from wing.runtime import WingRuntime

        rt = WingRuntime()
        session = materialize(rt.create_session())
        sid = session.session_id

        def _boom(session_id: str, metadata: SessionMetadata) -> None:
            raise OSError("disk full")

        monkeypatch.setattr(session.store, "save_metadata", _boom)

        received.clear()
        await rt.update_session(sid, model_id="qwen3-max")

        # 切换生效、事件照发——一次磁盘写失败不会把已生效的切换变成 500
        assert session.agent.model == "qwen3-max"
        assert any(isinstance(e, SessionStateChangedEvent) for e in received)
        assert any("model record not persisted" in r.getMessage() for r in wing_logs)


class TestSparseMetadata:
    """稀疏 metadata（缺席即默认）与「未显式动作不写记录」。"""

    @pytest.mark.asyncio
    async def test_metadata_without_model_resumes_with_template_model(self, sm, root):
        template_model = sm.template_manager.default.model
        session = materialize(sm.create_session())
        sid = session.session_id
        seed_messages(session, "hello")

        # 手写一份没有模型字段的 metadata（从未显式切过模型）
        (root / sid / "metadata.json").write_text(
            json.dumps({"session_name": "old"}), encoding="utf-8"
        )

        restored = _restart(root).resume_session(sid)
        assert restored.agent.model == template_model

    @pytest.mark.asyncio
    async def test_untouched_session_writes_no_record(self, sm, root):
        session = materialize(sm.create_session())
        sid = session.session_id

        raw = json.loads((root / sid / "metadata.json").read_text(encoding="utf-8"))
        assert "model_id" not in raw
        assert "model_name" not in raw
        assert "provider_name" not in raw


class TestRestoreEvents:
    """恢复后的事件携带还原模型（前端首帧与重启前一致）。"""

    @pytest.mark.asyncio
    async def test_resume_pushes_restored_model_in_events(self, received):
        from wing.runtime import WingRuntime

        rt1 = WingRuntime()
        session = materialize(rt1.create_session())
        sid = session.session_id
        await session.update_state(model_id="qwen3-max")

        # 模拟 Gateway 重启：新 runtime 从磁盘恢复同一 session
        rt2 = WingRuntime()
        restored = rt2.resume_session(sid)
        assert restored.agent.model == "qwen3-max"

        received.clear()
        rt2.subscribe("client-1", sid)

        syncs = [e for e in received if isinstance(e, SyncSessionEvent)]
        inits = [e for e in received if isinstance(e, SessionInitEvent)]
        assert len(syncs) == 1 and len(inits) == 1

        agent = syncs[0].agent
        assert agent is not None
        assert agent.model_name == "qwen3-max"
        assert agent.model_id == "qwen3-max"
        assert agent.provider_name == "alt"
        assert inits[0].model == "qwen3-max"
