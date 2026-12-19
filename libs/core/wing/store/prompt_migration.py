"""一次性迁移会话 metadata 中的旧系统提示词追加字段。"""

from __future__ import annotations

import argparse
import json
import os
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from wing.common.fs import atomic_write_json
from wing.common.prompt_fragments import (
    SystemPromptFragment,
    validate_fragment_budget,
)


@dataclass(frozen=True, slots=True)
class MetadataMigrationPlan:
    path: Path
    original: dict[str, Any]
    data: dict[str, Any]


class MetadataMigrationError(ValueError):
    """metadata 预检或迁移失败。"""


def _metadata_paths(root: Path) -> list[Path]:
    paths = sorted(root.glob("*/metadata.json"))
    paths.extend(sorted((root / ".archive").glob("*/metadata.json")))
    return paths


def _plan(path: Path) -> MetadataMigrationPlan:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except Exception as exc:
        raise MetadataMigrationError(
            f"metadata migration stopped at {path}: invalid JSON"
        ) from exc
    if not isinstance(raw, dict):
        raise MetadataMigrationError(
            f"metadata migration stopped at {path}: root must be an object"
        )

    has_old = "append_system_prompt" in raw
    has_new = "system_prompt_fragments" in raw
    if has_old and has_new:
        raise MetadataMigrationError(
            f"metadata migration stopped at {path}: old and new prompt fields coexist"
        )

    data = dict(raw)
    if has_old:
        old = raw["append_system_prompt"]
        if old is not None and not isinstance(old, str):
            raise MetadataMigrationError(
                f"metadata migration stopped at {path}: append_system_prompt must be a string or null"
            )
        data.pop("append_system_prompt", None)
        if old:
            try:
                fragment = SystemPromptFragment.create(
                    "migration", "legacy_append", old
                )
                validate_fragment_budget([fragment], changed=fragment)
            except ValueError as exc:
                raise MetadataMigrationError(
                    f"metadata migration stopped at {path}: invalid or oversized fragment"
                ) from exc
            data["system_prompt_fragments"] = [fragment.as_dict()]
        else:
            data["system_prompt_fragments"] = []
        if old:
            data["prompt_fragments_legacy_frozen"] = True
    elif has_new:
        if "prompt_fragments_legacy_frozen" in raw and not isinstance(
            raw["prompt_fragments_legacy_frozen"], bool
        ):
            raise MetadataMigrationError(
                f"metadata migration stopped at {path}: legacy frozen flag must be boolean"
            )
        fragments = raw["system_prompt_fragments"]
        if not isinstance(fragments, list):
            raise MetadataMigrationError(
                f"metadata migration stopped at {path}: system_prompt_fragments must be a list"
            )
        identities: set[tuple[str, str]] = set()
        parsed: list[SystemPromptFragment] = []
        for item in fragments:
            try:
                fragment = SystemPromptFragment.from_dict(item)
            except Exception as exc:
                raise MetadataMigrationError(
                    f"metadata migration stopped at {path}: invalid system prompt fragment"
                ) from exc
            if fragment.identity in identities:
                raise MetadataMigrationError(
                    f"metadata migration stopped at {path}: duplicate fragment "
                    f"{fragment.source}/{fragment.key}"
                )
            identities.add(fragment.identity)
            parsed.append(fragment)
            try:
                validate_fragment_budget(parsed, changed=fragment)
            except ValueError as exc:
                raise MetadataMigrationError(
                    f"metadata migration stopped at {path}: fragment budget exceeded"
                ) from exc
    return MetadataMigrationPlan(path, raw, data)


def migrate_metadata(root: Path) -> int:
    """全量预检后原子迁移 live 与 archive metadata，返回改写文件数。"""
    paths = _metadata_paths(root)
    plans = [_plan(path) for path in paths]
    changed = [plan for plan in plans if plan.original != plan.data]
    for plan in changed:
        atomic_write_json(plan.path, plan.data)
        _sync_directory(plan.path.parent)
    return len(changed)


def _sync_directory(path: Path) -> None:
    try:
        fd = os.open(path, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
    except OSError:
        return
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Migrate Wing session metadata prompt fragments"
    )
    parser.add_argument("root", type=Path)
    args = parser.parse_args()
    print(f"migrated {migrate_metadata(args.root)} metadata files")


if __name__ == "__main__":
    main()
