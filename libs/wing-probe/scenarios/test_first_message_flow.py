"""首条消息的公开 create → subscribe(replay=true) → send 流程。"""

import asyncio

import pytest
from _metrics_helpers import scrape_metrics
from _session_helpers import evict

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/first-message-flow"


def _protocol_cases(hooks: tuple[str, ...] = ()) -> list[pytest.ParameterSet]:
    return [
        pytest.param(
            False,
            "openai",
            marks=pytest.mark.probe_env(
                models=[MODEL],
                provider_extra={"extra_body": {"enable_thinking": True}},
                hooks=hooks,
            ),
        ),
        pytest.param(
            True,
            "anthropic",
            marks=pytest.mark.probe_env(
                models=[MODEL], provider_extra={"protocol": "anthropic"}, hooks=hooks
            ),
        ),
    ]


async def _create_and_adopt(probe: Probe, sid: str, thinking: bool) -> None:
    http = probe.driver_required.http
    create = {"session_id": sid, "agent": {"model_id": MODEL}, "thinking": thinking}
    created = await http.request("POST", "/api/session/create", body=create)
    assert created["session_id"] == sid
    adopted = await http.request(
        "POST", "/api/session/create", body=create | {"thinking": not thinking}
    )
    assert adopted == created
    assert (await http.get_session_info(sid))["thinking"] is thinking


@pytest.mark.parametrize(("thinking", "protocol"), _protocol_cases())
@pytest.mark.asyncio
async def test_first_message_receives_snapshot_and_exactly_one_live_turn(
    probe: Probe,
    thinking: bool,
    protocol: str,
) -> None:
    probe.register(MODEL, Turn.of(text="First answer", chunk=3))
    driver = probe.driver_required
    http = driver.http
    assert (
        await http.request(
            "POST", "/api/agent/resolve", body={"agent": {"model_id": MODEL}}
        )
    )["thinking"] is (not thinking)
    sid = "first-message-session"
    headers = {"X-Client-Id": driver.client_id}
    subscribe = {"session_id": sid, "replay": True}
    message = {
        "session_id": sid,
        "content": "First prompt",
        "request_id": "first-input",
    }

    # 会话出现前，订阅和发送都无法推进流程。
    for path, body in (("subscribe", subscribe), ("send", message)):
        with pytest.raises(DriverHttpError) as caught:
            await http.request(
                "POST", f"/api/session/{path}", body=body, headers=headers
            )
        assert caught.value.status == 404
    assert probe.requests.count(MODEL) == 0

    await _create_and_adopt(probe, sid, thinking)
    assert (await scrape_metrics(http)).value("wing_sessions_live", status="idle") == 1

    session = await driver.attach(sid, subscribe=False)
    assert await http.request(
        "POST", "/api/session/subscribe", body=subscribe, headers=headers
    ) == {"ok": True}

    # 收到订阅回执即发送。重试同一 request_id 只允许进 inbox 一次。
    replies = await asyncio.gather(
        http.request("POST", "/api/session/send", body=message),
        http.request("POST", "/api/session/send", body=message),
        return_exceptions=True,
    )
    assert [reply for reply in replies if isinstance(reply, dict)] == [
        {"ok": True, "request_id": "first-input"}
    ]
    (duplicate,) = [reply for reply in replies if isinstance(reply, DriverHttpError)]
    assert duplicate.status == 400
    assert (
        duplicate.call.response["detail"] == "request_id already used in this session"
    )

    snapshot = await session.watch.expect("sync_session")
    assert snapshot.data["messages"] == []
    assert snapshot.data["status"] == "idle"
    result = await session.watch.expect("turn_result")
    assert result.data["subtype"] == "success"
    assert result.data["result"] == "First answer"
    session.watch.assert_ordered(
        [
            "sync_session",
            "user_message_accepted",
            "turn_started",
            "text",
            "assistant_turn",
            "turn_result",
        ],
        since=0,
    )
    assert (
        "".join(event.data["content"] for event in session.watch.events("text"))
        == "First answer"
    )
    assert len(session.watch.events("user_message_committed")) == 1
    assert len(session.watch.events("turn_result")) == 1
    session.watch.assert_never("error")
    assert probe.requests.count(MODEL) == 1
    first_request = probe.request(MODEL).body
    if protocol == "anthropic":
        assert first_request["thinking"]["type"] == "enabled"
    else:
        assert first_request["enable_thinking"] is False

    # 同一订阅重放已提交的首轮快照，保持一份历史。
    assert await http.request(
        "POST", "/api/session/subscribe", body=subscribe, headers=headers
    ) == {"ok": True}
    replay = await session.watch.expect("sync_session")
    assert replay.data["messages"] == (await session.get())["messages"]
    assert [(msg["role"], msg["content"]) for msg in replay.data["messages"]] == [
        ("user", "First prompt"),
        ("assistant", "First answer"),
    ]
    assert [row["id"] for row in (await http.list_sessions())["sessions"]] == [sid]
    metadata = probe.history(session).metadata()
    assert metadata is not None and metadata["thinking"] is thinking

    await evict(probe, sid)
    await driver.resume(sid, subscribe=False)
    assert (await http.get_session_info(sid))["thinking"] is thinking


@pytest.mark.parametrize(
    ("thinking", "protocol"), _protocol_cases(hooks=("hooks/*.py",))
)
@pytest.mark.asyncio
async def test_creation_hook_observes_the_thinking_override_once(
    probe: Probe, thinking: bool, protocol: str
) -> None:
    http = probe.driver_required.http
    root = probe.env.root
    (root / "hooks").mkdir()
    (root / "hooks" / "capture_thinking.py").write_text(
        "from pathlib import Path\n"
        "from wing.hooks import hooks\n\n"
        '@hooks.on("before_session_start")\n'
        "def capture_thinking(session, **context):\n"
        '    with Path("create-thinking").open("a", encoding="utf-8") as log:\n'
        '        log.write(f"{session.session_id}:{session.agent.thinking}\\n")\n',
        encoding="utf-8",
    )
    assert (await http.reload())["ok"] is True
    sid = f"create-thinking-{protocol}"
    await _create_and_adopt(probe, sid, thinking)
    assert (root / "create-thinking").read_text(encoding="utf-8").splitlines() == [
        f"{sid}:{thinking}"
    ]
