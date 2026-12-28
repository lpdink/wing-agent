"""Public validation, exact session counters and recovery of historical JSONL."""

import json
import re

import pytest
from _probe_media_images import png

from wing_probe import DriverHttpError, Probe, Turn, Usage

MODEL = "probe/encoding-input"
JSON = {"Content-Type": "application/json"}
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


async def test_media_fraction_cannot_round_to_a_valid_reference(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="recorded"))
    session = await probe.session(model=MODEL)
    http = session.driver.http
    sid = session.session_id
    ref = (await http.upload_media(sid, png(12, 8)))["media"]
    request = {"session_id": sid, "content": "describe", "request_id": "exact-media"}
    sample = json.dumps(request | {"media": [ref | {"width": "replace"}]})
    for token, detail in (
        (
            "12.00000000000000001",
            "Input should be a valid integer, got a number with a fractional part",
        ),
        (
            "1e-500",
            "Input should be a valid integer, got a number with a fractional part",
        ),
        ("NaN", "JSON decode error"),
        ("true", "Input should be a valid integer"),
    ):
        with pytest.raises(DriverHttpError) as failure:
            await http.request(
                "POST",
                "/api/session/send",
                headers=JSON,
                content=sample.replace('"replace"', token).encode(),
            )
        assert failure.value.status == 422
        assert failure.value.call.response == {
            "error": "validation_error",
            "detail": detail,
        }
    assert not probe.requests_for(MODEL)
    media = ref | {"width": " +1_2.00 ", "height": 8.0}
    await http.request("POST", "/api/session/send", body=request | {"media": [media]})
    assert (await session.watch.expect("user_message_committed")).data["media"] == [ref]
    assert (await session.watch.expect("turn_result")).data["result"] == "recorded"
    assert len(probe.requests_for(MODEL)) == 1
    logs = "\n".join(
        p.read_text() for p in (probe.env.wing_home / "core/logs").glob("wing_*.log")
    )
    for message in ("Running turn", "[DONE] openai_compat response header received"):
        assert re.search(
            rf" - INFO - \[{re.escape(sid)} exact-media\] - gateway/internal/app/metrics_routes\.go:\d+ - {re.escape(message)}$",
            logs,
            re.MULTILINE,
        )


async def test_invalid_scalars_leave_wake_and_archive_unchanged(probe: Probe) -> None:
    probe.register(
        MODEL, Turn.of(text="awake", usage=Usage(prompt_tokens=27, completion_tokens=4))
    )
    session = await probe.session(model=MODEL)
    http = session.driver.http
    sid = session.session_id
    assert (await session.chat("start")).data["result"] == "awake"
    selected = await http.request(
        "GET", f"/api/session/get?session_id=missing&session_id={sid}"
    )
    assert selected["session_id"] == sid
    with pytest.raises(DriverHttpError) as invalid_filter:
        await http.request("GET", "/api/session/list?status=idle;unknown")
    assert invalid_filter.value.status == 400
    bad_name = "draft'\"\\\r\n\t\u202e.txt"
    with pytest.raises(DriverHttpError) as invalid_name:
        await http.request(
            "POST",
            "/api/session/files",
            params={"session_id": sid, "name": bad_name},
            content=b"discard",
        )
    assert invalid_name.value.status == 400
    assert json.dumps(bad_name) in invalid_name.value.call.response["detail"]
    assert not (session.session_dir / "files").exists()
    uploaded = await http.request(
        "POST",
        f"/api/session/files?session_id={sid}&name=first;file.txt",
        content=b"test",
    )
    assert uploaded["file"]["name"] == "first;file.txt"
    wake = (
        await http.create_wake(
            kind="timer", target_session_id=sid, spec="in:1h", prompt="later"
        )
    )["wake"]
    for path, raw in (
        ("wake/cancel", f'{{"id":{wake["id"]}.00000000000000001}}'),
        ("wake/cancel", '{"id":true}'),
        ("session/archive", f'{{"session_id":"{sid}","archived":1.00000000000000001}}'),
    ):
        with pytest.raises(DriverHttpError) as rejected:
            await http.request(
                "POST", f"/api/{path}", headers=JSON, content=raw.encode()
            )
        assert rejected.value.status == 422
        assert rejected.value.call.response["error"] == "validation_error"
    assert (await http.request("GET", "/api/wake/list?all=invalid&all=OFF"))[
        "wakes"
    ] == [wake]
    assert (await http.cancel_wake(wake["id"]))["canceled"] is True
    with pytest.raises(DriverHttpError) as invalid:
        await http.request("GET", "/api/usage?tree=invalid&limit=2&limit=1.001")
    assert invalid.value.status == 422
    assert invalid.value.call.response["detail"] == (
        "Input should be a valid boolean, unable to interpret input; "
        "Input should be a valid integer, unable to parse string as an integer"
    )
    report = await http.request(
        "GET", "/api/usage?tree=no&limit=invalid&limit=%2B1_0.00"
    )
    assert report["totals"]["llm_calls"] == 1
    assert report["totals"]["prompt_tokens"] == 27


async def test_session_resume_keeps_decimal_counters_and_original_history(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="continued", usage=Usage(prompt_tokens=7, completion_tokens=2)),
    )
    sid = "exact-counter"
    directory = probe.env.session_dir(sid)
    directory.mkdir(parents=True)
    original = b'{"uuid":"prior","role":"user","content":"literal NaN","extra":[NaN,Infinity,-Infinity]}\n'
    history = directory / "history.jsonl"
    history.write_bytes(original)
    metadata = directory / "metadata.json"
    metadata.write_text(
        f'{{"model_id":"{MODEL}","max_turns":92233720368547758081,"usage":{{"prompt_tokens":9007199254740993}}}}'
    )
    session = await probe.resume(sid)
    sync = (await session.watch.expect("sync_session")).data
    assert sync["usage"]["prompt_tokens"] == 9007199254740993
    assert (await session.info())["usage"]["prompt_tokens"] == 9007199254740993
    assert (await session.chat("next")).data["result"] == "continued"
    assert [m.content for m in probe.context(MODEL, 0).messages] == [
        "literal NaN",
        "next",
    ]
    await session.watch.expect("done")
    saved = json.loads(metadata.read_bytes())
    assert saved["max_turns"] == 92233720368547758081
    assert saved["usage"]["prompt_tokens"] == 9007199254741000
    assert history.read_bytes().startswith(original)
    fork = await session.fork((await session.get())["messages"][-1]["uuid"])
    child = probe.env.session_dir(fork.session_id)
    assert (
        json.loads((child / "metadata.json").read_bytes())["max_turns"]
        == saved["max_turns"]
    )
    copied = [
        json.loads(line) for line in (child / "history.jsonl").read_bytes().splitlines()
    ]
    assert copied[0]["extra"] == [None, None, None]
    assert copied[0]["content"] == "literal NaN"
    await probe.restart_gateway()
    resumed = await probe.resume(sid)
    sync = (await resumed.watch.expect("sync_session")).data
    assert sync["usage"]["prompt_tokens"] == 9007199254741000
    assert (await resumed.info())["usage"]["prompt_tokens"] == 9007199254741000
