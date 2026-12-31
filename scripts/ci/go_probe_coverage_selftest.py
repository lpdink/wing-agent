"""Run with the tree's Python and pytest against the installed Go toolchain."""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
from pathlib import Path
from typing import Any
from unittest.mock import patch

import pytest
import yaml

from go_probe_coverage import (
    GATEWAY_PACKAGE,
    HOOK_NAME,
    build_gateway,
    check_spawns,
    convert_profile,
    prepare_module,
    save_profile,
    verify_counters,
)
from go_probe_execution import track_coverage_processes
import probe_coverage_ab as ab
from probe_coverage_report import NOISE_LINES, main as report_main, render_go

NODE = "scenarios/test_capture.py::test_gateway"
SOURCE = """\
package main
import ("fmt"; "os"; "syscall"; "time")
func helpOnly() { fmt.Println("help") }
func main() {
    switch os.Args[1] {
    case "--help":
        helpOnly()
    case "locked":
        os.Exit(75)
    case "graceful":
        if err := syscall.Kill(os.Getpid(), syscall.SIGTERM); err != nil { panic(err) }
    case "fast":
        fmt.Println("ready")
        time.Sleep(30 * time.Second)
    }
}
"""


@pytest.mark.asyncio
async def test_collects_real_counters_from_each_exit_path(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    source = tmp_path / "tree" / "gateway"
    command = source / "cmd" / "wing-gateway"
    command.mkdir(parents=True)
    (source / "go.mod").write_text(
        f"module {GATEWAY_PACKAGE.rsplit('/cmd/', 1)[0]}\n\ngo 1.26.0\n"
    )
    main = command / "main.go"
    pure_go_source = "//go:build !cgo\n\n" + SOURCE
    main.write_text(pure_go_source)
    module = prepare_module(source, tmp_path)
    binary = tmp_path / "wing-gateway"
    monkeypatch.setenv("CGO_ENABLED", "0")
    build_gateway(module, binary, "01234567")
    assert main.read_text() == pure_go_source
    (tmp_path / "spawns").mkdir()
    (tmp_path / "counters").mkdir()
    monkeypatch.delenv("GOCOVERDIR", raising=False)
    monkeypatch.setenv("WING_GO_PROBE_COVERAGE_DIR", str(tmp_path))
    link = tmp_path / "gateway-link"
    link.symlink_to(binary)
    monkeypatch.setenv("WING_GATEWAY_BIN", str(link))

    with monkeypatch.context() as patch:
        track_coverage_processes(patch, NODE)
        help_result = subprocess.run([binary, "--help"], capture_output=True, timeout=5)
        assert help_result.returncode == 0 and help_result.stdout == b"help\n"
        assert not list((tmp_path / "spawns").iterdir())
        assert not list((tmp_path / "counters").iterdir())
        assert subprocess.run([binary, "locked"], timeout=5).returncode == 75
        graceful = await asyncio.create_subprocess_exec(binary, "graceful")
        assert await asyncio.wait_for(graceful.wait(), 5) == -signal.SIGTERM
        with subprocess.Popen([binary, "fast"], stdout=subprocess.PIPE) as fast:
            try:
                assert fast.stdout is not None and fast.stdout.readline() == b"ready\n"
                fast.send_signal(signal.SIGUSR1)
                assert fast.wait(timeout=5) == -signal.SIGKILL
            finally:
                if fast.poll() is None:
                    fast.kill()

    report = tmp_path / "report.json"
    gateways = {NODE: [["gateway", str(binary)]] * 3}
    report.write_text(json.dumps({"gateways": gateways}))
    records = verify_counters(tmp_path, report)
    assert len(records) == 3 and set(records.values()) == {NODE}
    profile = tmp_path / ab.PROFILE
    convert_profile(tmp_path, profile)
    strict = {
        "target": "go",
        "binary": str(binary),
        "pytest_exit": 0,
        "expected": [NODE],
        "collected": [NODE],
        "observed": [{"nodeid": NODE, "phase": "call", "outcome": "passed"}],
        "gateways": gateways,
    }
    strict["coverage"] = {
        "commit": "01234567",
        "processes": records,
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "profile_sha256": hashlib.sha256(profile.read_bytes()).hexdigest(),
    }
    (tmp_path / ab.EXECUTION).write_text(json.dumps(strict))
    with monkeypatch.context() as profile_env:
        profile_env.setenv("CGO_ENABLED", "1")
        summary, counts = ab.load_measurement(source.parent, tmp_path, "01234567")
        assert os.environ["CGO_ENABLED"] == "1"
    assert summary["processes"] == 3
    assert 0 < summary["covered"] < summary["total"]
    assert counts.keys() == {"gateway/cmd/wing-gateway/main.go"}
    assert HOOK_NAME not in profile.read_text()
    totals = subprocess.check_output(
        ["go", "tool", "cover", f"-func={profile}"], cwd=source, text=True
    )
    functions = {line.split()[-2]: line.split()[-1] for line in totals.splitlines()}
    assert functions["helpOnly"] == "0.0%"
    assert functions["main"] not in {"0.0%", "100.0%"}

    counter = next((tmp_path / "counters").glob("covcounters.*"))
    counter.write_bytes(b"corrupt")
    with pytest.raises(ValueError, match="covdata textfmt failed"):
        convert_profile(tmp_path, tmp_path / "corrupt.out")
    assert not (tmp_path / "corrupt.out").exists()


def test_rejects_missing_empty_or_unexpected_process_coverage(tmp_path: Path) -> None:
    spawns = tmp_path / "spawns"
    spawns.mkdir()
    counters = tmp_path / "counters"
    counters.mkdir()
    report = tmp_path / "report.json"
    report.write_text(json.dumps({"gateways": {NODE: [["gateway", "/go"]]}}))
    with pytest.raises(ValueError, match="tracked 0 Go processes"):
        verify_counters(tmp_path, report)
    (spawns / "10.json").write_text(json.dumps(NODE))
    with pytest.raises(ValueError, match="nonempty Go coverage metadata"):
        verify_counters(tmp_path, report)
    digest = "a" * 32
    (counters / f"covmeta.{digest}").write_bytes(b"metadata")
    with pytest.raises(ValueError, match=f"pid 10: {NODE}"):
        verify_counters(tmp_path, report)
    counter = counters / f"covcounters.{digest}.10.1"
    counter.touch()
    with pytest.raises(ValueError, match="invalid or empty Go process coverage"):
        verify_counters(tmp_path, report)
    counter.write_bytes(b"counters")
    assert verify_counters(tmp_path, report) == {"10": NODE}
    (spawns / "12.json").write_text(json.dumps(NODE))
    extra = counters / f"covcounters.{digest}.12.1"
    extra.write_bytes(b"counters")
    with pytest.raises(ValueError, match="tracked 2 Go processes, expected 1"):
        verify_counters(tmp_path, report)
    extra.unlink()
    (spawns / "12.json").write_text(json.dumps("scenarios/unreported"))
    with pytest.raises(ValueError, match="outside reported scenarios"):
        verify_counters(tmp_path, report)
    (spawns / "12.json").unlink()
    for pid in (10, 11):
        unexpected = counters / f"covcounters.{digest}.{pid}.2"
        unexpected.write_bytes(b"unexpected")
        with pytest.raises(ValueError, match="unexpected or duplicate"):
            verify_counters(tmp_path, report)
        unexpected.unlink()


def test_rejects_wrong_pid_distribution_even_when_totals_match() -> None:
    other = "scenarios/test_capture.py::test_other"
    gateway = ["gateway", "/go"]
    report = {"gateways": {NODE: [gateway], other: [gateway, gateway]}}
    check_spawns(report, {"1": NODE, "2": other, "3": other})
    with pytest.raises(ValueError, match=f"{NODE}: tracked 2 Go processes, expected 1"):
        check_spawns(report, {"1": NODE, "2": NODE, "3": other})


def test_invalid_workers_clear_stale_evidence(tmp_path: Path) -> None:
    for name in (ab.PROFILE, ab.EXECUTION):
        (tmp_path / name).write_text("stale")
    result = subprocess.run(
        [sys.executable, ab.COLLECTOR, "--tree", tmp_path, "--out-dir", tmp_path],
        env=dict(os.environ, PROBE_WORKERS="0"),
        capture_output=True,
        text=True,
    )
    assert result.returncode == 1 and "positive integer" in result.stderr
    assert not any(tmp_path.iterdir())


def test_rejects_a_profile_without_executed_gateway_blocks(tmp_path: Path) -> None:
    raw = tmp_path / "combined.out"
    raw.write_text(f"mode: atomic\n{GATEWAY_PACKAGE}/{HOOK_NAME}:1.1,1.2 1 1\n")
    output = tmp_path / "published.out"
    with pytest.raises(ValueError, match="no executed gateway blocks"):
        save_profile(raw, output)
    assert not output.exists()


def git_fixture(path: Path) -> Path:
    path.mkdir()
    ab.git(path, "init", "-q")
    ab.git(path, "config", "user.name", "Selftest")
    ab.git(path, "config", "user.email", "selftest@invalid")
    return path


def commit(tree: Path, label: str) -> str:
    ab.git(tree, "add", "--all")
    ab.git(tree, "commit", "-qm", label)
    return ab.git(tree, "rev-parse", "HEAD").strip()


def standalone_project(tree: Path) -> None:
    (tree / "libs/wing-probe").mkdir(parents=True)
    (tree / "libs/wing-probe/uv.lock").touch()
    (tree / "gateway/go.mod").write_text(
        f"module {GATEWAY_PACKAGE.rsplit('/cmd/', 1)[0]}\n\ngo 1.26.0\n"
    )


@pytest.mark.parametrize(
    "error", [KeyError("Dir"), subprocess.CalledProcessError(2, ["go", "list"])]
)
def test_side_preserves_measurement_errors(tmp_path: Path, error: Exception) -> None:
    repo = git_fixture(tmp_path / "repo")
    (repo / "gateway").mkdir()
    standalone_project(repo)
    sha = commit(repo, "probe")
    work = tmp_path / "ab"
    output = work / "evidence/head/side.json"
    args = [
        "--side",
        "head",
        "--head-ref",
        sha,
        "--base-ref",
        sha,
        "--head-worktree",
        str(repo),
        "--workdir",
        str(work),
        "--out-json",
        str(output),
    ]
    with patch.object(ab, "measure", side_effect=error):
        assert ab.main(args) == 1
    data = json.loads(output.read_text())
    assert data["head_sha"] == data["target_sha"] == sha
    assert data["errors"] == [f"{type(error).__name__}: {error}"]
    side, counts = ab.read_side(repo, output.parent, sha, data)
    assert not counts and data["errors"][0] in side["error"]


def test_go_ab_uses_pinned_git_history_and_renders_all_buckets(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    repo = git_fixture(tmp_path / "repo")
    gateway = repo / "gateway"
    gateway.mkdir()
    standalone_project(repo)
    original = """\
package p

func stableScenario() {
    formerlyCoveredOperation()
    formerlyMissedOperation()
    deleted()
    unchangedLongOperation()
}
"""
    (gateway / "original.go").write_text(original)
    (gateway / "pure.go").write_text("package p\nfunc pure() { stable() }\n")
    (gateway / "deleted.go").write_text("package p\nfunc removed() { stable() }\n")
    (gateway / "unlinked.go").write_text("package z\n")
    (gateway / "now_linked.go").write_text("package z\nfunc work() { helper() }\n")
    base_sha = commit(repo, "base")
    target_sha = ab.git(
        repo, "commit-tree", "HEAD^{tree}", "-p", base_sha, "-m", "target tip"
    ).strip()
    (gateway / "original.go").unlink()
    (gateway / "renamed.go").write_text(
        original.replace("    deleted()\n", "")
        .replace(
            "    formerlyCoveredOperation()",
            "    hit()\n    formerlyCoveredOperation()",
        )
        .replace(
            "    unchangedLongOperation()", "    unchangedLongOperation()\n    miss()"
        )
    )
    (gateway / "pure.go").rename(gateway / "pure moved.go")
    (gateway / "deleted.go").unlink()
    (gateway / "added.go").write_text("package p\nfunc added() { newCall() }\n")
    (gateway / "unlinked.go").write_text("package z\nfunc outside() { work() }\n")
    (gateway / "runner_test.go").write_text("package p\n")
    head_sha = commit(repo, "head")
    base_counts = {
        "gateway/original.go": {4: 1, 5: 0, 6: 1, 7: 1},
        "gateway/pure.go": {2: 1},
        "gateway/deleted.go": {2: 1},
    }
    head_counts = {
        "gateway/renamed.go": {4: 1, 5: 0, 6: 1, 7: 1, 8: 0},
        "gateway/pure moved.go": {2: 1},
        "gateway/added.go": {2: 1},
        "gateway/now_linked.go": {2: 1},
    }
    calls = []
    base_tree = tmp_path / "base-tree"

    def measure(
        tree: Path, evidence: Path, sha: str
    ) -> tuple[dict[str, Any], ab.LineCounts]:
        assert ab.git(tree, "rev-parse", "HEAD").strip() == sha
        calls.append((tree, sha))
        counts = base_counts if sha == base_sha else head_counts
        totals = {
            "covered": sum(
                count > 0 for lines in counts.values() for count in lines.values()
            ),
            "total": sum(map(len, counts.values())),
            "files": len(counts),
            "nodes": 7,
            "scenarios": 5,
            "processes": 7,
        }
        return {"sha": sha, "totals": totals, "evidence": evidence.name}, counts

    monkeypatch.setattr(ab, "measure", measure)

    path = tmp_path / "comparison.json"
    args = [
        "--head-worktree",
        str(repo),
        "--head-ref",
        head_sha,
        "--base-worktree",
        str(base_tree),
    ]
    assert (
        ab.main(
            [
                *args,
                "--base-ref",
                target_sha,
                "--workdir",
                str(tmp_path / "run"),
                "--out-json",
                str(path),
            ]
        )
        == 0
    )
    assert calls == [(base_tree, base_sha), (repo, head_sha)]
    assert not base_tree.exists()
    payload = json.loads(path.read_text())
    assert payload["target_sha"] == target_sha
    assert payload["merge_base"] == base_sha
    assert payload["head_sha"] == head_sha
    assert payload["changes"] == {
        "new_uncovered": [{"path": "gateway/renamed.go", "lines": [8]}],
        "regressed": [{"path": "gateway/renamed.go", "lines": [5]}],
        "gained": [
            {"path": "gateway/renamed.go", "lines": [4, 6]},
            {"path": "gateway/added.go", "lines": [2]},
        ],
        "head_only_measured": [
            {"path": "gateway/added.go"},
            {"path": "gateway/now_linked.go"},
        ],
        "base_only_measured": [{"path": "gateway/deleted.go"}],
    }
    assert (payload["patch"]["covered"], payload["patch"]["total"]) == (2, 3)
    assert payload["patch"]["unmeasured"] == [
        {"path": "gateway/unlinked.go", "lines": 1}
    ]
    body = tmp_path / "comment.md"
    assert report_main(["--json", str(path), "--out-md", str(body)]) == 0
    for text in (
        "<!-- wing-probe-coverage -->",
        "Go 集成覆盖率",
        "5 / 6",
        "6 / 8",
        "-8.33",
        "2 / 3",
        "未覆盖的改动行</b>：1 行 / 1 个文件",
        "新增未覆盖行",
        "掉了的覆盖",
        "新增覆盖",
        "gateway/unlinked.go",
    ):
        assert text in body.read_text()

    assert body.read_text().count("可能含时序噪声") == 3
    assert "测量噪声" not in body.read_text()
    assert "`gateway/renamed.go` | 5" in body.read_text()

    calls.clear()
    same_path = tmp_path / "same.json"
    assert (
        ab.main(
            [
                *args,
                "--base-ref",
                head_sha,
                "--workdir",
                str(tmp_path / "same"),
                "--out-json",
                str(same_path),
            ]
        )
        == 0
    )
    assert calls == [(base_tree, head_sha), (repo, head_sha)]
    same = json.loads(same_path.read_text())
    assert same["base"]["totals"] == same["head"]["totals"]
    assert same["base"]["evidence"] != same["head"]["evidence"]
    assert same["patch"]["total"] == 0

    def fail_base(
        tree: Path, evidence: Path, sha: str
    ) -> tuple[dict[str, Any], ab.LineCounts]:
        if sha == base_sha:
            return {"sha": sha, "error": "missing coverage-go.out"}, {}
        return measure(tree, evidence, sha)

    monkeypatch.setattr(ab, "measure", fail_base)
    failed_path = tmp_path / "failed.json"
    assert (
        ab.main(
            [
                *args,
                "--base-ref",
                target_sha,
                "--workdir",
                str(tmp_path / "failed"),
                "--out-json",
                str(failed_path),
            ]
        )
        == 1
    )
    assert (
        report_main(
            [
                "--json",
                str(failed_path),
                "--out-md",
                str(tmp_path / "partial.md"),
                "--measure-result",
                "failure",
            ]
        )
        == 1
    )
    partial = (tmp_path / "partial.md").read_text()
    assert "missing coverage-go.out" in partial and "2 / 3" in partial
    assert "掉了的覆盖" not in partial

    calls.clear()
    missing_path = tmp_path / "missing.json"
    assert (
        ab.main(
            [
                *args,
                "--base-ref",
                "f" * 40,
                "--workdir",
                str(tmp_path / "missing"),
                "--out-json",
                str(missing_path),
            ]
        )
        == 1
    )
    assert calls == [(repo, head_sha)]
    missing = json.loads(missing_path.read_text())
    assert "baseline_gap" not in missing and missing["errors"]
    assert "patch" not in missing and missing["head"] == payload["head"]
    assert (
        report_main(
            ["--json", str(missing_path), "--out-md", str(body), "--base-sha", "f" * 40]
        )
        == 1
    )
    assert "6 / 8" in body.read_text() and "git rev-parse failed" in body.read_text()


def test_noise_notes_preserve_small_deltas_and_all_line_buckets() -> None:
    stats = dict(total=10000, covered=5000, files=1, nodes=4, scenarios=3, processes=4)
    payload = {
        "merge_base": "base",
        "head_sha": "head",
        "base": {"totals": stats},
        "head": {"totals": stats | {"covered": 5003}},
        "changes": {
            "regressed": [{"path": "a.go", "lines": list(range(1, NOISE_LINES + 1))}],
            "gained": [{"path": "b.go", "lines": list(range(1, NOISE_LINES + 2))}],
            "new_uncovered": [],
            "base_only_measured": [],
            "head_only_measured": [],
        },
    }
    body = "\n".join(render_go(payload, []))
    assert "+0.03 个百分点" in body and "测量噪声" in body
    assert "覆盖行 +3，可执行行 +0" in body
    assert body.count("可能含时序噪声") == 1
    assert "15 行 / 1 个文件" in body and "`a.go` | 1-15" in body
    assert "16 行 / 1 个文件" in body and "`b.go` | 1-16" in body


def test_preserves_unregistered_files(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    repo = git_fixture(tmp_path / "repo")
    (repo / "gateway").mkdir()
    standalone_project(repo)
    sha = commit(repo, "base")
    scratch = tmp_path / "base"
    scratch.mkdir()
    marker = scratch / "keep"
    marker.write_text("unrelated")
    monkeypatch.setattr(
        ab,
        "measure",
        lambda tree, evidence, sha: ({"sha": sha, "error": "head failed"}, {}),
    )
    output = tmp_path / "ab.json"
    assert (
        ab.main(
            [
                "--base-ref",
                sha,
                "--head-worktree",
                str(repo),
                "--workdir",
                str(tmp_path),
                "--out-json",
                str(output),
            ]
        )
        == 1
    )
    assert marker.read_text() == "unrelated"
    errors = json.loads(output.read_text())["errors"]
    assert "already exists" in errors[0] and "head failed" in errors[1]


def test_lf_alignment_keeps_regressions_after_bare_cr(tmp_path: Path) -> None:
    repo = git_fixture(tmp_path / "repo")
    source = repo / "gateway/example.go"
    source.parent.mkdir()
    original = (
        b'package main\nfunc main() {\n// old\nprintln("start")\nprintln("kept")\n}\n'
    )
    source.write_bytes(original)
    base = commit(repo, "base")
    source.write_bytes(original.replace(b"// old", b"// new text\xff\r@@ -5 +5 @@"))
    head = commit(repo, "bare CR")
    path = "gateway/example.go"
    changes = ab.compare(repo, base, head, {path: {5: 0}}, {path: {5: 1}})["changes"]
    assert changes["regressed"] == [{"path": path, "lines": [5]}]


@pytest.mark.parametrize(
    ("payload", "download", "message"),
    [
        (None, "failure", "对比归档下载结果"),
        (None, "skipped", "没有上传对比归档"),
        (None, "success", "对比数据读取失败"),
        ("{}", "success", "对比数据为空"),
        ("broken", "success", "对比数据读取失败"),
        ('{"errors":"wrong"}', "success", "Go 对比错误字段格式无效"),
    ],
)
def test_report_failure_has_a_publishable_body(
    tmp_path: Path, payload: str | None, download: str, message: str
) -> None:
    path = tmp_path / "comparison.json"
    if payload is not None:
        path.write_text(payload)
    body = tmp_path / "comment.md"
    assert (
        report_main(
            [
                "--json",
                str(path),
                "--out-md",
                str(body),
                "--download-result",
                download,
            ]
        )
        == 1
    )
    assert body.read_text().startswith("<!-- wing-probe-coverage -->\n")
    assert message in body.read_text()


def workflow_config(filename: str = "probe-coverage.yml") -> dict[str, Any]:
    path = Path(__file__).resolve().parents[2] / ".github/workflows" / filename
    return yaml.load(path.read_text(), Loader=yaml.BaseLoader)


def test_workflow_reads_probe_check_caches() -> None:
    producer = workflow_config("ci.yml")["jobs"]["probe-check"]
    consumer = workflow_config()["jobs"]["base"]
    writer, reader = (
        {step["uses"]: step for step in job["steps"] if "uses" in step}
        for job in (producer, consumer)
    )
    push = "github.event_name == 'push' && github.ref_name == github.event.repository.default_branch"
    restore = writer["actions/cache/restore@v5"]
    save = writer["actions/cache/save@v5"]
    outputs = f"steps.{restore['id']}.outputs"
    key = f"{outputs}.cache-primary-key"
    assert save["if"].strip() == f"{push} && {key} && {outputs}.cache-hit != 'true'"
    assert save["with"]["key"] == "${{ " + key + " }}"
    assert save["with"]["path"] == restore["with"]["path"]
    for field in ("key", "path"):
        assert (
            reader["actions/cache/restore@v5"]["with"][field] == restore["with"][field]
        )

    rust = "Swatinem/rust-cache@v2"
    assert writer[rust]["with"]["save-if"] == "${{ " + push + " }}"
    assert reader[rust]["with"]["shared-key"] == writer[rust]["with"]["shared-key"]
    assert writer["actions/checkout@v4"]["with"].get("path", ".") == "."
    assert reader[rust]["with"]["workspaces"] == writer[rust]["with"].get(
        "workspaces", ". -> target"
    )
    assert producer["env"]["CARGO_INCREMENTAL"] == consumer["env"]["CARGO_INCREMENTAL"]
    uv = "astral-sh/setup-uv@v6"
    assert writer[uv]["with"]["save-cache"] == "${{ " + push + " }}"
    assert (
        reader[uv]["with"]["cache-dependency-glob"]
        == writer[uv]["with"]["cache-dependency-glob"]
    )


def test_workflow_dispatch_and_pr_routing() -> None:
    config = workflow_config()
    assert set(config["on"]) == {"pull_request", "workflow_dispatch"}
    branches = config["on"]["pull_request"]["branches"]
    assert branches == ["develop", "develop-v2"]
    assert "paths" not in config["on"]["pull_request"]
    assert "edited" in config["on"]["pull_request"]["types"]
    jobs = config["jobs"]
    assert "!github.event.pull_request.draft" in jobs["resolve"]["if"]
    assert config["permissions"] == {"contents": "read"}
    readers = ("base", "head", "selftest", "measure", "report")
    assert all("permissions" not in jobs[job] for job in readers)
    assert jobs["publish"]["permissions"] == {
        "contents": "read",
        "pull-requests": "write",
    }
    assert "needs.resolve.outputs.is_fork == 'false'" in jobs["publish"]["if"]
    assert (
        jobs["resolve"]["outputs"]["trusted_base"]
        == "${{ steps.pr.outputs.trusted_base }}"
    )
    assert (
        jobs["publish"]["steps"][0]["with"]["ref"]
        == "${{ needs.resolve.outputs.base_sha }}"
    )
    script = jobs["resolve"]["steps"][0]["with"]["script"]
    actions = {
        name: {step["uses"]: step for step in jobs[name]["steps"] if "uses" in step}
        for name in ("selftest", "measure", "base", "head")
    }
    for name, steps in actions.items():
        assert steps["actions/setup-go@v6"]["with"]["cache"] == "false"
        assert not any(
            action.startswith(("actions/cache@", "actions/cache/save@"))
            for action in steps
        )
        assert ("actions/cache/restore@v5" in steps) == (name in ("base", "head"))
    side = actions["base"]
    uv = side["astral-sh/setup-uv@v6"]
    assert uv == actions["selftest"]["astral-sh/setup-uv@v6"]
    assert uv["with"]["save-cache"] == "false"
    restore = side["actions/cache/restore@v5"]
    assert "restore-keys" not in restore["with"]
    rust = side["Swatinem/rust-cache@v2"]
    assert rust["if"] == restore["if"]
    assert rust["with"]["save-if"] == "false"
    for name in ("base", "head"):
        job = jobs[name]
        assert job["needs"] == "resolve"
        assert job["env"]["GO_PROBE_STRICT"] == "1"
        assert job["env"]["PROBE_WORKERS"] == "8"
        assert job["env"]["CARGO_INCREMENTAL"] == "0"
    node = """
    const {script, cases, group, branches, conditions, uvCache, uvGuard, buildGuard} = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
    const assert = require('node:assert/strict');
    const AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;
    const resolve = new AsyncFunction('context', 'core', 'github', script);
    const format = (pattern, number) => pattern.replace('{0}', number);
    const compile = expression => new Function('github', 'inputs', 'needs', 'format', 'hashFiles',
      'return (' + expression.split('${{')[1].split('}}')[0] + ')');
    const concurrency = compile(group);
    const enabled = (job, needs) => new Function('needs', 'always', 'cancelled',
      'return (' + conditions[job] + ')')(needs, () => true, () => false);
    (async () => {
      for (const [eventName, target, action, retarget, fork, expected] of cases) {
        const pr = {number: 42, state: 'open', draft: eventName === 'workflow_dispatch',
          base: {ref: target, sha: 'b'.repeat(40), repo: {full_name: 'base/repo'}},
          head: {sha: 'a'.repeat(40), repo: {full_name: fork ? 'fork/repo' : 'base/repo'}}};
        const context = {eventName, repo: {owner: 'base', repo: 'repo'}, payload: {
          action, changes: retarget ? {base: {ref: {from: 'previous'}}} : {title: {from: 'old'}},
          ...(eventName === 'pull_request' ? {pull_request: pr} : {inputs: {pr_number: '42'}})
        }};
        const outputs = {};
        await resolve(context, {setOutput: (k, v) => outputs[k] = v,
          setFailed: () => outputs.failed = true}, {rest: {pulls: {get: async () => {
            assert.equal(eventName, 'workflow_dispatch');
            return {data: pr};
          }}}});
        assert.equal(outputs.pr_number ?? (outputs.failed ? 'failed' : 'skip'), expected);
        const trusted = branches.includes(target);
        if (outputs.pr_number) assert.deepEqual(outputs, {pr_number: '42', trusted_base: String(trusted),
          head_sha: 'a'.repeat(40), base_sha: 'b'.repeat(40), base_ref: target, is_fork: String(fork)});
        const event = {pull_request: {}, ...context.payload,
          changes: {base: {ref: retarget ? {from: 'previous'} : {}}}};
        const gh = {event, run_id: 'run'};
        const dispatch = eventName === 'workflow_dispatch';
        assert.equal(concurrency(gh, {pr_number: '42'}, {}, format),
          action === 'edited' && !retarget ? 'ignored-run' : dispatch ? '42' : 42);
        if (outputs.pr_number) {
          const needs = {resolve: {outputs}, report: {outputs: {body_id: '123'}}};
          for (const job of ['base','head','selftest','measure']) assert.equal(enabled(job, needs), true);
          assert.equal(enabled('report', needs), true);
          assert.equal(enabled('publish', needs), trusted && !fork, `${eventName} ${target} fork=${fork}`);
          needs.report.outputs.body_id = '';
          assert.equal(enabled('publish', needs), false);
          const check = (expression, absent) => compile(expression)(gh, {}, needs, format,
            file => file === absent ? '' : 'digest');
          assert.equal(check(uvGuard), true);
          assert.equal(check(uvCache), !fork);
          assert.equal(check(buildGuard), !fork);
          assert.equal(check(uvGuard, 'libs/wing-probe/uv.lock'), false);
          assert.equal(check(buildGuard, 'libs/wing-probe/uv.lock'), false);
          assert.equal(check(buildGuard, 'gateway/go.mod'), false);
          for (const change of [{head: {...pr.head, sha: 'HEAD'}},
                                 {base: {...pr.base, repo: {full_name: 'other/repo'}}}]) {
            const bad = {...pr, ...change};
            const rejected = {};
            await resolve({...context, payload: {...context.payload, pull_request: bad}},
              {setFailed: () => rejected.failed = true},
              {rest: {pulls: {get: async () => ({data: bad})}}});
            assert.equal(rejected.failed, true);
          }
        }
      }
    })().catch(e => { console.error(e); process.exitCode = 1; });
    """
    cases = [
        ["pull_request", "develop", "opened", False, False, "42"],
        ["pull_request", "develop-v2", "ready_for_review", False, True, "42"],
        ["pull_request", "develop-v2", "edited", True, False, "42"],
        ["pull_request", "develop", "edited", False, False, "skip"],
        ["workflow_dispatch", "develop", "", False, False, "42"],
        ["workflow_dispatch", "develop-v2", "", False, False, "42"],
        ["workflow_dispatch", "develop", "", False, True, "42"],
        ["workflow_dispatch", "Develop", "", False, False, "42"],
        ["workflow_dispatch", "develop-v2-test", "", False, False, "42"],
        ["workflow_dispatch", "other", "", False, False, "42"],
    ]
    subprocess.run(
        ["node", "-e", node],
        input=json.dumps(
            {
                "script": script,
                "cases": cases,
                "group": config["concurrency"]["group"],
                "uvCache": uv["with"]["enable-cache"],
                "uvGuard": "${{ " + uv["if"] + " }}",
                "buildGuard": "${{ " + restore["if"] + " }}",
                "branches": branches,
                "conditions": {
                    name: jobs[name]["if"] for name in (*readers, "publish")
                },
            }
        ),
        text=True,
        check=True,
    )

    for job in jobs.values():
        for step in job["steps"]:
            if "run" in step:
                subprocess.run(["bash", "-n"], input=step["run"], text=True, check=True)
            if step.get("uses", "").startswith("actions/checkout@"):
                assert step["with"]["persist-credentials"] == "false"


def test_load_measurement_rejects_absent_empty_or_non_go_evidence(
    tmp_path: Path,
) -> None:
    with pytest.raises(FileNotFoundError, match=ab.EXECUTION):
        ab.load_measurement(tmp_path, tmp_path, "sha")
    path = tmp_path / ab.EXECUTION
    strict = {
        "target": "go",
        "binary": "/go",
        "pytest_exit": 0,
        "expected": [NODE],
        "collected": [NODE],
        "observed": [{"nodeid": NODE, "phase": "call", "outcome": "passed"}],
        "gateways": {NODE: [["gateway", "/go"]]},
    }
    path.write_text(json.dumps(strict | {"target": "python"}))
    with pytest.raises(ValueError, match="expected go exit 0"):
        ab.load_measurement(tmp_path, tmp_path, "sha")
    path.write_text(json.dumps(strict | {"gateways": {}}))
    with pytest.raises(ValueError, match=NODE):
        ab.load_measurement(tmp_path, tmp_path, "sha")
    for change, message in (
        ({"collected": [NODE, NODE]}, "collected: 1 duplicates"),
        ({"expected": [NODE, NODE]}, "expected: 1 duplicates"),
        ({"observed": strict["observed"] * 2}, "observed: 1 duplicates"),
        (
            {"observed": [dict(nodeid=NODE, phase="call", outcome="skipped")]},
            "skipped",
        ),
        (
            {
                "observed": [
                    dict(nodeid=NODE, phase="call", outcome="passed", wasxfail="")
                ]
            },
            "wasxfail",
        ),
        ({"gateways": {NODE: [["gateway", "/other"]]}}, "expected /go"),
        ({"pytest_exit": 1}, "exit 0"),
    ):
        path.write_text(json.dumps(strict | change))
        with pytest.raises(ValueError, match=message):
            ab.load_measurement(tmp_path, tmp_path, "sha")
    strict["coverage"] = {
        "commit": "sha",
        "processes": {"10": NODE},
        "binary_sha256": "a" * 64,
        "profile_sha256": hashlib.sha256(b"mode: atomic\n").hexdigest(),
    }
    path.write_text(
        json.dumps({key: value for key, value in strict.items() if key != "target"})
    )
    with pytest.raises(ValueError, match="expected go exit 0, got None"):
        ab.load_measurement(tmp_path, tmp_path, "sha")
    extra = dict(strict["coverage"], processes={"10": NODE, "11": NODE})
    path.write_text(json.dumps(strict | {"coverage": extra}))
    with pytest.raises(ValueError, match="tracked 2 Go processes, expected 1"):
        ab.load_measurement(tmp_path, tmp_path, "sha")
    path.write_text(json.dumps(strict))
    with pytest.raises(ValueError, match="built from"):
        ab.load_measurement(tmp_path, tmp_path, "other")
    with pytest.raises(FileNotFoundError, match=ab.PROFILE):
        ab.load_measurement(tmp_path, tmp_path, "sha")
    profile = tmp_path / ab.PROFILE
    profile.touch()
    with pytest.raises(ValueError, match="expected atomic"):
        ab.load_measurement(tmp_path, tmp_path, "sha")
    (tmp_path / "gateway").mkdir()
    (tmp_path / "gateway/go.mod").write_text(
        "module selftest.invalid/gateway\n\ngo 1.26.0\n"
    )
    (tmp_path / "gateway/main.go").write_text("package main\nfunc main() {}\n")
    profile.write_text("mode: atomic\ntampered\n")
    with pytest.raises(ValueError, match="digest mismatch"):
        ab.load_measurement(tmp_path, tmp_path, "sha")
    profile.write_text("mode: atomic\n")
    with pytest.raises(ValueError, match="empty Go coverage profile"):
        ab.load_measurement(tmp_path, tmp_path, "sha")


def test_publish_rechecks_live_pr_before_using_sticky_client() -> None:
    steps = workflow_config()["jobs"]["publish"]["steps"]
    guard, upsert = steps[-2:]
    assert guard["id"] == "current"
    assert upsert["if"] == "steps.current.outputs.current == 'true'"
    node = """
    const script = require('node:fs').readFileSync(0, 'utf8');
    const assert = require('node:assert/strict');
    const AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;
    const verify = new AsyncFunction('context', 'core', 'github', script);
    const repo = {full_name: 'base/repo'};
    const fork = {full_name: 'fork/repo'};
    const pr = {state: 'open', draft: false, base: {sha: 'base', ref: 'develop', repo}, head: {sha: 'head', repo}};
    const cases = [
      ['pull_request', {}, true],
      ['pull_request', {base: {sha: 'base', ref: 'develop-v2', repo}}, false],
      ['pull_request', {base: {sha: 'base', ref: 'another-branch', repo}}, false],
      ['pull_request', {base: {sha: 'moved', ref: 'develop', repo}}, false],
      ['pull_request', {head: {sha: 'updated', repo}}, false],
      ['pull_request', {head: {sha: 'head', repo: fork}}, false],
      ['pull_request', {base: {sha: 'base', ref: 'develop', repo: fork}}, false],
      ['pull_request', {state: 'closed'}, false],
      ['pull_request', {draft: true}, false],
      ['workflow_dispatch', {draft: true}, true],
    ];
    (async () => {
      for (const [eventName, changes, expected] of cases) {
        const context = {eventName, repo: {owner: 'base', repo: 'repo'}};
        const result = {};
        const core = {setOutput: (key, value) => result[key] = value, notice: () => {}};
        const github = {rest: {pulls: {get: async input => {
          assert.deepEqual(input, {owner: 'base', repo: 'repo', pull_number: 42});
          return {data: {...pr, ...changes}};
        }}}};
        await verify(context, core, github);
        assert.deepEqual(result, {current: String(expected)});
      }
      process.env.BASE_REF = 'develop-v2';
      const context = {eventName: 'workflow_dispatch', repo: {owner: 'base', repo: 'repo'}};
      const core = {setOutput: (key, value) => assert.equal(value, 'true')};
      const github = {rest: {pulls: {get: async () => ({data: {...pr, base: {sha: 'base', ref: 'develop-v2', repo}}})}}};
      await verify(context, core, github);
    })().catch(error => { console.error(error); process.exitCode = 1; });
    """
    subprocess.run(
        ["node", "-e", node],
        input=guard["with"]["script"],
        text=True,
        check=True,
        env=dict(
            os.environ,
            PR_NUMBER="42",
            BASE_REF="develop",
            BASE_SHA="base",
            HEAD_SHA="head",
        ),
    )


def test_workflow_artifact_contract() -> None:
    jobs = workflow_config()["jobs"]
    for name in ("base", "head"):
        job = jobs[name]
        upload = job["steps"][-1]
        assert upload["uses"] == "actions/upload-artifact@v4"
        assert upload["with"]["retention-days"] == "30"
        assert "always()" in upload["if"] and "!cancelled()" in upload["if"]
        assert (
            upload["with"]["name"]
            == "probe-coverage-${{ github.job }}-attempt-${{ github.run_attempt }}"
        )
        assert (
            job["outputs"]["artifact_id"] == "${{ steps.upload.outputs.artifact-id }}"
        )
        assert set(Path(line).name for line in upload["with"]["path"].splitlines()) == {
            "side.json",
            ab.PROFILE,
            ab.EXECUTION,
            "collection.log",
        }
    assert set(jobs["measure"]["needs"]) == {"resolve", "selftest", "base", "head"}
    assert "always()" in jobs["measure"]["if"]
    downloads = [
        step
        for step in jobs["measure"]["steps"]
        if step.get("uses") == "actions/download-artifact@v4"
    ]
    assert len(downloads) == 2
    for step, side in zip(downloads, ("base", "head"), strict=True):
        assert (
            "always()" in step["if"]
            and f"needs.{side}.outputs.artifact_id != ''" in step["if"]
        )
        assert step["with"] == {
            "artifact-ids": "${{ needs." + side + ".outputs.artifact_id }}",
            "path": f"ab/evidence/{side}",
            "merge-multiple": "true",
        }
    propagate = jobs["measure"]["steps"][-2]
    assert "always()" in propagate["if"] and "exit 1" in propagate["run"]
    for name in ("base", "head", "selftest"):
        assert f"needs.{name}.result != 'success'" in propagate["if"]
    upload = jobs["measure"]["steps"][-1]
    assert "always()" in upload["if"] and "github.run_attempt" in upload["with"]["name"]
    assert upload["with"]["retention-days"] == "14"
    assert upload["with"]["path"].splitlines() == [
        "ab/probe-coverage-ab.json",
        "ab/evidence/*/coverage-go.out",
        "ab/evidence/*/probe-go-execution.json",
        "ab/evidence/*/collection.log",
    ]


def archive_comparison(
    scratch: Path, artifacts: Path, patterns: list[str], missing: str, fail: str
) -> None:
    for pattern in patterns:
        for source in scratch.glob(pattern):
            dest = artifacts / source.relative_to(scratch / "ab")
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, dest)
    for side in ("base", "head"):
        files = artifacts / "evidence" / side
        if side == missing:
            assert not files.exists()
            continue
        expected = {ab.EXECUTION, "collection.log"}
        if fail != side:
            expected.add(ab.PROFILE)
        assert {f.name for f in files.iterdir()} == expected


def test_workflow_measures_each_tree_and_preserves_failures(tmp_path: Path) -> None:
    jobs = workflow_config()["jobs"]
    for name in ("base", "head", "measure"):
        tools_checkout, checkout = [
            step["with"]
            for step in jobs[name]["steps"]
            if step.get("uses") == "actions/checkout@v4"
        ]
        assert checkout["ref"] == "${{ needs.resolve.outputs.head_sha }}"
        assert checkout["fetch-depth"] == "0"
        assert tools_checkout["ref"] == "${{ github.workflow_sha }}"
        assert checkout.get("path", ".") == ("head" if name == "measure" else ".")
        assert tools_checkout["path"] == "tools"
    assert jobs["head"]["steps"] == jobs["base"]["steps"]
    assert jobs["head"]["env"] == jobs["base"]["env"]
    steps = {step.get("name"): step for step in jobs["base"]["steps"]}
    detach = steps["Checkout merge-base"]
    assert detach["if"] == "github.job == 'base'"
    side_steps = jobs["base"]["steps"]
    assert any(
        step.get("uses") == "actions/cache/restore@v5"
        for step in side_steps[side_steps.index(detach) + 1 :]
    )
    measure = steps["Measure pinned Go coverage"]
    assert measure["env"]["SIDE"] == "${{ github.job }}"
    assert jobs["selftest"]["steps"][0]["with"]["ref"] == "${{ github.workflow_sha }}"
    selftest = jobs["selftest"]["steps"][-1]
    combine = next(
        step
        for step in jobs["measure"]["steps"]
        if step.get("name") == "Verify and compare pinned evidence"
    )
    compose = next(
        step
        for step in jobs["report"]["steps"]
        if step.get("name") == "Compose the comment body"
    )
    repo = git_fixture(tmp_path / "head")
    legacy = repo / "scripts/ci"
    legacy.mkdir(parents=True)
    (legacy / "probe_coverage_ab.py").write_text(
        "raise AssertionError('obsolete driver')"
    )
    (repo / ".gitignore").write_text(".venv/\ntarget/\n")
    no_go = commit(repo, "no gateway")
    gateway = repo / "gateway"
    gateway.mkdir()
    (gateway / "go.mod").touch()
    old = commit(repo, "old gateway")
    standalone_project(repo)
    main = gateway / "cmd/wing-gateway/main.go"
    main.parent.mkdir(parents=True)
    main.write_text(SOURCE)
    (repo / "Makefile").write_text(
        "build-probe-wing:\n\tmkdir -p target/debug\n\ttouch target/debug/wing\n\tchmod +x target/debug/wing\n"
    )
    base = commit(repo, "standalone probe")
    main.write_text(SOURCE.replace("os.Exit(75)", "os.Exit(76)"))
    head = commit(repo, "new gateway")

    target_tip = ab.git(
        repo, "commit-tree", f"{base}^{{tree}}", "-p", base, "-m", "target tip"
    ).strip()
    tools = tmp_path / "tools"
    scripts = tools / "scripts/ci"
    shutil.copytree(
        Path(__file__).resolve().parent,
        scripts,
        ignore=shutil.ignore_patterns("__pycache__"),
    )
    uv = tmp_path / "uv"
    uv.write_text(r"""#!/bin/sh
set -eu
test "$*" = 'sync --project libs/wing-probe --locked'
printf '%s\n' "$PWD" >> "$SYNC_LOG"
mkdir -p libs/wing-probe/.venv/bin
ln -sf "$TEST_DRIVER" libs/wing-probe/.venv/bin/python
""")
    uv.chmod(0o755)
    driver = tmp_path / "driver"
    driver.write_text(
        f"#!{sys.executable}\n"
        + r"""
import json, os, subprocess, sys
from pathlib import Path
if sys.argv[1:3] == ['-m', 'pytest']:
    assert Path('scripts/ci/go_probe_coverage_selftest.py').is_file()
    sys.exit(0)
assert Path(sys.argv[1]) == Path(os.environ['RUNNER_TEMP']) / 'tools/scripts/ci/go_probe.py'
assert sys.argv[2:4] == ['--tree', str(Path.cwd())]
assert os.environ['WING_BIN'] == str(Path.cwd() / 'target/debug/wing')
assert os.environ['GO_PROBE_STRICT'] == '1'
assert sys.argv[-4:] == ['--dist', 'loadfile', '-n', os.environ['PROBE_WORKERS']]
binary = sys.argv[sys.argv.index('--binary') + 1]
report = Path(sys.argv[sys.argv.index('--execution-report') + 1])
root = Path(sys.argv[sys.argv.index('--coverage-dir') + 1])
node = 'scenarios/test_fixture.py::test_gateway'
process = subprocess.Popen([binary, 'locked'], env=dict(os.environ, GOCOVERDIR=str(root/'counters')))
assert process.wait(timeout=5) == (75 if report.parent.name == 'base' else 76)
(root/'spawns'/f'{process.pid}.json').write_text(json.dumps(node))
status = 9 if os.environ.get('FAIL_SIDE') == report.parent.name else 0
report.write_text(json.dumps(dict(
    target="go", binary=binary, pytest_exit=status, expected=[node], collected=[node],
    observed=[dict(nodeid=node, phase='call', outcome='failed' if status else 'passed')],
    gateways={node: [['gateway', binary]]}
)))
sys.exit(status)
"""
    )
    driver.chmod(0o755)
    sync = tmp_path / "sync.log"
    env = dict(
        os.environ,
        PATH=f"{tmp_path}:{os.environ['PATH']}",
        RUNNER_TEMP=str(tmp_path),
        SYNC_LOG=str(sync),
        TMPDIR=str(tmp_path),
        PROBE_WORKERS=jobs["head"]["env"]["PROBE_WORKERS"],
        TEST_DRIVER=str(driver),
        DOWNLOAD_RESULT="success",
        RUN_URL="https://example.invalid/run/1",
    )
    subprocess.run(["bash", "-c", selftest["run"]], cwd=tools, env=env, check=True)
    for name, target, reason, fail in (
        ("both", target_tip, "", ""),
        ("none", no_go, "没有 Go 网关", ""),
        ("old", old, "旧探针环境", ""),
        ("error", no_go, "没有 Go 网关", "head"),
        ("failed-base", target_tip, "", "base"),
        ("missing-lock", target_tip, "", "head"),
    ):
        scratch = tmp_path / name
        scratch.mkdir()
        evidence = scratch / "ab"
        (scratch / "tools").symlink_to(tools)
        history = scratch / "head"
        ab.git(repo, "worktree", "add", "--detach", str(history), head)
        missing_lock = name == "missing-lock"
        revision = head
        if missing_lock:
            (history / "libs/wing-probe/uv.lock").unlink()
            revision = commit(history, "remove probe lock")
        run_env = dict(
            env,
            HEAD_SHA=revision,
            BASE_SHA=target,
            FAIL_SIDE=fail,
            MEASURE_RESULT="failure" if fail else "success",
        )
        for side in ("base", "head"):
            checkout_tree = scratch / f"runner-{side}"
            ab.git(repo, "worktree", "add", "--detach", str(checkout_tree), revision)
            side_env = dict(
                run_env,
                SIDE=side,
                SCRATCH=str(scratch / f"scratch-{side}"),
            )
            if side == "base":
                subprocess.run(
                    ["bash", "-c", detach["run"]],
                    cwd=checkout_tree,
                    env=side_env,
                    check=True,
                )
            result = subprocess.run(
                ["bash", "-c", measure["run"]], cwd=checkout_tree, env=side_env
            )
            assert result.returncode == int(fail == side)
            assert ab.git(checkout_tree, "status", "--porcelain") == ""
            downloaded = evidence / "evidence" / side
            downloaded.mkdir(parents=True)
            paths = jobs[side]["steps"][-1]["with"]["path"]
            paths = paths.replace(
                "${{ steps.scratch.outputs.path }}", side_env["SCRATCH"]
            )
            for line in paths.replace("${{ github.job }}", side).splitlines():
                if (source := Path(line)).is_file():
                    shutil.copyfile(source, downloaded / source.name)
        result = subprocess.run(
            ["bash", "-c", combine["run"]], cwd=scratch, env=run_env
        )
        assert result.returncode == int(bool(fail))
        payload = evidence / "probe-coverage-ab.json"
        data = json.loads(payload.read_text())
        assert data["target_sha"] == target
        assert data["merge_base"] == (base if target == target_tip else target)
        assert data["head_sha"] == data["head"]["sha"] == revision
        assert bool(data["errors"]) == bool(fail)
        if missing_lock:
            assert "standalone locked Probe project" in data["head"]["error"]
            assert "totals" not in data["head"]
            assert not {"patch", "changes"}.intersection(data)
            assert data["base"]["sha"] == base and data["base"]["totals"]["covered"] > 0
        elif fail:
            failed = evidence / "evidence" / fail
            assert json.loads((failed / ab.EXECUTION).read_text())["pytest_exit"] == 9
            assert "exited 9" in data["errors"][0] and "totals" not in data[fail]
            assert "exit status 9" in (failed / "collection.log").read_text()
        if fail != "head":
            head_report = json.loads(
                (evidence / "evidence/head" / ab.EXECUTION).read_text()
            )
            assert data["head"]["totals"]["covered"] > 0
            assert head_report["coverage"]["commit"] == head
        if reason:
            assert not {"base", "patch", "changes"}.intersection(data)
            assert [file.name for file in (evidence / "evidence/base").iterdir()] == [
                "side.json"
            ]
        elif fail == "base":
            assert data["patch"]["covered"] == data["patch"]["total"] == 1
            assert "changes" not in data
        elif not missing_lock:
            assert data["base"]["sha"] == base
            assert data["base"]["totals"]["covered"] > 0
            assert data["patch"]["covered"] == data["patch"]["total"] == 1
            base_report = json.loads(
                (evidence / "evidence/base" / ab.EXECUTION).read_text()
            )
            assert base_report["coverage"]["commit"] == base
            assert (
                base_report["coverage"]["binary_sha256"]
                != head_report["coverage"]["binary_sha256"]
            )
        artifacts = tools / "artifacts"
        patterns = jobs["measure"]["steps"][-1]["with"]["path"].splitlines()
        missing = "head" if missing_lock else "base" if reason else ""
        archive_comparison(scratch, artifacts, patterns, missing, fail)
        result = subprocess.run(["bash", "-c", compose["run"]], cwd=tools, env=run_env)
        assert result.returncode == int(bool(fail))
        body = (tools / "comment.md").read_text()
        assert ("无可比基线" in body) == bool(reason)
        assert reason in body and ("增量（集成" in body) == (not reason)
        assert ("❌" in body) == bool(fail)
        if missing_lock:
            totals = data["base"]["totals"]
            assert "standalone locked Probe project" in body
            assert "与事件提交不一致" not in body
            assert f"{totals['covered']} / {totals['total']}" in body
        if fail != "head":
            assert f"{data['head']['totals']['covered']} / " in body
        shutil.rmtree(artifacts)
    assert sync.read_text().splitlines() == [
        str(tools),
        str(tmp_path / "both/runner-base"),
        *(
            str(tmp_path / name / "runner-head")
            for name in ("both", "none", "old", "error")
        ),
        str(tmp_path / "failed-base/runner-base"),
        str(tmp_path / "failed-base/runner-head"),
        str(tmp_path / "missing-lock/runner-base"),
    ]
    assert ab.git(repo, "status", "--porcelain") == ""
    assert (
        report_main(
            [
                "--json",
                str(tmp_path / "none/ab/probe-coverage-ab.json"),
                "--head-sha",
                base,
                "--out-md",
                str(tmp_path / "stale.md"),
            ]
        )
        == 1
    )
    assert "与事件提交不一致" in (tmp_path / "stale.md").read_text()

    work = tmp_path / "both/ab"
    local = tmp_path / "local.json"
    subprocess.run(
        [
            sys.executable,
            scripts / "probe_coverage_ab.py",
            "--base-ref",
            target_tip,
            "--head-ref",
            head,
            "--head-worktree",
            repo,
            "--workdir",
            tmp_path / "local",
            "--out-json",
            local,
        ],
        env=dict(env, PROBE_WORKERS="2"),
        check=True,
    )
    assert local.read_bytes() == (work / "probe-coverage-ab.json").read_bytes()
    assert_rejects_damaged_evidence(repo, work, target_tip, base, head)


def assert_rejects_damaged_evidence(
    repo: Path, work: Path, target_tip: str, base: str, head: str
) -> None:
    payload = work / "probe-coverage-ab.json"
    original = json.loads(payload.read_text())
    for side, filename, change, message in (
        ("base", "side.json", None, "side.json"),
        ("head", "side.json", head, "head_sha"),
        ("base", "side.json", target_tip, "target_sha"),
        ("base", "side.json", base, "summary"),
        ("head", ab.EXECUTION, head, "built from"),
        ("base", ab.PROFILE, "atomic", "atomic"),
        ("base", "collection.log", None, "collection.log"),
        ("base", ab.EXECUTION, "profile_sha256", "invalid"),
    ):
        path = work / "evidence" / side / filename
        raw = path.read_text()
        if change:
            assert change in raw
            path.write_text(raw.replace(change, "f" * len(change)))
        else:
            path.unlink()
        assert (
            ab.main(
                [
                    "--combine",
                    "--base-ref",
                    target_tip,
                    "--head-ref",
                    head,
                    "--head-worktree",
                    str(repo),
                    "--workdir",
                    str(work),
                    "--out-json",
                    str(payload),
                ]
            )
            == 1
        )
        partial = json.loads(payload.read_text())
        other = "head" if side == "base" else "base"
        assert message in partial[side]["error"]
        assert partial[other] == original[other]
        assert "changes" not in partial and ("patch" in partial) == (side == "base")
        path.write_text(raw)
