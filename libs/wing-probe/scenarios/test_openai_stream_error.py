"""OpenAI stream failures after the first text delta, through HTTP and WS."""

import pytest

from wing_probe import Probe, Turn

MODEL = "probe/openai-partial"
SERVER_ERROR = '{"error":{"type":"server_error","message":"upstream failed"}}'
STRING_ERROR = '{"error":"upstream failed"}'


def _failed_stream(payload: str = SERVER_ERROR) -> Turn:
    return Turn.of(
        text="unfinished",
        noise_after="first_content",
        noise=(f"data: {payload}\n\n",),
        truncated=True,
    )


@pytest.mark.probe_env(models=[MODEL], provider_extra={"max_retries": 0})
@pytest.mark.parametrize(
    ("payload", "details"),
    [
        pytest.param(SERVER_ERROR, ("upstream failed",), id="object"),
        # 字符串错误在 Python 显示原文，Go 回退到完整 JSON 帧。
        pytest.param(STRING_ERROR, ("upstream failed", STRING_ERROR), id="string"),
    ],
)
@pytest.mark.asyncio
async def test_openai_stream_error_does_not_commit_partial_success(
    probe: Probe, payload: str, details: tuple[str, ...]
) -> None:
    probe.register(MODEL, _failed_stream(payload))
    session = await probe.session(model=MODEL)
    request_id = await session.send("request")
    await session.watch.expect("done")

    history = [(m["role"], m["content"]) for m in probe.history(session).messages()]
    (turn,) = session.watch.events("turn_result")
    assert turn.data["subtype"] == "error_during_execution", turn.data
    assert turn.data["is_error"] and turn.data.get("result") in (None, "")
    assert "upstream failed" in turn.data["errors"][-1]
    (error,) = session.watch.events("error")
    assert error.data["request_id"] == turn.data["request_id"] == request_id
    assert any(
        f"LLM stream error: {detail}" in error.data["message"] for detail in details
    ), error.data
    session.watch.assert_never("notice")
    assert probe.requests.count(MODEL) == 1
    assert [m["content"] for m in (await session.get())["messages"]] == ["request"]
    assert history == [("user", "request")]


@pytest.mark.probe_env(
    models=[MODEL], provider_extra={"max_retries": 1, "max_retry_delay": 0}
)
@pytest.mark.asyncio
async def test_openai_stream_retry_commits_only_the_recovered_answer(
    probe: Probe,
) -> None:
    probe.register(MODEL, _failed_stream(), Turn.of(text="recovered"))
    session = await probe.session(model=MODEL)
    await session.send("request")
    await session.watch.expect("done")

    (turn,) = session.watch.events("turn_result")
    assert turn.data["subtype"] == "success" and turn.data["result"] == "recovered"
    session.watch.assert_never("error")
    (notice,) = session.watch.events("notice")
    assert notice.data["attempt"] == notice.data["max_attempts"] == 1
    assert "upstream failed" in notice.data["message"]
    first, retry = probe.requests_for(MODEL)
    assert retry.body["messages"] == first.body["messages"]
    assert [(m["role"], m["content"]) for m in probe.history(session).messages()] == [
        ("user", "request"),
        ("assistant", "recovered"),
    ]
