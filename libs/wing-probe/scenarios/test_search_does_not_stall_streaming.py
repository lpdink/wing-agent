"""Grep 不再冻结网关：并发会话的流式帧在 Grep 窗口内照常到达。

被守的语义（`tools/internal/rg.py` + `tools/builtin/grep.py`）：

- 内建 Grep 的 ripgrep 子进程是**异步流式**的，不再占用所有会话共享的那个事件
  循环——A 会话扫大语料期间，B 会话的 token 流照常一帧一帧吐给客户端。

**断言口径是计数，不是毫秒比值**（#347 的教训：对上百个间隔取极值再比中位数是
极值统计，CI 的 CPU 争用会把它放大成误报）：

> 三次 Grep 的窗口（``tool_call.created_at`` → ``tool_call_result.created_at``，
> 网关侧时间戳）里 B 的 ``text`` 帧数合计 ``inside >= max(1, expected / 4)``；
> ``expected`` = **整条流的平均帧率** × 三次窗口的总时长。

两个设计点都来自 CI 的实测：

- **阈值用整条流的平均帧率，不用紧邻窗口的等长对照窗**：CI（2 核跑 3 个 probe
  worker）上帧会成串投递——网关被抢走 CPU 之后把积压的帧一次性 emit 出来，
  紧邻窗口的计数会被一个突发放大好几倍（实测过一次 14.6 ms 的对照窗里有 57 帧
  = 8× 平均帧率），阈值被抬到修复态也过不去。整条流的平均帧率对突发不敏感
  （总帧数由剧本定死）。
- **一次 Grep 不够，发三次**：同样在 CI 上，网关会被抢走 CPU 几十到上百毫秒，
  修复态下**整个窗口**也可能落在这种调度间隙里（一帧都发不出来）。三次窗口
  分摊了这个风险——被间隙吃掉一次，另外两次仍有帧；破坏态是三次全为 0。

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

#: 一轮 Grep 的脚本：一次工具调用 + 一句收尾。
GREP_ROUNDS = 3

#: B 的流：4 字符一帧、2 ms 一帧 → 600 帧 ≈ 1.2 s 的流（够盖住三次窗口，
#: 且最后一轮窗口结束时流仍在跑——夹具自检会核对这一点）。
STREAM_TEXT = "x" * 2400
STREAM_CHUNK = 4
STREAM_DELAY = 0.002

#: 发第一轮 Grep 之前先让 B 流这么久：窗口要落在流的中间，不能踩在流的起点上。
SETTLE_SECONDS = 0.2


def _write_corpus(workspace: Path) -> None:
    """在 workspace 里铺 16 MB 语料（每个文件一行 ``needle``）。"""
    body = "needle here\n" + CORPUS_LINE * CORPUS_REPEATS
    for index in range(CORPUS_FILES):
        (workspace / f"corpus-{index:04d}.txt").write_text(body, encoding="utf-8")


def _ts(event: Event) -> datetime:
    """网关侧的事件创建时刻（本地 naive ISO，µs 精度）。"""
    return datetime.fromisoformat(event.data["created_at"])


def _texts_between(events: list[Event], start: datetime, end: datetime) -> int:
    """``created_at`` 落在 ``[start, end]`` 里的帧数。"""
    return sum(start <= _ts(event) <= end for event in events)


def _grep_windows(searcher: Session) -> list[tuple[datetime, datetime]]:
    """每一轮 Grep 的窗口（``tool_call.created_at`` → ``tool_call_result.created_at``）。"""
    calls = {
        str(event.data["tool_call_id"]): event
        for event in searcher.watch.events("tool_call")
        if event.data["tool_name"] == "Grep"
    }
    results = {
        str(event.data["tool_call_id"]): event
        for event in searcher.watch.events("tool_call_result")
        if event.data["tool_name"] == "Grep"
    }
    assert calls.keys() == results.keys(), (sorted(calls), sorted(results))
    windows: list[tuple[datetime, datetime]] = []
    for call_id, call in calls.items():
        result = results[call_id]
        assert result.data["tool_success"] is True, result.data
        # 扫完整个语料（没有提前终止）：窗口量的确实是「扫 16 MB」那件事。
        assert len(str(result.data["tool_result"]).splitlines()) == CORPUS_FILES, (
            call_id
        )
        windows.append((_ts(call), _ts(result)))
    return sorted(windows)


@pytest.mark.probe_env(models=[GREP_MODEL, STREAM_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_grep_window_keeps_another_session_streaming(probe: Probe) -> None:
    """A 连扫三次 16 MB 语料期间，B 的流式帧照常到达（破坏态恒为 0 帧）。

    WHEN 会话 B 每 2 ms 吐一帧 ``text``，会话 A 在 B 流到中途时发三次 Grep
    （files_with_matches：每次扫完 16 MB、回执 1000 行）
    THEN 三次 Grep 窗口内 B 的帧数合计不少于「整条流平均帧率 × 窗口总时长」的
    四分之一（且至少 1 帧），且 A 每次都拿到完整扫完的结果集。
    """
    probe.register(
        GREP_MODEL,
        *[
            turn
            for round_index in range(GREP_ROUNDS)
            for turn in (
                Turn.of(
                    tool_calls=[
                        ToolCall(
                            "Grep",
                            {
                                "pattern": "needle",
                                "output_mode": "files_with_matches",
                                "head_limit": 8000,
                            },
                            id=f"grep_scan_{round_index}",
                        )
                    ]
                ),
                Turn.of(text=f"searched {round_index}"),
            )
        ],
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

    for round_index in range(GREP_ROUNDS):
        await searcher.chat(f"search the corpus ({round_index})", within=60)
    assert (await stream_turn).data["subtype"] == "success"

    windows = _grep_windows(searcher)
    assert len(windows) == GREP_ROUNDS, windows

    texts = streamer.watch.events("text")
    assert texts, "夹具自检失败：B 一帧 text 都没有"
    first, last = _ts(texts[0]), _ts(texts[-1])
    # 夹具自检：B 的流必须盖住全部窗口——窗口落在流的起点之前 / 流尾之后时，
    # 窗口里的 0 帧说明不了任何事。
    assert first <= windows[0][0] and last >= windows[-1][1], (
        "夹具自检失败：B 的流没有盖住全部 Grep 窗口"
        f"（流 {first.isoformat()} → {last.isoformat()}，"
        f"窗口 {windows[0][0].isoformat()} → {windows[-1][1].isoformat()}）"
    )

    span_ms = (last - first).total_seconds() * 1000
    rate = len(texts) / span_ms
    window_ms = sum((end - start).total_seconds() * 1000 for start, end in windows)
    expected = rate * window_ms
    counted = [_texts_between(texts, start, end) for start, end in windows]
    inside = sum(counted)

    assert inside >= max(1, expected / 4), (
        f"Grep 期间另一会话停流了：{window_ms:.1f} ms 的窗口（{len(windows)} 次）里"
        f" B 只有 {inside} 帧 text（逐次 {counted}；整条流的平均帧率 {rate:.3f} 帧/ms"
        f" → 窗口内应有 ~{expected:.1f} 帧）"
    )
