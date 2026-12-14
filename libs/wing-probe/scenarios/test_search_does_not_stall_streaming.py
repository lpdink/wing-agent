"""Grep 不再冻结网关：并发会话的流式帧在 Grep 窗口内照常到达。

被守的语义（`tools/internal/rg.py` + `tools/builtin/grep.py`）：

- 内建 Grep 的 ripgrep 子进程是**异步流式**的，不再占用所有会话共享的那个事件
  循环——A 会话扫一次大语料期间，B 会话的 token 流照常一帧一帧吐给客户端。

**断言口径是计数，不是毫秒比值**（#347 的教训：对上百个间隔取极值再比中位数是
极值统计，CI 的 CPU 争用会把它放大成误报）：

> A 的 Grep 窗口（``tool_call.created_at`` → ``tool_call_result.created_at``，
> 网关侧时间戳）内 B 的 ``text`` 帧数 ``inside >= max(1, control // 2)``，且
> ``control >= 1``（夹具自检：流真的在跑）；``control`` = 紧挨窗口之前、**等长**
> 的那段时间里 B 的 ``text`` 帧数——自归一化，与机器快慢无关。

**破坏态（同步 ``subprocess.run``）的 0 是结构性的**：事件循环被按住时没有任何
``await`` 能回来，网关根本发不出 ``text`` 事件（``created_at`` 是 emit 时刻）——
不是「少一点」，是没有。

**窗口为什么用 ``created_at`` 而不是 driver 的 ``at``**：破坏态下边界的
``tool_call`` / ``tool_call_result`` 两帧排在阻塞的循环后面一起到达，接收时刻会被
压扁（实测 ``at`` 量出来的窗口只剩 0.1 ms，同一次运行的 ``created_at`` 是 80.7 ms）。
"""

from __future__ import annotations

import asyncio
from datetime import datetime
from pathlib import Path

import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
GREP_MODEL = "probe/search-stall/grep"
STREAM_MODEL = "probe/search-stall/stream"

#: 语料：1000 文件 × ~16 KB ≈ 16 MB，每个文件恰好一行命中。
#: 命中的是**文件数**（files_with_matches）→ 回执只有 ~1000 行，不至于把
#: 工具结果本身变成瓶颈；而 rg 仍要扫完整个 16 MB（head_limit 远大于命中数，
#: 提前终止不会把窗口压没）。
CORPUS_FILES = 1000
CORPUS_LINE = "lorem ipsum dolor sit amet consectetur adipiscing elit\n"
CORPUS_REPEATS = (16 * 1024) // len(CORPUS_LINE)

#: B 的流：4 字符一帧、2 ms 一帧 → 600 帧 ≈ 1.2 s 的流（够盖住对照窗 + Grep 窗口，
#: 且窗口结束时流仍在跑——夹具自检会核对这一点）。
STREAM_TEXT = "x" * 2400
STREAM_CHUNK = 4
STREAM_DELAY = 0.002

#: 发 Grep 之前先让 B 流这么久：对照窗（与 Grep 窗口等长、紧挨在前面）必须整段
#: 落在流中间，否则破坏态的长窗口会把对照窗推到流开始之前、把它压空。
SETTLE_SECONDS = 0.2


def _write_corpus(workspace: Path) -> None:
    """在 workspace 里铺 16 MB 语料（每个文件一行 ``needle``）。"""
    body = "needle here\n" + CORPUS_LINE * CORPUS_REPEATS
    for index in range(CORPUS_FILES):
        (workspace / f"corpus-{index:04d}.txt").write_text(body, encoding="utf-8")


def _ts(event: Event) -> datetime:
    """网关侧的事件创建时刻（本地 naive ISO，µs 精度）。"""
    return datetime.fromisoformat(event.data["created_at"])


def _texts_between(session: Session, start: datetime, end: datetime) -> int:
    """``created_at`` 落在 ``[start, end]`` 里的 ``text`` 帧数。"""
    return sum(start <= _ts(event) <= end for event in session.watch.events("text"))


@pytest.mark.probe_env(models=[GREP_MODEL, STREAM_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_grep_window_keeps_another_session_streaming(probe: Probe) -> None:
    """A 扫 16 MB 语料期间，B 的流式帧照常到达（破坏态恒为 0 帧）。

    WHEN 会话 B 每 2 ms 吐一帧 ``text``，会话 A 在 B 流到中途时发一次 Grep
    （content 之外的 files_with_matches：扫完 16 MB、回执 ~1000 行）
    THEN A 的 Grep 窗口内 B 的帧数不少于等长对照窗的一半（且对照窗非空），
    且 A 拿到的是完整扫完的结果集（1000 个文件，未被 head_limit 截断）。
    """
    probe.register(
        GREP_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Grep",
                    {
                        "pattern": "needle",
                        "output_mode": "files_with_matches",
                        "head_limit": 8000,
                    },
                    id="grep_scan",
                )
            ]
        ),
        Turn.of(text="searched"),
    )
    probe.register(
        STREAM_MODEL,
        Turn.of(text=STREAM_TEXT, chunk=STREAM_CHUNK, delay=STREAM_DELAY),
    )
    _write_corpus(probe.workspace)

    streamer = await probe.session(model=STREAM_MODEL)
    searcher = await probe.session(model=GREP_MODEL, tools=["Grep"])

    # B 先起流：等到第一帧 text 真的到了再往下走（窗口不能是空转）。
    stream_turn = asyncio.create_task(streamer.chat("stream something"))
    await streamer.watch.expect("text", within=15)
    await asyncio.sleep(SETTLE_SECONDS)

    await searcher.chat("search the corpus", within=60)
    assert (await stream_turn).data["subtype"] == "success"

    # ── 窗口：A 的 tool_call → tool_call_result（网关侧 created_at）──
    calls = searcher.watch.events("tool_call")
    results = searcher.watch.events("tool_call_result")
    assert len(calls) == 1 and len(results) == 1, (calls, results)
    assert results[0].data["tool_success"] is True, results[0].data
    # 扫完整个语料（没有提前终止）：窗口量的确实是「扫 16 MB」那件事。
    assert len(str(results[0].data["tool_result"]).splitlines()) == CORPUS_FILES

    start, end = _ts(calls[0]), _ts(results[0])
    window = end - start
    inside = _texts_between(streamer, start, end)
    control = _texts_between(streamer, start - window, start)

    # 夹具自检一：流在窗口**之后**还在跑。窗口里的 0 帧必须归因于 Grep 而不是
    # 「流早停了」——否则窗口被调度拖晚时 inside 会被低估、control 却仍由流撑满。
    texts = streamer.watch.events("text")
    assert texts and _ts(texts[-1]) >= end, (
        "夹具自检失败：B 的流在 Grep 窗口结束前就停了"
        f"（最后一帧比窗口终点早 {(_ts(texts[-1]) - end).total_seconds() * 1000:.1f} ms）"
    )
    # 夹具自检二：等长对照窗不是空的。
    assert control >= 1, (
        "夹具自检失败：等长对照窗内一帧 text 都没有（B 的流没跑起来）——"
        f"Grep 窗口 {window.total_seconds() * 1000:.1f} ms"
    )
    assert inside >= max(1, control // 2), (
        f"Grep 期间另一会话停流了：{window.total_seconds() * 1000:.1f} ms 的窗口里 "
        f"B 只有 {inside} 帧 text（等长对照窗 {control} 帧）"
    )
