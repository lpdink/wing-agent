"""SessionHandle 的解析契约与入口 AST 门禁。"""

from __future__ import annotations

import ast
from pathlib import Path
from typing import Any

import pytest

from wing.event_bus import event_bus
from wing.schema import Message
from wing.session import SessionHandle


pytestmark = pytest.mark.usefixtures("cleanup_event_bus")

CORE_ROOT = Path(__file__).parents[1] / "wing"
ENTRY_FILES = (
    CORE_ROOT / "runtime.py",
    CORE_ROOT / "gateway" / "routes" / "_common.py",
    CORE_ROOT / "gateway" / "routes" / "session.py",
    CORE_ROOT / "gateway" / "routes" / "wake.py",
    CORE_ROOT / "gateway" / "terminal" / "routes.py",
    CORE_ROOT / "gateway" / "metrics.py",
    CORE_ROOT / "wake" / "service.py",
    CORE_ROOT / "event_bus.py",
)


def _parse(path: Path) -> ast.Module:
    return ast.parse(path.read_text(encoding="utf-8"), filename=str(path))


def _is_runtime_store_access(node: ast.Attribute) -> bool:
    value = node.value
    return (
        isinstance(value, ast.Attribute)
        and value.attr == "runtime"
        and isinstance(value.value, ast.Name)
        and value.value.id == "server"
        and node.attr == "sm"
    )


@pytest.mark.asyncio
async def test_session_handle_resolves_live_and_archived_facts(
    isolated_runtime: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    session = isolated_runtime.create_session()
    session.context_manager.add_message(Message(role="user", content="seed"))
    sid = session.session_id
    manager = isolated_runtime.sm

    live = manager.resolve_session(sid)
    assert isolated_runtime.resolve_session(sid) == live
    assert isolated_runtime.ensure_loaded(live) is session
    assert live == SessionHandle(
        requested_id=sid,
        canonical_id=sid,
        store=session.store,
        location="live",
        loaded=session,
    )

    store = manager._stores["file"]
    real_resolve = store.resolve_stored_id
    monkeypatch.setattr(
        store,
        "resolve_stored_id",
        lambda value: sid if value == "session-alias" else real_resolve(value),
    )
    alias = manager.resolve_session("session-alias")
    assert alias is not None
    assert (alias.requested_id, alias.canonical_id, alias.location) == (
        "session-alias",
        sid,
        "live",
    )
    assert alias.loaded is session

    isolated_runtime.archive_session(sid)
    assert manager.resolve_session(sid) is None
    archived = manager.resolve_archived_session(sid)
    assert archived is not None
    assert (archived.canonical_id, archived.location, archived.loaded) == (
        sid,
        "archived",
        None,
    )


def test_session_entrypoints_do_not_bypass_canonical_resolution() -> None:
    for path in ENTRY_FILES[1:]:
        for node in ast.walk(_parse(path)):
            if isinstance(node, ast.Attribute):
                assert not _is_runtime_store_access(node), (
                    f"{path}: route entry bypasses WingRuntime with server.runtime.sm"
                )

    calls = []
    for node in ast.walk(_parse(CORE_ROOT / "runtime.py")):
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute):
            if node.func.attr in {"route_attach", "route_detach"}:
                calls.append(node)
    assert len(calls) == 2
    assert any(
        isinstance(arg, ast.Attribute) and arg.attr == "canonical_id"
        for arg in calls[0].args
    )
    assert any(
        isinstance(node, ast.Attribute) and node.attr == "canonical_id"
        for node in ast.walk(calls[1])
    )

    manager_source = (CORE_ROOT / "session" / "manager.py").read_text(encoding="utf-8")
    assert "_resolve_with_store" not in manager_source


def test_event_bus_routes_are_canonicalized_before_emit() -> None:
    event_bus.route_attach("client", "canonical-session")
    assert event_bus.subscribers_of("canonical-session") == {"client"}
    event_bus.route_detach("client", "canonical-session")
