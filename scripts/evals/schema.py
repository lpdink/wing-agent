"""Schemas and stable hashes for the wing MVS evaluation runner."""

from __future__ import annotations

import hashlib
import json
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any


class EvalSchemaError(ValueError):
    """The catalog or a private task bundle is malformed."""


def canonical_json(value: Any) -> bytes:
    return json.dumps(
        value, ensure_ascii=False, sort_keys=True, separators=(",", ":")
    ).encode()


def sha256_bytes(value: bytes) -> str:
    return f"sha256:{hashlib.sha256(value).hexdigest()}"


def sha256_file(path: Path) -> str:
    return sha256_bytes(path.read_bytes())


def sha256_tree(root: Path) -> str:
    entries: list[dict[str, str]] = []
    for path in sorted(item for item in root.rglob("*") if item.is_file()):
        entries.append(
            {
                "path": path.relative_to(root).as_posix(),
                "hash": sha256_file(path),
            }
        )
    return sha256_bytes(canonical_json(entries))


@dataclass(frozen=True, slots=True)
class TaskSpec:
    task_id: str
    version: int
    prompt: str
    tools: tuple[str, ...]
    writable_paths: tuple[str, ...]
    deadline_seconds: float
    max_tokens: int
    seed_hash: str
    verifier_id: str
    bundle_hash: str

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> TaskSpec:
        required = {
            "task_id",
            "version",
            "prompt",
            "tools",
            "writable_paths",
            "deadline_seconds",
            "max_tokens",
            "seed_hash",
            "verifier_id",
            "bundle_hash",
        }
        missing = required - data.keys()
        if missing:
            raise EvalSchemaError(f"task missing fields: {sorted(missing)}")
        task_id = data["task_id"]
        if not isinstance(task_id, str) or not task_id:
            raise EvalSchemaError("task_id must be a non-empty string")
        if (
            data["version"] < 1
            or data["deadline_seconds"] <= 0
            or data["max_tokens"] <= 0
        ):
            raise EvalSchemaError(f"invalid limits for {task_id}")
        return cls(
            task_id=task_id,
            version=int(data["version"]),
            prompt=str(data["prompt"]),
            tools=tuple(str(item) for item in data["tools"]),
            writable_paths=tuple(str(item) for item in data["writable_paths"]),
            deadline_seconds=float(data["deadline_seconds"]),
            max_tokens=int(data["max_tokens"]),
            seed_hash=str(data["seed_hash"]),
            verifier_id=str(data["verifier_id"]),
            bundle_hash=str(data["bundle_hash"]),
        )

    def public_dict(self) -> dict[str, Any]:
        return asdict(self) | {
            "tools": list(self.tools),
            "writable_paths": list(self.writable_paths),
        }


@dataclass(frozen=True, slots=True)
class RunResult:
    task_id: str
    repeat: int
    task_hash: str
    seed_hash: str
    private_bundle_hash: str
    commit: str
    model: str
    model_hash: str
    tools: tuple[str, ...]
    tools_hash: str
    prompt_hash: str
    status: str
    failure_class: str | None
    reason: str | None
    usage: dict[str, int | float]
    artifacts: dict[str, str]
    wall_clock_seconds: float

    def to_dict(self) -> dict[str, Any]:
        return asdict(self) | {"tools": list(self.tools)}


def load_catalog(path: Path) -> tuple[TaskSpec, ...]:
    data = json.loads(path.read_text())
    if data.get("suite") != "wing-mvs":
        raise EvalSchemaError("catalog suite must be wing-mvs")
    tasks = tuple(TaskSpec.from_dict(item) for item in data.get("tasks", []))
    if len(tasks) != 8:
        raise EvalSchemaError(f"wing-mvs requires 8 tasks, got {len(tasks)}")
    if len({task.task_id for task in tasks}) != len(tasks):
        raise EvalSchemaError("catalog contains duplicate task ids")
    asset_root = path.parent.parent
    private = asset_root / "private" / "wing-mvs"
    if private.is_dir():
        actual_bundle_hash = sha256_tree(private)
        for task in tasks:
            seed = asset_root / "seeds" / task.task_id
            if seed.is_dir() and task.seed_hash != sha256_tree(seed):
                raise EvalSchemaError(f"seed hash mismatch for {task.task_id}")
            if task.bundle_hash != actual_bundle_hash:
                raise EvalSchemaError(
                    f"private bundle hash mismatch for {task.task_id}"
                )
    return tasks


def task_hash(task: TaskSpec, seed_hash: str, bundle_hash: str) -> str:
    return sha256_bytes(
        canonical_json(
            {
                "task": task.public_dict(),
                "seed_hash": seed_hash,
                "bundle_hash": bundle_hash,
            }
        )
    )
