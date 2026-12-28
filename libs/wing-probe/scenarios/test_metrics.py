"""Scrape metrics from a real gateway driven through the public protocol."""

from __future__ import annotations

import asyncio
import json

import pytest
from _log_helpers import wait_for_log
import yaml
from _metrics_helpers import delta, scrape_metrics as _scrape
from _probe_media_images import png
from _session_helpers import evict_and_wait_inactive
from websockets.asyncio.client import connect

from wing_probe import (
    DriverHttp,
    DriverHttpError,
    Probe,
    ToolCall,
    Turn,
    Usage,
    assert_compact_transition,
    ws_url,
)
from wing_probe.metrics_text import MetricsText

pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(120)]

MODEL = "probe/prom-metrics"
BOUNDARY_PROMPT_COUNTS = (2**53, 1, 1, 1, 1)
ADMIN_KEY = "metrics-probe-admin"
TOOL_KEY = "metrics-probe-tool"


def _counters(scrape: MetricsText) -> dict[str, float]:
    return {
        "llm": scrape.value("wing_llm_calls_total", provider="probe", model=MODEL),
        "tool": scrape.value("wing_tool_calls_total", tool="Bash", outcome="ok"),
        "turn": scrape.value("wing_turns_total", subtype="success"),
        "events": scrape.value("wing_event_bus_events_total", type="turn_result"),
    }


@pytest.mark.probe_env(models=[MODEL])
async def test_completed_turns_increment_scraped_metrics(probe: Probe) -> None:
    tool_round = Turn.of(
        tool_calls=[ToolCall("Bash", {"command": "printf probe-metrics"})],
        usage=Usage(prompt_tokens=100, completion_tokens=12),
    )
    text_round = Turn.of(
        text="done", usage=Usage(prompt_tokens=125, completion_tokens=2)
    )
    probe.register(MODEL, tool_round, text_round, tool_round, text_round)
    session = await probe.session(model=MODEL, yolo=True)
    http = probe.driver_required.http

    result = await session.chat("Run the command once.")
    assert result.data["subtype"] == "success", result.data
    first = await _scrape(http)
    before = _counters(first)
    labels = {"provider": "probe", "model": MODEL}
    for kind, field, expected in (
        ("prompt", "input_tokens", 225),
        ("completion", "output_tokens", 14),
    ):
        assert (
            first.value("wing_llm_tokens_total", **labels, kind=kind)
            == result.data["usage"][field]
            == expected
        )
    assert first.families()["wing_llm_calls_total"].kind == "counter"
    assert before["llm"] >= 1, before
    assert before["tool"] == 1, before
    assert before["turn"] >= 1, before
    assert before["events"] > 0, before
    assert (
        sum(
            sample.value
            for (name, _), sample in first.samples.items()
            if name == "wing_sessions_live"
        )
        >= 1
    )
    assert ("wing_process_open_fds", ()) in first.samples
    # 网关启动时把 fd 软限抬到有限地板（封顶硬限）：启动那行 INFO 交代生效值，
    # /metrics 的 gauge 必须与它同一个数。软限留成无限时该行会整行消失，正是
    # 「有限地板」要钉住的回归；不断言 == 16384 —— CI 的 hard 可能更低，会被封顶。
    output = await wait_for_log(probe, "fd soft limit:", console=True)
    limit_lines = [line for line in output.splitlines() if "fd soft limit:" in line]
    assert limit_lines, probe.env.log_tail(max_lines=200)
    limit_line = limit_lines[-1]
    assert "floor=16384" in limit_line, limit_line
    effective = limit_line.split("fd soft limit:", 1)[1].split("(", 1)[0].strip()
    assert ("wing_process_max_fds", ()) in first.samples
    assert first.value("wing_process_max_fds") == float(effective), limit_line

    result = await session.chat("Run the same command again.")
    assert result.data["subtype"] == "success", result.data
    after = _counters(await _scrape(http))
    for name, value in before.items():
        assert after[name] > value, (name, value, after[name])


@pytest.mark.probe_env(connect=False)
async def test_loop_watchdog_metric_is_declared(probe: Probe) -> None:
    """调度心跳延迟时网关会记录栈转储，只校验指标类型，避免依赖机器负载。"""
    http = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)
    try:
        metrics = await _scrape(http)
    finally:
        await http.close()
    assert metrics.families()["wing_event_loop_stall_dumps_total"].kind == "counter"
    assert metrics.families()["wing_event_loop_lag_seconds"].kind == "gauge"
    assert metrics.families()["wing_event_loop_lag_max_seconds"].kind == "gauge"


@pytest.mark.probe_env(
    connect=False,
    auth={
        "enabled": True,
        "keys": [{"key": ADMIN_KEY}, {"key": TOOL_KEY, "role": "tool_runtime"}],
    },
)
async def test_metrics_requires_an_admin_key(probe: Probe) -> None:
    http = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)
    try:
        with pytest.raises(DriverHttpError) as missing:
            await http.request_raw("GET", "/metrics")
        assert missing.value.status == 401, missing.value.call.render()

        await _scrape(http, headers={"Authorization": f"Bearer {ADMIN_KEY}"})

        with pytest.raises(DriverHttpError) as forbidden:
            await http.request_raw(
                "GET", "/metrics", headers={"Authorization": f"Bearer {TOOL_KEY}"}
            )
        assert forbidden.value.status == 403, forbidden.value.call.render()
    finally:
        await http.close()


def _config_document(base_url: str, model: str = MODEL) -> dict:
    return {
        "providers": [
            {
                "name": "probe",
                "base_url": base_url,
                "api_key": "probe-key",
                "models": [{"name": model}],
            }
        ],
        "agents": [{"name": "default", "model": model}],
    }


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.parametrize(
    "snapshot_model", [MODEL, "/temporary/fixture-path-from-metadata"]
)
async def test_cold_resume_bounds_model_labels_without_changing_requests(
    probe: Probe, snapshot_model: str
) -> None:
    reply = Turn.of(
        text="reply",
        first_delay=0.02,
        usage=Usage(prompt_tokens=23, completion_tokens=7),
    )
    probe.register(MODEL, reply, reply)
    if snapshot_model != MODEL:
        probe.register(snapshot_model, reply)
    session = await probe.session(model=MODEL)
    assert (await session.chat("before reload")).data["subtype"] == "success"
    http = probe.driver_required.http
    before = await _scrape(http)

    current = "probe/current"
    receipt = await http.request(
        "POST",
        "/api/settings/set",
        body={"document": _config_document(probe.env.provider.base_url, current)},
    )
    assert receipt["ok"] is True, receipt
    catalog = await http.get_models()
    assert [
        entry["name"] for group in catalog["providers"] for entry in group["models"]
    ] == [current]
    await evict_and_wait_inactive(probe, session.session_id)
    if snapshot_model != MODEL:
        history = probe.history(session)
        metadata = history.metadata()
        assert metadata is not None
        metadata.update(model_id="retired-id", model_name=snapshot_model)
        history.metadata_path.write_text(json.dumps(metadata), encoding="utf-8")

    resumed = await probe.resume(session.session_id)
    await http.subscribe(resumed.session_id, probe.driver_required.client_id)
    result = await resumed.chat("after cold resume")
    assert result.data["subtype"] == "success", result.data
    assert probe.requests.count(snapshot_model) == (2 if snapshot_model == MODEL else 1)
    usage = resumed.watch.events("llm_call_metrics")[-1].data
    assert (usage["provider"], usage["model"]) == ("probe", snapshot_model)

    after = await _scrape(http)
    samples = (
        ("wing_llm_calls_total", {}, 1),
        ("wing_llm_tokens_total", {"kind": "prompt"}, 23),
        ("wing_llm_tokens_total", {"kind": "completion"}, 7),
        ("wing_llm_duration_seconds_count", {}, 1),
        ("wing_llm_first_chunk_seconds_count", {}, 1),
    )
    for name, extra, expected in samples:
        assert after.value(name, provider="probe", model="other", **extra) == expected
        assert after.value(
            name, provider="probe", model=MODEL, **extra
        ) == before.value(name, provider="probe", model=MODEL, **extra)
    if snapshot_model != MODEL:
        assert all(
            ("model", snapshot_model) not in labels for _, labels in after.samples
        )

    probe.register(current, reply)
    current_session = await probe.session(model=current)
    result = await current_session.chat("use the new declaration")
    assert result.data["subtype"] == "success", result.data
    assert probe.requests.count(current) == 1
    current_scrape = await _scrape(http)
    for name, extra, expected in samples:
        assert (
            current_scrape.value(name, provider="probe", model=current, **extra)
            == expected
        )
        assert (
            current_scrape.value(name, provider="probe", model="other", **extra)
            == expected
        )


@pytest.mark.probe_env(models=[MODEL], context_window_tokens=2**54)
async def test_llm_token_counts_accumulate_past_float64_integer_boundary(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        *(
            Turn.of(text="reply", usage=Usage(tokens, 7))
            for tokens in BOUNDARY_PROMPT_COUNTS
        ),
    )
    session = await probe.session(model=MODEL)
    http = probe.driver_required.http
    prompt_total = 0
    for index, tokens in enumerate(BOUNDARY_PROMPT_COUNTS, 1):
        result = await session.chat(f"round {index}")
        assert result.data["subtype"] == "success", result.data
        assert result.data["usage"]["input_tokens"] == tokens
        assert result.data["usage"]["output_tokens"] == 7
        prompt_total += tokens
        scrape = await _scrape(http)
        family = "wing_llm_tokens_total"
        labels = {"provider": "probe", "model": MODEL}
        assert scrape.value(family, **labels, kind="prompt") == float(prompt_total)
        assert scrape.value(family, **labels, kind="completion") == 7 * index


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.parametrize(
    ("prompt_counts", "expected_totals"),
    [
        ((45, 10**308, 10**308, 45, 10**309), (45, 45, 45, 90, 90)),
        (BOUNDARY_PROMPT_COUNTS, tuple(float(2**53 + offset) for offset in range(5))),
    ],
    ids=["outliers", "float64-integer-boundary"],
)
async def test_manual_compaction_token_counts(
    probe: Probe, prompt_counts: tuple[int, ...], expected_totals: tuple[float, ...]
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="reply"),
        *(
            Turn.of(text=f"<summary>summary {index}</summary>", usage=Usage(tokens, 7))
            for index, tokens in enumerate(prompt_counts, 1)
        ),
    )
    session = await probe.session(model=MODEL)
    assert (await session.chat("prepare for compaction")).data["subtype"] == "success"
    http = probe.driver_required.http
    for index, (tokens, expected_prompt) in enumerate(
        zip(prompt_counts, expected_totals, strict=True), 1
    ):
        before = probe.history(session)
        receipt = await session.compact()
        await session.watch.expect("compact_done")
        assert receipt == {
            "ok": True,
            "original_tokens": tokens,
            "compressed_tokens": 7,
        }
        after = probe.history(session)
        transition = assert_compact_transition(before, after)
        assert transition["unzip_last_uuid"] == before.messages()[-1]["uuid"]
        assert f"summary {index}" in after.messages()[0]["content"]
        scrape = await _scrape(http)
        family = "wing_compaction_tokens_total"
        assert scrape.value(family, mode="manual", kind="prompt") == expected_prompt
        assert scrape.value(family, mode="manual", kind="completion") == 7 * index


@pytest.mark.probe_env(pre_start_dirs=["core/wing.db"])
async def test_database_path_occupied_by_directory_has_no_size_sample(
    probe: Probe,
) -> None:
    assert (probe.env.wing_home / "core" / "wing.db").is_dir()
    scrape = await _scrape(probe.driver_required.http)
    assert scrape.value("wing_db_ready") == 0
    assert ("wing_db_size_bytes", ()) not in scrape.samples


@pytest.mark.probe_env(connect=False, config_text="providers: [\n")
async def test_metrics_remains_available_during_setup(probe: Probe) -> None:
    http = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)
    try:
        before = await _scrape(http)
        assert before.value("wing_gateway_setup_mode") == 1
        assert all(name != "wing_sessions_live" for name, _ in before.samples)

        receipt = await http.request(
            "POST",
            "/api/settings/set",
            body={"document": _config_document(probe.env.provider.base_url)},
        )
        assert receipt["ok"] is True, receipt
        assert receipt["setup_mode_exited"] is True, receipt

        after = await _scrape(http)
        assert after.value("wing_gateway_setup_mode") == 0
    finally:
        await http.close()


@pytest.mark.probe_env(
    config_text=yaml.safe_dump(
        {
            **_config_document("http://127.0.0.1:1/v1"),
            "gateway": {"metrics": {"enabled": False}},
        }
    )
)
async def test_disabled_metrics_returns_not_found(probe: Probe) -> None:
    with pytest.raises(DriverHttpError) as missing:
        await probe.driver_required.http.request("GET", "/metrics")
    assert missing.value.status == 404, missing.value.call.render()
    assert missing.value.call.response["error"] == "not_found", (
        missing.value.call.render()
    )


@pytest.mark.probe_env(models=[MODEL])
async def test_invalid_websocket_frames_count_without_poisoning_the_connection(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="valid response"))
    session = await probe.session(model=MODEL)
    http = probe.driver_required.http
    url = ws_url(probe.env.gateway_url)
    async with connect(url, proxy=None) as ws, asyncio.timeout(10):
        hello = json.loads(await ws.recv())
        assert hello["type"] == "connected"
        await ws.send("{")
        await ws.send(json.dumps({"session_id": session.session_id, "content": 4}))
        schema_error = json.loads(await ws.recv())
        assert schema_error["type"] == "error"
        assert schema_error.get("session_id") is None
        assert "content" in schema_error["message"]

        await ws.send(
            json.dumps({"session_id": session.session_id, "content": "valid input"})
        )
        result = await session.watch.expect("turn_result", within=10)
        assert result.data["subtype"] == "success"
    scraped = await _scrape(http)
    assert scraped.value("wing_errors_total", component="ws", kind="invalid_frame") == 2
    [request] = probe.requests.by_model(MODEL)
    assert request.context().texts("user") == ["valid input"]


@pytest.mark.probe_env(models=[MODEL])
async def test_history_bytes_and_fork_batch(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="你好"), Turn.of(text="second"))
    http = probe.driver_required.http
    session = await probe.session(model=MODEL)
    path = session.session_dir / "history.jsonl"
    size = path.stat().st_size if path.exists() else 0
    before = await _scrape(http)
    for content in ("第一轮", "next"):
        await session.chat(content)
        await session.watch.expect("done")
    written = await _scrape(http)
    assert (
        delta(before, written, "wing_store_written_bytes_total")
        == path.stat().st_size - size
        > 0
    )
    assert delta(before, written, "wing_store_append_seconds_count") > 0
    assert delta(before, written, "wing_store_append_seconds_sum") > 0

    child = await session.fork(probe.history(session).messages()[2]["uuid"])
    history = (child.session_dir / "history.jsonl").read_bytes()
    assert len(history.splitlines()) > 1
    forked = await _scrape(http)
    assert delta(written, forked, "wing_store_append_seconds_count") == 1
    assert delta(written, forked, "wing_store_written_bytes_total") == len(history)


@pytest.mark.probe_env(models=[MODEL])
async def test_only_cold_registration_counts_as_hydration(probe: Probe) -> None:
    http = probe.driver_required.http
    before = await _scrape(http)
    probe.register(MODEL, Turn.of(text="saved"))
    session = await probe.session(model=MODEL)
    await session.chat("before eviction")
    await session.watch.expect("done")
    await evict_and_wait_inactive(probe, session.session_id)
    with pytest.raises(DriverHttpError) as missing:
        await http.request(
            "POST", "/api/session/resume", body={"session_id": "missing"}
        )
    assert missing.value.status == 404
    for _ in range(2):
        await http.request(
            "POST", "/api/session/resume", body={"session_id": session.session_id}
        )
    after = await _scrape(http)
    assert delta(before, after, "wing_session_hydrations_total") == 1
    assert delta(before, after, "wing_session_hydration_seconds_count") == 1
    assert delta(before, after, "wing_session_hydration_seconds_sum") > 0


@pytest.mark.probe_env(models=[MODEL])
async def test_only_accepted_media_bodies_count(probe: Probe) -> None:
    http = probe.driver_required.http
    session = await probe.session(model=MODEL)
    sid = session.session_id
    data = png()
    before = await _scrape(http)
    first = await http.upload_media(sid, data)
    second = await http.upload_media(sid, data, name="again.png")
    assert first["media"]["id"] == second["media"]["id"]
    with pytest.raises(DriverHttpError) as invalid:
        await http.upload_media(sid, b"not a picture")
    assert invalid.value.status == 400
    await http.request(
        "POST",
        "/api/session/files",
        params={"session_id": sid, "name": "file.png"},
        content=data,
    )
    after = await _scrape(http)
    assert delta(before, after, "wing_media_uploads_total") == 2
    assert delta(before, after, "wing_media_upload_bytes_total") == 2 * len(data)
