"""A damaged cold session must not inherit a more permissive default agent."""

import json

import pytest
import yaml

from wing_probe import DriverHttpError, Probe, Turn, Usage

MODEL = "probe/encoding-metadata"
pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(models=[MODEL], tools=["Bash"]),
]


@pytest.mark.parametrize("damage", ["limit", "usage", "unreadable"])
async def test_metadata_failure_blocks_admission_until_repaired(
    probe: Probe, damage: str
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
        '"max_turns":2,"usage":{"prompt_tokens":9007199254740993.0}}'
    )
    if damage == "unreadable":
        metadata.mkdir()
    else:
        damaged = (
            valid.replace('"max_turns":2', '"max_turns":2.00000000000000001')
            if damage == "limit"
            else valid.replace("9007199254740993.0", "1e-400")
        )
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
