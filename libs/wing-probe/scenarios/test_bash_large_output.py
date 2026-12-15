"""Bash 读得住自己的大输出：>128 KiB 不再死锁成「假超时」，输出有界且可读回。

被守的语义（``tools/builtin/bash.py`` 的并发排空 + 有界收集）：

- **不再假超时**：``process.wait()`` 期间就有人在读两条管道。破坏态（``wait()`` 之后
  才读）下 >128 KiB 的输出把管道写满、子进程卡在 ``write(2)`` 上，工具死等满整个
  timeout（默认 30 s）再报 ``Error: Command timed out after 30s``——命令其实早就跑完了；
- **有界**：内存里只留头尾，超出 ``tool_result_truncate.max_length`` 的部分边读边落盘
  （``$WING_HOME/core/tmp/wing_truncated_*.txt``），模型看到的是「头 + 标记 + 尾」；
- **落盘是真的**：文件里是这条流的完整原文（标记里的原长与之一致），模型照着标记里
  的路径用 Read 就能读回来。

断言面：``turn_result`` 的墙钟（破坏态 = 30 s）、tool 消息正文、落盘文件。
"""

from __future__ import annotations

import re
import time
from pathlib import Path

import pytest

from wing_probe import Probe, Session, ToolCall, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
BASH_MODEL = "probe/bash-large-output"

#: 一次输出的体量。128 KiB 是破坏态的阈值（64 KiB 的 StreamReader 上限 + 64 KiB
#: 的管道缓冲），512 KiB 离它 4 倍远，也远大于默认的 ``max_length``（100 000 字符）。
OUTPUT_CHARS = 512 * 1024

#: 破坏态要死等满 timeout（默认 30 s）；修复态实测 0.05 s 上下。上限给到 5 s：
#: 够 CI 慢机器，又离 30 s 的破坏态远远的。
DEADLINE_SECONDS = 5.0

#: 截断标记里的落盘提示（``common/truncate.SpillWriter.note()``）。
MARKER_RE = re.compile(
    r"\.\.\. \[truncated, original length: (?P<length>\d+) chars, "
    r"full result saved to: (?P<path>\S+?\.txt)\. Use Read tool to view it\.\]"
)


def _tool_texts(session: Session) -> list[str]:
    """本会话落盘链上的 tool 消息正文。"""
    return [
        record["content"] or ""
        for record in session.history.messages()
        if record["role"] == "tool"
    ]


@pytest.mark.probe_env(models=[BASH_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_bash_512k_output_returns_fast_with_marker_and_spill_file(
    probe: Probe,
) -> None:
    """512 KiB 的 stdout：3 秒内收尾、上下文里只有头尾、落盘文件是全文。

    WHEN yolo 会话里跑一条打 512 KiB 到 stdout 的命令（timeout 用默认 30 s）
    THEN 这一轮在 5 s 内拿到 ``turn_result``（破坏态要等到 30 s 超时）、tool 消息是
    「头 + 标记 + 尾」且原长可解析、标记里的落盘文件在盘上且内容逐字等于真实输出。
    """
    payload = "a" * OUTPUT_CHARS
    big_path: Path = probe.workspace / "big.txt"
    big_path.write_text(payload, encoding="utf-8")

    probe.register(
        BASH_MODEL,
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": f"cat {big_path}"}, id="big_out")]
        ),
        Turn.of(text="done"),
    )
    session = await probe.session(model=BASH_MODEL, yolo=True)
    tmp_dir = probe.env.wing_home / "core" / "tmp"

    started = time.monotonic()
    result = await session.chat("cat the big file", within=DEADLINE_SECONDS + 10)
    elapsed = time.monotonic() - started

    assert result.data["subtype"] == "success", result.data
    assert elapsed < DEADLINE_SECONDS, (
        f"{elapsed:.1f}s 才拿到 turn_result —— 管道又写满了，"
        f"这一轮死等的是 Bash 自己的 timeout"
    )

    content = _tool_texts(session)[-1]
    assert len(content) < 2000, len(content)
    match = MARKER_RE.search(content)
    assert match is not None, content
    assert int(match.group("length")) == OUTPUT_CHARS, match.group("length")
    assert content.startswith("[exit code: 0 | "), content

    saved = Path(match.group("path"))
    assert saved.parent == tmp_dir, saved
    assert saved.exists(), saved
    assert saved.read_text(encoding="utf-8") == payload
