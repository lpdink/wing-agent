"""A damaged session must not inherit a more permissive default agent."""

import json

import pytest
import yaml

from wing_probe import DriverHttpError, Probe, ToolCall, Turn, Usage

MODEL = "probe/encoding-metadata"
pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(models=[MODEL], tools=["Bash"]),
]


@pytest.mark.parametrize(
    "damage, token",
    [
        pytest.param("max_turns", "2.00000000000000001", id="limit"),
        ("max_turns", "true"),
        ("max_turns", '"3"'),
        ("max_turns", "3.0"),
        ("max_turns", "2e1"),
        pytest.param("prompt_tokens", "1e-400", id="usage"),
        ("prompt_tokens", "false"),
        ("prompt_tokens", '"1_024"'),
        ("prompt_tokens", "9007199254740993.0"),
        ("yolo", '"yes"'),
        ("yolo", "1"),
        ("yolo", "null"),
        ("tools", "null"),
        ("usage", "null"),
        pytest.param("unreadable", "", id="unreadable"),
    ],
)
async def test_metadata_failure_blocks_admission_until_repaired(
    probe: Probe, damage: str, token: str
) -> None:
    http = probe.driver_required.http
    path = probe.env.config_path
    config = yaml.safe_load(path.read_text())
    config["yolo"] = True
    path.write_text(yaml.safe_dump(config, sort_keys=False))
    assert (await http.request("POST", "/api/system/reload"))["ok"] is True
    probe.register(
        MODEL,
        Turn.of(text="recovered", usage=Usage(prompt_tokens=7, completion_tokens=2)),
    )
    sid = "20000101-010101-restricted"
    directory = probe.env.session_dir(sid)
    directory.mkdir(parents=True)
    history = directory / "history.jsonl"
    original = b'{"uuid":"prior","role":"user","content":"confirmed"}\n'
    history.write_bytes(original)
    metadata = directory / "metadata.json"
    valid = (
        f'{{"model_id":"{MODEL}","session_name":"keep","yolo":false,"tools":[],"tags":["pin"],'
        '"max_turns":2,"usage":{"prompt_tokens":9007199254740993}}'
    )
    if damage == "unreadable":
        metadata.mkdir()
    else:
        prior = {
            "max_turns": "2",
            "prompt_tokens": "9007199254740993",
            "yolo": "false",
            "tools": "[]",
            "usage": '{"prompt_tokens":9007199254740993}',
        }
        damaged = valid.replace(f'"{damage}":{prior[damage]}', f'"{damage}":{token}')
        assert damaged != valid
        metadata.write_text(damaged)
    target = {"session_id": sid}
    for action, fields in (
        ("resume", {}),
        ("create", {"tags": ["new"]}),
        ("tag", {"add": ["edit"]}),
        ("send", {"content": "blocked", "request_id": "blocked"}),
        ("archive", {}),
    ):
        with pytest.raises(DriverHttpError) as failure:
            await http.request("POST", f"/api/session/{action}", body=target | fields)
        assert failure.value.status == 500
        assert failure.value.call.response["error"] == "internal_error"
        assert "metadata.json" in failure.value.call.response["detail"]
        assert history.read_bytes() == original
        if damage == "unreadable":
            assert metadata.is_dir()
        else:
            assert metadata.read_text() == damaged
    with pytest.raises(DriverHttpError) as inactive:
        await http.request(
            "POST", "/api/session/update", body=target | {"title": "edit"}
        )
    assert inactive.value.status == 404
    assert not probe.requests_for(MODEL)
    if damage == "unreadable":
        metadata.rmdir()
    metadata.write_text(valid)
    session = await probe.resume(sid)
    info = await session.info()
    assert (
        info["yolo"] is False and info["tools"] == [] and info["session_name"] == "keep"
    )
    assert info["usage"]["prompt_tokens"] == 9007199254740993
    assert (await session.chat("retry")).data["result"] == "recovered"
    await session.watch.expect("done")
    assert len(probe.requests_for(MODEL)) == 1
    assert [m.content for m in probe.context(MODEL, 0).messages] == [
        "confirmed",
        "retry",
    ]
    saved = json.loads(metadata.read_bytes())
    assert (
        saved["session_name"] == "keep"
        and saved["tools"] == []
        and saved["yolo"] is False
    )
    assert (
        saved["tags"] == ["pin"] and saved["usage"]["prompt_tokens"] == 9007199254741000
    )
    assert history.read_bytes().startswith(original)


async def test_storage_blocks_live_execution_after_yolo_corruption(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": "touch forbidden"}, id="cmd")]
        ),
        Turn.of(text="denied"),
    )
    session = await probe.session(model=MODEL, tools=["Bash"], yolo=False)
    metadata = session.session_dir / "metadata.json"
    original = metadata.read_bytes()
    assert json.loads(original)["yolo"] is False
    damaged = json.dumps(json.loads(original) | {"yolo": "on"})
    metadata.write_text(damaged)
    http = session.driver.http
    sid = session.session_id
    with pytest.raises(DriverHttpError) as blocked:
        await http.send_message(sid, "blocked")
    assert blocked.value.status == 500
    with pytest.raises(DriverHttpError) as fork:
        await http.fork_session(sid, "current")
    assert fork.value.status == 500
    assert metadata.read_text() == damaged
    assert not probe.requests_for(MODEL)
    assert not (session.session_dir / "history.jsonl").exists()

    metadata.write_bytes(original)
    await session.send("retry")
    ask = await session.watch.expect("ask", within=15)
    assert ask.data["tool_call_id"] == "cmd"
    await session.answer("cmd", "Dangerous command: n")
    assert (await session.watch.expect("tool_call_result")).data[
        "tool_success"
    ] is False
    await session.watch.expect("done")
    session.watch.assert_never("tool_execution_timing")
    probe.files.assert_missing("forbidden")
    assert json.loads(metadata.read_bytes())["yolo"] is False
