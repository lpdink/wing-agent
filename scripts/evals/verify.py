"""Out-of-workspace verifier invocation and atomic result publication."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
from pathlib import Path
from typing import Any

from scripts.evals.schema import sha256_bytes, sha256_file


class VerificationError(RuntimeError):
    """The verifier could not produce a trusted result."""


def atomic_write_bytes(path: Path, payload: bytes) -> str:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(payload)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    except BaseException:
        Path(temporary).unlink(missing_ok=True)
        raise
    return sha256_bytes(payload)


def atomic_write_json(path: Path, value: dict[str, Any]) -> str:
    payload = (
        json.dumps(value, ensure_ascii=False, sort_keys=True, indent=2).encode() + b"\n"
    )
    return atomic_write_bytes(path, payload)


def verify_task(
    *,
    verifier: Path,
    private_root: Path,
    workspace: Path,
    task_id: str,
    run_id: str,
    artifact_path: Path,
    timeout: float,
) -> tuple[dict[str, Any], str]:
    if not verifier.is_file():
        raise VerificationError("verifier_missing")
    request = json.dumps(
        {
            "workspace_root": str(workspace.resolve()),
            "task_id": task_id,
            "run_id": run_id,
        }
    )
    try:
        completed = subprocess.run(
            [
                os.environ.get("PYTHON", "python3"),
                str(verifier),
                "--private-root",
                str(private_root),
            ],
            input=request,
            capture_output=True,
            timeout=timeout,
            check=False,
            text=True,
        )
    except subprocess.TimeoutExpired as exc:
        raise VerificationError("verifier_timeout") from exc
    if completed.returncode != 0:
        raise VerificationError(completed.stderr.strip() or "verifier_failed")
    try:
        result = json.loads(completed.stdout)
    except json.JSONDecodeError as exc:
        raise VerificationError("verifier_invalid_json") from exc
    if (
        not isinstance(result, dict)
        or result.get("task_id") != task_id
        or result.get("run_id") != run_id
    ):
        raise VerificationError("verifier_identity_mismatch")
    result_hash = atomic_write_json(artifact_path, result)
    return result, result_hash


def artifact_hash(path: Path) -> str:
    return sha256_file(path)
