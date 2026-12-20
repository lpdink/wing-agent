"""Private deterministic verifier used only after the agent process exits."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--private-root", required=True)
    args = parser.parse_args()
    request = json.load(__import__("sys").stdin)
    workspace = Path(request["workspace_root"]).resolve()
    private_root = Path(args.private_root).resolve()
    task_id = request["task_id"]
    expected_path = private_root / f"{task_id}.json"
    if not expected_path.is_file():
        print(f"missing expected bundle for {task_id}", file=__import__("sys").stderr)
        return 2
    expected = json.loads(expected_path.read_text())
    failures: list[str] = []
    for relative, expected_text in expected["files"].items():
        path = (workspace / relative).resolve()
        if not path.is_relative_to(workspace) or not path.is_file():
            failures.append(f"missing:{relative}")
            continue
        actual = path.read_text()
        if actual != expected_text:
            failures.append(f"content:{relative}")
    for relative in expected.get("forbidden_files", []):
        path = (workspace / relative).resolve()
        if not path.is_relative_to(workspace):
            failures.append(f"invalid_forbidden_path:{relative}")
        elif path.exists():
            failures.append(f"forbidden:{relative}")
    if expected.get("required_hash"):
        path = workspace / expected["required_hash"]["path"]
        if path.is_file():
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            if digest != expected["required_hash"]["sha256"]:
                failures.append(f"hash:{path}")
    result = {
        "task_id": task_id,
        "run_id": request["run_id"],
        "passed": not failures,
        "failures": failures,
        "verifier_version": expected["verifier_version"],
    }
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
