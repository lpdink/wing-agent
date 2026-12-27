"""Run with the tree's Python and pytest against the installed Go toolchain."""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import signal
import subprocess
from pathlib import Path
from typing import Any

import pytest
import yaml

from go_probe_coverage import (
    GATEWAY_PACKAGE,
    HOOK_NAME,
    build_gateway,
    convert_profile,
    prepare_module,
    save_profile,
    verify_counters,
)
from go_probe_execution import track_coverage_processes
import probe_coverage_go_ab as ab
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
    report.write_text(json.dumps({"gateways": {NODE: [["gateway", str(binary)]] * 2}}))
    assert verify_counters(tmp_path, report) == 3
    profile = tmp_path / ab.PROFILE
    convert_profile(tmp_path, profile)
    strict = {
        "target": "go",
        "binary": str(binary),
        "pytest_exit": 0,
        "expected": [NODE],
        "collected": [NODE],
        "observed": [{"nodeid": NODE, "phase": "call", "outcome": "passed"}],
        "gateways": {NODE: [["gateway", str(binary)]]},
    }
    (tmp_path / ab.EXECUTION).write_text(json.dumps(strict))
    with monkeypatch.context() as profile_env:
        profile_env.setenv("CGO_ENABLED", "1")
        summary, counts = ab.load_measurement(source.parent, tmp_path)
        assert os.environ["CGO_ENABLED"] == "1"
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
    assert verify_counters(tmp_path, report) == 1
    for pid in (10, 11):
        unexpected = counters / f"covcounters.{digest}.{pid}.2"
        unexpected.write_bytes(b"unexpected")
        with pytest.raises(ValueError, match="unexpected or duplicate"):
            verify_counters(tmp_path, report)
        unexpected.unlink()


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


def test_go_ab_uses_pinned_git_history_and_renders_all_buckets(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    repo = git_fixture(tmp_path / "repo")
    gateway = repo / "gateway"
    gateway.mkdir()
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
        }
        return {"sha": sha, "totals": totals, "evidence": evidence.name}, counts

    monkeypatch.setattr(ab, "measure", measure)
    from probe_coverage_ab import main as ab_main

    path = tmp_path / "comparison.json"
    args = [
        "--backend",
        "go",
        "--head-worktree",
        str(repo),
        "--head-ref",
        head_sha,
        "--base-worktree",
        str(base_tree),
    ]
    assert (
        ab_main(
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
    assert (
        report_main(["--json", str(path), "--out-md", str(body), "--backend", "go"])
        == 0
    )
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
        ab_main(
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
    assert calls == [(repo, head_sha)]
    same = json.loads(same_path.read_text())
    assert same["base"] == same["head"]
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
        ab_main(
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
                "--backend",
                "go",
                "--measure-result",
                "failure",
            ]
        )
        == 1
    )
    partial = (tmp_path / "partial.md").read_text()
    assert "missing coverage-go.out" in partial and "2 / 3" in partial
    assert "掉了的覆盖" not in partial


def test_noise_notes_preserve_small_deltas_and_all_line_buckets() -> None:
    stats = dict(total=10000, covered=5000, files=1, nodes=4, scenarios=3)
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


def test_python_scratch_preserves_unregistered_files(tmp_path: Path) -> None:
    from probe_coverage_ab import materialize_worktree

    repo = git_fixture(tmp_path / "repo")
    (repo / "README.md").write_text("test")
    sha = commit(repo, "base")
    scratch = tmp_path / "base"
    scratch.mkdir()
    marker = scratch / "keep"
    marker.write_text("unrelated")
    with pytest.raises(SystemExit, match="fresh --workdir"):
        materialize_worktree(repo, scratch, sha)
    assert marker.read_text() == "unrelated"
    marker.unlink()
    materialize_worktree(repo, scratch, sha)
    assert (scratch / "README.md").read_text() == "test"
    ab.git(repo, "worktree", "remove", str(scratch))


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
        ('{"backend":"python"}', "success", "网关类型与本轮不符"),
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
                "--backend",
                "go",
                "--download-result",
                download,
            ]
        )
        == 1
    )
    assert body.read_text().startswith("<!-- wing-probe-coverage -->\n")
    assert message in body.read_text()


def workflow_config() -> dict[str, Any]:
    path = Path(__file__).resolve().parents[2] / ".github/workflows/probe-coverage.yml"
    return yaml.load(path.read_text(), Loader=yaml.BaseLoader)


def test_workflow_dispatch_and_pr_routing(tmp_path: Path) -> None:
    config = workflow_config()
    assert config["on"]["pull_request"]["branches"] == ["develop", "develop-v2"]
    assert "paths" not in config["on"]["pull_request"]
    assert "edited" in config["on"]["pull_request"]["types"]
    jobs = config["jobs"]
    assert "!github.event.pull_request.draft" in jobs["resolve"]["if"]
    assert config["permissions"] == {"contents": "read"}
    assert all("permissions" not in jobs[job] for job in ("measure", "report"))
    assert "needs.resolve.outputs.is_fork == 'false'" in jobs["publish"]["if"]
    assert (
        jobs["publish"]["steps"][0]["with"]["ref"]
        == "${{ needs.resolve.outputs.base_sha }}"
    )
    script = jobs["resolve"]["steps"][0]["with"]["script"]
    cache_inputs = [
        step["with"][key]
        for prefix, key in (
            ("astral-sh/setup-uv@", "enable-cache"),
            ("actions/setup-go@", "cache"),
        )
        for step in jobs["measure"]["steps"]
        if step.get("uses", "").startswith(prefix)
    ]
    assert len(cache_inputs) == 2
    node = """
    const {script, cases, group, cache} = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
    const assert = require('node:assert/strict');
    const AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;
    const resolve = new AsyncFunction('context', 'core', 'github', script);
    const format = (pattern, number) => pattern.replace('{0}', number);
    const compile = expression => new Function('github', 'inputs', 'needs', 'format',
      'return (' + expression.split('${{')[1].split('}}')[0] + ')');
    const concurrency = compile(group);
    (async () => {
      for (const [eventName, target, action, retarget, fork, expected] of cases) {
        const pr = {number: 42, state: 'open', draft: eventName === 'workflow_dispatch',
          base: {ref: target, sha: 'base'},
          head: {sha: 'head', repo: {full_name: fork ? 'fork/repo' : 'base/repo'}}};
        const context = {eventName, repo: {owner: 'base', repo: 'repo'}, payload: {
          action, changes: retarget ? {base: {ref: {from: 'previous'}}} : {title: {from: 'old'}},
          ...(eventName === 'pull_request' ? {pull_request: pr} : {inputs: {pr_number: '42'}})
        }};
        const outputs = {};
        await resolve(context, {setOutput: (k, v) => outputs[k] = v,
          setFailed: () => outputs.failed = true}, {rest: {pulls: {get: async () => ({data: pr})}}});
        assert.equal(outputs.backend ?? (outputs.failed ? 'failed' : 'skip'), expected);
        if (outputs.backend) assert.deepEqual(outputs, {backend: expected, pr_number: '42',
          head_sha: 'head', base_sha: 'base', base_ref: target, is_fork: String(fork)});
        const event = {pull_request: {}, ...context.payload,
          changes: {base: {ref: retarget ? {from: 'previous'} : {}}}};
        const gh = {event, run_id: 'run'};
        const dispatch = eventName === 'workflow_dispatch';
        assert.equal(concurrency(gh, {pr_number: '42'}, {}, format),
          action === 'edited' && !retarget ? 'ignored-run' : dispatch ? '42' : 42);
        if (dispatch && outputs.backend) {
          const needs = {resolve: {outputs}};
          for (const expression of cache) assert.equal(compile(expression)(gh, {}, needs, format), !fork);
        }
      }
    })().catch(e => { console.error(e); process.exitCode = 1; });
    """
    cases = [
        ["pull_request", "develop", "opened", False, False, "python"],
        ["pull_request", "develop-v2", "ready_for_review", False, True, "go"],
        ["pull_request", "develop-v2", "edited", True, False, "go"],
        ["pull_request", "develop-v2", "edited", False, False, "skip"],
        ["pull_request", "develop", "edited", True, False, "skip"],
        ["workflow_dispatch", "develop-v2", "", False, True, "go"],
        ["workflow_dispatch", "develop-v2", "", False, False, "go"],
        ["workflow_dispatch", "develop", "", False, True, "python"],
        ["workflow_dispatch", "develop", "", False, False, "python"],
        ["workflow_dispatch", "other", "", False, False, "failed"],
    ]
    subprocess.run(
        ["node", "-e", node],
        input=json.dumps(
            {
                "script": script,
                "cases": cases,
                "group": config["concurrency"]["group"],
                "cache": cache_inputs,
            }
        ),
        text=True,
        check=True,
    )

    scope = next(
        step["run"] for step in jobs["measure"]["steps"] if step.get("id") == "scope"
    )
    repo = git_fixture(tmp_path / "repo")
    (repo / "README.md").touch()
    base = commit(repo, "base")
    (repo / "README.md").write_text("documentation only\n")
    docs = commit(repo, "docs")
    (repo / "Makefile").touch()
    code = commit(repo, "scope")
    out = tmp_path / "outputs"
    for backend, event, head, eligible in (
        ("python", "pull_request", docs, "false"),
        ("python", "pull_request", code, "true"),
        ("python", "workflow_dispatch", docs, "true"),
        ("go", "pull_request", docs, "true"),
    ):
        out.write_text("")
        subprocess.run(
            ["bash", "-c", scope],
            cwd=repo,
            check=True,
            env={
                "PATH": "/usr/bin:/bin",
                "GITHUB_OUTPUT": str(out),
                "HOME": str(tmp_path),
                "BASE_SHA": base,
                "HEAD_SHA": head,
                "GITHUB_EVENT_NAME": event,
                "BACKEND": backend,
            },
        )
        assert out.read_text() == f"eligible={eligible}\n"


def test_load_measurement_rejects_absent_empty_or_non_go_evidence(
    tmp_path: Path,
) -> None:
    with pytest.raises(FileNotFoundError, match=ab.EXECUTION):
        ab.load_measurement(tmp_path, tmp_path)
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
        ab.load_measurement(tmp_path, tmp_path)
    path.write_text(json.dumps(strict | {"gateways": {}}))
    with pytest.raises(ValueError, match="expected /go"):
        ab.load_measurement(tmp_path, tmp_path)
    path.write_text(json.dumps(strict))
    with pytest.raises(FileNotFoundError, match=ab.PROFILE):
        ab.load_measurement(tmp_path, tmp_path)
    profile = tmp_path / ab.PROFILE
    profile.touch()
    with pytest.raises(ValueError, match="expected atomic"):
        ab.load_measurement(tmp_path, tmp_path)
    (tmp_path / "gateway").mkdir()
    (tmp_path / "gateway/go.mod").write_text(
        "module selftest.invalid/gateway\n\ngo 1.26.0\n"
    )
    (tmp_path / "gateway/main.go").write_text("package main\nfunc main() {}\n")
    profile.write_text("mode: atomic\n")
    with pytest.raises(ValueError, match="empty Go coverage profile"):
        ab.load_measurement(tmp_path, tmp_path)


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
    const pr = {state: 'open', draft: false, base: {ref: 'develop-v2', repo}, head: {sha: 'head', repo}};
    const cases = [
      ['pull_request', {}, true],
      ['pull_request', {base: {ref: 'develop', repo}}, false],
      ['pull_request', {base: {ref: 'another-branch', repo}}, false],
      ['pull_request', {head: {sha: 'updated', repo}}, false],
      ['pull_request', {head: {sha: 'head', repo: fork}}, false],
      ['pull_request', {base: {ref: 'develop-v2', repo: fork}}, false],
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
      process.env.BASE_REF = 'develop';
      const context = {eventName: 'workflow_dispatch', repo: {owner: 'base', repo: 'repo'}};
      const core = {setOutput: (key, value) => assert.equal(value, 'true')};
      const github = {rest: {pulls: {get: async () => ({data: {...pr, base: {ref: 'develop', repo}}})}}};
      await verify(context, core, github);
    })().catch(error => { console.error(error); process.exitCode = 1; });
    """
    subprocess.run(
        ["node", "-e", node],
        input=guard["with"]["script"],
        text=True,
        check=True,
        env=dict(os.environ, PR_NUMBER="42", BASE_REF="develop-v2", HEAD_SHA="head"),
    )


def test_workflow_measures_older_head_using_sibling_tool_tree(tmp_path: Path) -> None:
    job = workflow_config()["jobs"]["measure"]
    checkout, tools_checkout = [
        step for step in job["steps"] if step.get("uses") == "actions/checkout@v4"
    ]
    assert checkout["with"]["ref"] == "${{ needs.resolve.outputs.head_sha }}"
    assert tools_checkout["with"]["ref"] == "${{ github.workflow_sha }}"
    head_path = checkout["with"]["path"]
    tools_path = tools_checkout["with"]["path"]
    assert head_path != tools_path
    assert job["defaults"]["run"]["working-directory"] == head_path
    selftest = next(
        step
        for step in job["steps"]
        if step.get("name", "").startswith("Selftests (strict Go")
    )
    assert selftest["working-directory"] == tools_path
    measure = next(
        step for step in job["steps"] if step.get("name") == "Measure both sides"
    )

    repo = git_fixture(tmp_path / head_path)
    legacy = repo / "scripts/ci"
    legacy.mkdir(parents=True)
    (legacy / "probe_coverage_ab.py").write_text("""\
import json, sys
from pathlib import Path
assert '--backend' not in sys.argv
output = Path(sys.argv[sys.argv.index('--out-json') + 1])
output.parent.mkdir(parents=True, exist_ok=True)
output.write_text(json.dumps({'head': {'sha': 'old-python', 'files': {'core/wing/a.py': {}}}}))
""")
    gateway = repo / "gateway"
    gateway.mkdir()
    (gateway / "go.mod").write_text("module selftest.invalid/gateway\n\ngo 1.26.0\n")
    (gateway / "main.go").write_text(
        "package gateway\nfunc tested() int { return 1 }\n"
    )
    (gateway / "main_test.go").write_text(
        'package gateway\nimport "testing"\nfunc TestGateway(t *testing.T) { tested() }\n'
    )
    base = commit(repo, "old base")
    (gateway / "main.go").write_text(
        "package gateway\nfunc tested() int { return 2 }\n"
    )
    head = commit(repo, "old head")

    tools = tmp_path / tools_path
    scripts = tools / "scripts/ci"
    shutil.copytree(
        Path(__file__).resolve().parent,
        scripts,
        ignore=shutil.ignore_patterns("__pycache__"),
    )
    (scripts / "go_probe_coverage.py").write_text("""\
import argparse, json, subprocess
from pathlib import Path
parser = argparse.ArgumentParser()
parser.add_argument('--tree', type=Path)
parser.add_argument('--out-dir', type=Path)
args = parser.parse_args()
assert Path.cwd() == args.tree and not (args.tree / 'scripts/ci/go_probe_coverage.py').exists()
node = 'scenarios/test_fixture.py::test_gateway'
binary = '/synthetic-go'
profile = args.out_dir / 'coverage-go.out'
subprocess.run(['go', '-C', args.tree / 'gateway', 'test', '-covermode=atomic',
                f'-coverprofile={profile}', './...'], check=True)
(args.out_dir / 'probe-go-execution.json').write_text(json.dumps(dict(
    target='go', binary=binary, pytest_exit=0, expected=[node], collected=[node],
    observed=[dict(nodeid=node, phase='call', outcome='passed')], gateways={node: [['gateway', binary]]}
)))
""")
    uv = tmp_path / "uv"
    uv.write_text("""\
#!/bin/sh
set -eu
test "$*" = 'sync --locked --no-install-package wing-cli'
printf '%s\n' "$PWD" >> "$SYNC_LOG"
""")
    uv.chmod(0o755)
    tool_python = tools / ".venv/bin/python"
    tool_python.parent.mkdir(parents=True)
    tool_python.write_text("""\
#!/bin/sh
set -eu
test "$1 $2" = '-m pytest'
test -f scripts/ci/go_probe_coverage_selftest.py
""")
    tool_python.chmod(0o755)

    scratch = tmp_path / "run"
    scratch.mkdir()
    sync = tmp_path / "sync.log"
    env = dict(
        os.environ,
        PATH=f"{tmp_path}:{os.environ['PATH']}",
        GITHUB_WORKSPACE=str(tmp_path),
        BASE_SHA=base,
        HEAD_SHA=head,
        BACKEND="go",
        SCRATCH=str(scratch),
        SYNC_LOG=str(sync),
    )
    subprocess.run(["bash", "-c", selftest["run"]], cwd=tools, env=env, check=True)
    subprocess.run(["bash", "-c", measure["run"]], cwd=repo, env=env, check=True)
    evidence = scratch / "ab"
    result = json.loads((evidence / "probe-coverage-ab.json").read_text())
    assert result["merge_base"] == result["base"]["sha"] == base
    assert result["head_sha"] == result["head"]["sha"] == head
    assert (
        result["base"]["totals"]["covered"] == result["head"]["totals"]["covered"] == 1
    )
    assert sync.read_text().splitlines() == [
        str(tools),
        str(evidence / "base"),
        str(repo),
    ]
    assert ab.git(repo, "status", "--porcelain") == ""

    python_scratch = tmp_path / "python-run"
    subprocess.run(
        ["bash", "-c", measure["run"]],
        cwd=repo,
        env=dict(env, BACKEND="python", SCRATCH=str(python_scratch)),
        check=True,
    )
    body = tmp_path / "python-comment.md"
    assert (
        report_main(
            [
                "--json",
                str(python_scratch / "ab/probe-coverage-ab.json"),
                "--backend",
                "python",
                "--out-md",
                str(body),
            ]
        )
        == 0
    )
    assert "统计网关 `wing` 和参与场景的 `wing_sdk`" in body.read_text()
