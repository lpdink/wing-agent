"""检查网关日志的关联 ID、真实相对源码路径和非终端输出。"""

from __future__ import annotations

import asyncio
import re

import pytest
from _log_helpers import wait_for_log

from wing_probe import Probe, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间不共享）。
LOG_MODEL = "probe/log-context"
COMPACT_MODEL = "probe/log-context-compact"

#: 压缩产物（假 Provider 的压缩调用返回带 ``<summary>`` 的文本）。
SUMMARY_TEXT = "Task: answer the user. State: one turn done. Next: continue."

_STAMP = r"\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}"

_HEADER = "[DONE] openai_compat response header received"


def _info_line(context: str, message: str) -> re.Pattern[str]:
    return re.compile(
        rf"^{_STAMP} - INFO - \[{re.escape(context)}\] - "
        rf"gateway/internal/app/metrics_routes\.go:\d+ - {re.escape(message)}$",
        re.MULTILINE,
    )


@pytest.mark.probe_env(models=[LOG_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_turn_logs_carry_correlation_and_relative_path(probe: Probe) -> None:
    """WHEN 跑完一个文本轮，THEN 日志行带关联段与相对路径。"""
    probe.register(LOG_MODEL, Turn.of(text="ok"))
    session = await probe.session(model=LOG_MODEL)

    request_id = await session.send("hello logs")
    result = await session.watch.expect("turn_result", within=15)
    assert result.data["subtype"] == "success", result.data

    context = f"{session.session_id} {request_id}"
    content = await wait_for_log(probe, _info_line(context, _HEADER))
    assert _info_line(context, "Running turn").search(content), content
    assert not re.search(r" - /[^\n]*:\d+ - ", content), content
    assert "\x1b[" not in content

    # 非 tty 的守护进程 stdout 不上色（gateway.log 保持可 grep）。
    assert "\x1b[" not in probe.env.log_tail()


@pytest.mark.probe_env(models=[COMPACT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_compact_and_release_logs_carry_session(probe: Probe) -> None:
    """WHEN 显式 compact / release，THEN 两条链路各自的日志行带 ``[<sid>]``。

    只看「只带 session、不带 request id」的行：turn 的行都带 request id，
    这种形态是显式绑定生效的独有指纹（删掉任一处绑定，断言即失败）。
    """
    probe.register(
        COMPACT_MODEL,
        Turn.of(text="hello"),
        Turn.of(text=f"<summary>{SUMMARY_TEXT}</summary>"),
    )
    session = await probe.session(model=COMPACT_MODEL)
    await session.chat("hi")
    sid = session.session_id

    await session.compact()

    # release 需要先退订（订阅中的会话是用户工作集，release 被 409 拒绝）。
    driver = probe.driver_required
    await driver.http.unsubscribe(session.session_id, driver.client_id)
    response = await session.release()
    assert response["released"] is True, response

    compact_line = _info_line(sid, "[DONE] openai_compat sync call")
    evict_line = _info_line(sid, f"Session evicted: {sid} (released)")
    content = await wait_for_log(probe, evict_line)
    assert compact_line.search(content), content
    assert evict_line.search(content), content


@pytest.mark.probe_env(models=[LOG_MODEL])
@pytest.mark.asyncio
async def test_parallel_turns_keep_their_own_log_context(probe: Probe) -> None:
    probe.register(LOG_MODEL, Turn.of(text="one"), Turn.of(text="two"))
    sessions = [await probe.session(model=LOG_MODEL) for _ in range(2)]
    requests = await asyncio.gather(*(session.send("parallel") for session in sessions))
    assert requests[0] != requests[1]
    for session, request in zip(sessions, requests, strict=True):
        context = f"{session.session_id} {request}"
        content = await wait_for_log(probe, _info_line(context, _HEADER))
        assert _info_line(context, "Running turn").search(content), content
    for session, other_request in zip(sessions, reversed(requests), strict=True):
        assert f"[{session.session_id} {other_request}]" not in content, content
