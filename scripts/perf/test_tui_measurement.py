"""在固定 PTY 时间线上对照 run_rate、CLI 和 Perf 报告。"""

import json
import math
import os
from pathlib import Path
from unittest.mock import Mock, call

import ab
import pytest
import report
import suite_tui as suite

import stream


@pytest.mark.parametrize(
    "resend,fail_at,final,cleanup_delay,sample_delay,expected",
    [
        pytest.param(False, None, 0.225, 0, 0, 0.05, id="normal"),
        pytest.param(False, None, 0.225, 4, 0, 0.05, id="slow-cleanup"),
        pytest.param(False, None, 0.225, 4, 0.25, 0.1 / 2.25, id="slow-end-sample"),
        pytest.param(True, None, 0.225, 4, 0, 0.075, id="resend"),
        pytest.param(True, 2, 0.225, 4, 0, None, id="resend-sample-missing"),
        pytest.param(False, None, 0.125, 4, 0, 0.0, id="zero"),
        pytest.param(False, 3, 0.225, 4, 0, None, id="end-sample-missing"),
        pytest.param(False, 1, 0.225, 4, 0, None, id="start-sample-missing"),
        pytest.param(False, None, 2.625, 4, 0, 1.25, id="multiple-cores"),
    ],
)
def test_window(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    resend: bool,
    fail_at: int | None,
    final: float,
    cleanup_delay: float,
    sample_delay: float,
    expected: float | None,
) -> None:
    latency = suite.latency
    emit = tmp_path / "emit"
    emit.touch()
    now = 0.0
    sampled_at = []

    def tick(seconds: float) -> None:
        nonlocal now
        now += seconds

    def sample(pid: int) -> float:
        assert pid == 10
        assert not fake_os.kill.called
        assert fake_os.write.call_args_list == [call(11, b"go\r")] * (
            1 + int(resend and now >= 2)
        )
        sampled_at.append(now)
        if now == fail_at:
            raise ProcessLookupError("TUI exited")
        if now == 3:
            tick(sample_delay)
            return final
        return {1.0: 0.125, 2.0: 0.15}[now]

    def select_pty(*args: object) -> tuple[list[int], list[int], list[int]]:
        if now == 2.9:
            tick(3 - now)
            return [], [], []
        return [11], [], []

    def read(fd: int, size: int) -> bytes:
        if now < 2:
            tick(1)
            return b"Esc "
        tick(2.9 - now)
        emit.write_text('{"seq":0,"sent":2.7}\n{"seq":400,"sent":3}\n')
        return "⟦M00000⟧".encode()

    def stop() -> None:
        with emit.open("a") as log:
            log.write('{"seq":800,"sent":3.1}\n')
        tick(cleanup_delay)

    monkeypatch.setattr(latency, "time", Mock(perf_counter=lambda: now, sleep=tick))
    fake_os = Mock(environ={}, read=read)
    monkeypatch.setattr(latency, "os", fake_os)
    monkeypatch.setattr(latency, "pty", Mock(fork=lambda: (10, 11)))
    monkeypatch.setattr(latency, "fcntl", Mock())
    monkeypatch.setattr(latency, "select", Mock(select=select_pty))
    monkeypatch.setattr(latency, "process_cpu_seconds", sample)
    monkeypatch.setattr(
        latency,
        "Provider",
        Mock(return_value=Mock(info={"WING_HOME": str(tmp_path)}, stop=stop)),
    )
    row = latency.run_rate(
        3000, 3, 400, True, emit_path=emit, resend_after=0.7 if resend else None
    )
    assert sampled_at == [1] + ([2] if resend else []) + (
        [] if fail_at in (1, 2) else [3]
    )
    assert row["resends"] == int(resend)
    assert suite.usable_lag(row)
    if fail_at is not None:
        assert "CPU sample unavailable: TUI exited" in capsys.readouterr().err

    out = suite.SuiteOutput("tui", "head", 1)
    suite.fill_output(out, [row], [], seconds=3, quick=True)
    payload = json.loads(json.dumps(out.payload(), allow_nan=False))
    run = payload["meta"]["config"]["runs"][0]
    assert (run["markers"], run["missing"], run["coverage"], run["p50_us"]) == (
        2,
        1,
        0.5,
        200000,
    )
    assert out.metrics["tui.display.lag_p50_us"] == 200000
    key = "tui.tui_cpu_ratio"
    if expected is None:
        assert run["cpu_ratio"] is None
        assert key not in out.metrics and key not in out.samples
        assert any(key in note for note in out.notes)
    else:
        assert run["cpu_ratio"] == round(expected, 3)
        assert out.metrics[key] == round(expected, 6)
        assert out.samples[key] == [round(expected, 6)]

    monkeypatch.setattr(latency, "wing_bin", lambda: tmp_path / "wing")
    monkeypatch.setattr(latency, "os", os)
    path = tmp_path / "report.json"
    latency.write_json_report(path, [row], seconds=3, marker_every=400, steps=[3000])
    cpu = json.loads(path.read_text())["measurements"][0]["cpu"]
    if expected is None:
        assert cpu is None
    else:
        assert cpu == pytest.approx(100 * expected)


@pytest.mark.parametrize(
    "end",
    [(1, 0.25), (0, 0.25), (2, 0.1), (2, math.nan), (math.inf, 0.25)],
    ids=["zero-wall", "wall-regressed", "cpu-regressed", "nan-cpu", "infinite-wall"],
)
def test_invalid_cpu_window(end: tuple[float, float]) -> None:
    assert math.isnan(suite.latency.cpu_percent((1, 0.125), end))


def test_emit_timestamp_precedes_socket_write(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    now = 2.9
    seen_at = []

    def write(data: bytes) -> None:
        nonlocal now
        if "⟦M00000⟧".encode() in data:
            now = 3.0
            seen_at.append(now)

    def flush() -> None:
        nonlocal now
        now = 3.1

    emit = tmp_path / "emit"
    with emit.open("w") as handle:
        monkeypatch.setattr(
            stream,
            "STATE",
            {
                "tps": 3000,
                "cpt": 3,
                "chunk_tokens": 1,
                "prompt_tokens_hint": 1,
                "marker_every": 400,
                "model": "demo",
                "ttft": 0,
                "emit": handle,
            },
        )
        monkeypatch.setattr(
            stream, "time", Mock(perf_counter=lambda: now, time=lambda: 1)
        )
        monkeypatch.setattr(stream, "next_turn", lambda: ("", "x"))
        monkeypatch.setattr(stream.env, "sleep_until", Mock())
        stream.Handler._stream(Mock(wfile=Mock(write=write, flush=flush)), {})

    assert seen_at == [3.0]
    assert json.loads(emit.read_text())["sent"] == 2.9
    assert now == 3.1


@pytest.mark.parametrize("quick", [True, False], ids=["quick", "full"])
def test_report_shows_partial_cpu_sampling(quick: bool) -> None:
    row = dict.fromkeys(("min", "p50", "p99", "max", "trend"), 0.01)
    row.update(rate=3000, markers=2, missing=1, coverage=0.5, cpu=5.0)
    missing = dict(row, cpu=math.nan)
    results = []
    for side in ("base", "head"):
        if quick:
            rounds = [[row], [missing], [missing]]
        else:
            rounds = [[row, row, row]] if side == "base" else [[row, missing, missing]]
        for number, rows in enumerate(rounds, 1):
            out = suite.SuiteOutput("tui", side, number, quick=quick)
            suite.fill_output(out, rows, [], seconds=6 if quick else 10, quick=quick)
            results.append(ab.SuiteResult.parse(out.payload(), Path("unused.json")))

    comparisons, notes = ab.build_comparisons(results, ab.Thresholds())
    cpu = next(entry for entry in comparisons if entry["metric"] == "tui.tui_cpu_ratio")
    assert cpu["base"] == [0.05]
    assert cpu["head"] == [0.05]
    assert cpu["verdict"] == "flat"
    rendered = report.render_comment(
        {
            "comparisons": comparisons,
            "meta": {"notes": notes + ab.suite_notes(results)},
        }
    )
    visible = rendered.split("<details>", 1)[0]
    base_missing = 2 if quick else 0
    assert (
        f"tui.tui_cpu_ratio 采样不完整（base 缺 {base_missing}/3 次、head 缺 2/3 次）"
        in visible
    )


@pytest.mark.parametrize(
    "base_runs", [[], [{"cpu_ratio": None}]], ids=["no-runs", "no-cpu"]
)
def test_report_without_cpu_comparison(
    base_runs: list[dict[str, float | None]],
) -> None:
    results = []
    for side, runs in (("base", base_runs), ("head", [{"cpu_ratio": None}, {}])):
        out = suite.SuiteOutput("tui", side, 1)
        out.setting("runs", runs)
        results.append(ab.SuiteResult.parse(out.payload(), Path("unused.json")))

    comparisons, notes = ab.build_comparisons(results, ab.Thresholds())
    assert not comparisons
    assert len(notes) == 1
    assert "head 缺 2/2 次" in notes[0]
    assert "缺少双侧有效样本，无法比较 CPU" in notes[0]
    assert "0/0" not in notes[0]
