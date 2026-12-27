"""Write 遇到链接环或缺失目录时报告首个解析错误，保留全部目录项和链接目标。"""

import errno
import os

import pytest

from wing_probe import Probe, ToolCall, Turn

MODEL = "probe/write-symlink-cycle"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("links", "reason"),
    [
        ({"a": "b", "b": "a"}, errno.ELOOP),
        ({"a": "missing/../b", "b": "c", "c": "b"}, errno.ENOENT),
    ],
)
async def test_write_preserves_cyclic_symlinks(
    probe: Probe, links: dict[str, str], reason: int
) -> None:
    for name, destination in links.items():
        (probe.workspace / name).symlink_to(destination)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Write", {"path": "a", "content": "payload"})]),
        Turn.of(text="done"),
    )
    session = await probe.session(model=MODEL, tools=["Write"])
    assert (await session.chat("write the file")).data["subtype"] == "success"
    (event,) = session.watch.events("tool_call_result")
    assert event.data["tool_success"] is False, event.data
    assert os.strerror(reason).lower() in event.data["tool_result"].lower()
    session.watch.assert_never("diff_content")
    assert sorted(p.name for p in probe.workspace.iterdir()) == sorted(links)
    for name, destination in links.items():
        link = probe.workspace / name
        assert link.is_symlink(), name
        assert os.readlink(link) == destination, name
