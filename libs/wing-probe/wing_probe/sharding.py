"""Partition Probe files across CI runners in collection-independent order."""

from collections.abc import Mapping
from pathlib import Path


def shard_paths(file_sizes: Mapping[Path, int], total: int) -> list[set[Path]]:
    """Balance test counts while keeping every file on one runner."""
    shards: list[set[Path]] = [set() for _ in range(total)]
    sizes = [0] * total
    for path in sorted(file_sizes, key=lambda path: (-file_sizes[path], path)):
        slot = min(range(total), key=sizes.__getitem__)
        shards[slot].add(path)
        sizes[slot] += file_sizes[path]
    return shards
