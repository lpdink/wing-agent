"""Exercise the Go patch gate with unmodified coverprofiles from go test."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path
from textwrap import dedent
from typing import Any

from patch_coverage_go import profile_line_counts, unit_profile_line_counts

_GATE = Path(__file__).with_name("patch_coverage.py").resolve()
_MODULE = "example.invalid/patchgate"


def _run(root: Path, *args: str) -> str:
    proc = subprocess.run(args, cwd=root, capture_output=True, text=True)
    if proc.returncode:
        raise RuntimeError(
            f"{args}: exit {proc.returncode}\n{proc.stdout}{proc.stderr}"
        )
    return proc.stdout


def _write(module: Path, files: dict[str, str]) -> None:
    for name, contents in files.items():
        path = module / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(dedent(contents).lstrip("\n"), encoding="utf-8")


def _commit(repo: Path, description: str) -> str:
    _run(repo, "git", "add", "gateway")
    _run(repo, "git", "-c", "core.hooksPath=/dev/null", "commit", "-qm", description)
    return _run(repo, "git", "rev-parse", "HEAD").strip()


def _profile(repo: Path, path: Path) -> str:
    print(
        _run(
            repo,
            "go",
            "-C",
            "gateway",
            "test",
            "-mod=readonly",
            "-count=1",
            f"-coverprofile={path}",
            "./...",
        ),
        end="",
    )
    return path.read_text(encoding="utf-8")


def _gate(
    repo: Path,
    profile: Path,
    base: str,
    name: str,
    *,
    status: int,
    error: str = "",
    incomparable: bool = False,
) -> dict[str, Any]:
    output = profile.parent / "patch-go.json"
    output.unlink(missing_ok=True)
    proc = subprocess.run(
        [
            sys.executable,
            str(_GATE),
            "--lang",
            "go",
            "--coverage",
            str(profile),
            "--base",
            base,
            "--min",
            "90.0",
            "--out-json",
            str(output),
        ],
        cwd=repo,
        capture_output=True,
        text=True,
    )
    try:
        assert proc.returncode == status and output.is_file(), proc
        result = json.loads(output.read_text(encoding="utf-8"))
        assert result["ok"] is (status == 0) and result["merge_base"] == base, result
        if incomparable:
            assert "基线没有 Go 网关，增量不可比" in result["skipped"], result
        else:
            assert result["skipped"] is None, result
        if error:
            assert error in result.get("error", ""), result
        else:
            assert "error" not in result, result
    except Exception as failure:
        failure.add_note(
            f"[selftest-go] {name} (expected exit {status}, got {proc.returncode})\n"
            f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )
        raise
    print(f"[selftest-go] {name} (expected exit {status})")
    return result


def _case_comments(repo: Path, module: Path, profile: Path, base: str) -> str:
    _write(
        module,
        {
            "old.go": """
            package patchgate
            func dormant() {
                println("still never run")

                /* revised comment
                   println("also a comment") */
                println("neither is this")
            }
            type NewType = string
        """,
            "declarations/decl.go": "package declarations\nconst Value = 1\ntype T struct{ N int }\n",
            "os_darwin.go": 'package patchgate\nfunc osSpecific() { panic("darwin") }\n',
            "tagged/tag.go": '//go:build darwin\n\npackage tagged\nfunc f() { panic("tagged") }\n',
            "testdata/ignored.go": 'package ignored\nfunc f() { panic("testdata") }\n',
            "only_test.go": """
            package patchgate
            import "testing"
            func TestOnly(t *testing.T) { if 2 + 2 != 4 { t.Fatal("arithmetic") } }
        """,
            "notes.md": "Documentation change.\n",
        },
    )
    head = _commit(repo, "comments, declarations and files omitted from Linux coverage")
    _profile(repo, profile)
    result = _gate(repo, profile, base, "no executable production change", status=0)
    assert (
        result["total"] == 0 and result["percent"] is None and result["files"] == []
    ), result
    return head


def _case_covered(repo: Path, module: Path, profile: Path, base: str) -> str:
    _write(
        module,
        {
            "reached.go": """
            package patchgate
            func reached() int {
                n := len(`start
            // raw string data
            end`)
                return n
            }
        """,
            "reached_test.go": """
            package patchgate
            import "testing"
            func TestReached(t *testing.T) {
                if reached() != len("start\\n// raw string data\\nend") { t.Fatal("wrong length") }
            }
        """,
        },
    )
    head = _commit(repo, "tested multiline Go statement")
    _profile(repo, profile)
    result = _gate(
        repo, profile, base, "covered multiline and last statement", status=0
    )
    assert result["files"] == [
        {"path": "gateway/reached.go", "covered": 4, "total": 4, "missing": []}
    ], result
    assert result["percent"] == 100.0, result
    return head


def _case_uncovered(repo: Path, module: Path, profile: Path, base: str) -> None:
    _write(
        module,
        {
            "branch space.go": """
            package patchgate
            func branch(flag bool) int { if flag { return 1 }; return 2 }
        """,
            "branch_test.go": """
            package patchgate
            import "testing"
            func TestBranch(t *testing.T) { if branch(false) != 2 { t.Fatal("wrong branch") } }
        """,
            "untested/worker.go": """
            package untested // Unicode separator\u2028stays in the same Git line
            func Work() int {
                n := 3 // code on a line with a comment
                // comment inside an uncovered block

                /* block comment
                ends here */ return n
            }
        """,
            "literal/literal.go": """
            package literal // bare CR\rstays in the same Git line
            var Value = func() int { return 10 }()
        """,
        },
    )
    _commit(
        repo, "uncovered branch, no-test package and package variable function literal"
    )
    text = _profile(repo, profile)
    result = _gate(
        repo,
        profile,
        base,
        "uncovered lines after space, Unicode separator and bare CR",
        status=1,
    )
    assert result["files"] == [
        {"path": "gateway/branch space.go", "covered": 0, "total": 1, "missing": [2]},
        {
            "path": "gateway/literal/literal.go",
            "covered": 0,
            "total": 1,
            "missing": [2],
        },
        {
            "path": "gateway/untested/worker.go",
            "covered": 0,
            "total": 2,
            "missing": [3, 7],
        },
    ], result
    assert result["percent"] == 0.0, result

    worker_path = f"{_MODULE}/untested/worker.go:"
    branch_rows = [
        line
        for line in text.splitlines()
        if line.startswith(f"{_MODULE}/branch space.go:")
    ]
    assert {line.rsplit(" ", 1)[-1] for line in branch_rows} == {"0", "1"}, branch_rows
    branch_line = branch_rows[0]
    variants = [
        (
            "whole file missing",
            "\n".join(
                line for line in text.splitlines() if not line.startswith(worker_path)
            )
            + "\n",
            "worker.go: missing",
        ),
        (
            "one block missing",
            text.replace(branch_line + "\n", "", 1),
            "branch space.go: missing",
        ),
        ("header only", "mode: set\n", "branch space.go: missing"),
        (
            "unmapped source",
            text.replace(worker_path, f"{_MODULE}/other/worker.go:"),
            "cannot map",
        ),
        ("malformed block", text + "broken row\n", "malformed Go coverage block"),
        ("truncated profile", text.rstrip("\n"), "truncated Go coverage profile"),
        (
            "out-of-bounds block",
            text + f"{worker_path}999.1,999.2 1 1\n",
            "outside the source",
        ),
        (
            "bad mode",
            text.replace("mode: set", "mode: invalid", 1),
            "invalid Go coverage mode",
        ),
    ]
    for name, corrupt, error in variants:
        bad_profile = profile.with_name("bad-go.out")
        bad_profile.write_text(corrupt, encoding="utf-8")
        _gate(repo, bad_profile, base, name, status=1, error=error)
    _gate(
        repo,
        profile.with_name("absent.out"),
        base,
        "missing profile",
        status=1,
        error="artifact not found",
    )


def _case_binary_profile(repo: Path, module: Path, profile: Path) -> None:
    _write(
        module,
        {
            "api.go": """
            package patchgate
            func Answer() int { return 42 }
            func unused() int { return 7 }
            """,
            "cmd/covered/main.go": f"""
            package main
            import "{_MODULE}"
            func main() {{ println(patchgate.Answer()) }}
            """,
        },
    )
    binary = repo / "covered"
    covdir = repo / "covdata"
    covdir.mkdir()
    _run(
        repo,
        "go",
        "-C",
        "gateway",
        "build",
        "-cover",
        "-o",
        str(binary),
        "./cmd/covered",
    )
    subprocess.run([binary], env={**os.environ, "GOCOVERDIR": str(covdir)}, check=True)
    _run(
        repo, "go", "tool", "covdata", "textfmt", "-i", str(covdir), "-o", str(profile)
    )
    counts = profile_line_counts(repo, profile)
    assert counts["gateway/api.go"] == {2: 1, 3: 0}, counts
    assert "gateway/untested/worker.go" not in counts, counts
    try:
        unit_profile_line_counts(repo, profile)
    except ValueError as error:
        assert "missing coverage block" in str(error), error
    else:
        raise AssertionError(
            "unit totals accepted a profile missing an executable file"
        )

    for invalid in ("mode: set\n", profile.read_text().rstrip("\n")):
        profile.write_text(invalid)
        try:
            profile_line_counts(repo, profile)
        except ValueError as error:
            assert "empty" in str(error) or "truncated" in str(error), error
        else:
            raise AssertionError(
                "full line counts accepted an empty or truncated profile"
            )
    print(
        "[selftest-go] binary profile accepts linked packages and rejects incomplete data"
    )


def run_selftest() -> int:
    with tempfile.TemporaryDirectory(prefix="wing-go-patch-cov-") as tmp:
        repo = Path(tmp)
        module = repo / "gateway"
        profile = repo / "coverage-go.out"
        offline = {
            "GOOS": "linux",
            "GOFLAGS": "",
            "GOWORK": "off",
            "GOPROXY": "off",
            "GOSUMDB": "off",
        }
        previous = {name: os.environ.get(name) for name in offline}
        os.environ.update(offline)
        try:
            _run(repo, "git", "init", "-q")
            _run(repo, "git", "config", "user.email", "selftest@invalid")
            _run(repo, "git", "config", "user.name", "selftest")
            _run(repo, "git", "commit", "--allow-empty", "-qm", "before Go")
            before_go = _run(repo, "git", "rev-parse", "HEAD").strip()
            _write(
                module,
                {
                    "go.mod": f"module {_MODULE}\n\ngo 1.26.0\n",
                    "old.go": """
                    package patchgate
                    func dormant() {
                        println("still never run")
                        // original comment
                        println("neither is this")
                    }
                """,
                },
            )
            base = _commit(repo, "base")
            base = _case_comments(repo, module, profile, base)
            base = _case_covered(repo, module, profile, base)
            _case_uncovered(repo, module, profile, base)
            measured = _gate(
                repo,
                profile,
                before_go,
                "no gateway baseline",
                status=0,
                incomparable=True,
            )
            assert 0 < measured["covered"] < measured["total"], measured
            assert 0 < measured["percent"] < measured["min"], measured
            _gate(
                repo,
                profile.with_name("absent.out"),
                before_go,
                "no gateway still requires profile",
                status=1,
                error="artifact not found",
            )
            _case_binary_profile(repo, module, profile)
        finally:
            for name, value in previous.items():
                if value is None:
                    os.environ.pop(name)
                else:
                    os.environ[name] = value
    print("[selftest-go] all passed")
    return 0
