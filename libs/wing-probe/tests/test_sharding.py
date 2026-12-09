"""CI partitions the whole suite into deterministic, file-sized groups."""

from pathlib import Path

from wing_probe.sharding import shard_paths


def test_shards_partition_files_and_balance_test_counts() -> None:
    files = {
        Path("a.py"): 7,
        Path("b.py"): 6,
        Path("c.py"): 5,
        Path("d.py"): 4,
        Path("e.py"): 4,
        Path("f.py"): 4,
    }
    shards = shard_paths(files, 3)
    assert set().union(*shards) == files.keys()
    assert sum(map(len, shards)) == len(files)
    assert shards == shard_paths(dict(reversed(list(files.items()))), 3)
    assert [sum(files[path] for path in shard) for shard in shards] == [11, 10, 9]
