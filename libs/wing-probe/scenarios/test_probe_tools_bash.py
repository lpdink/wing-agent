"""Bash 工具场景覆盖输出形状、超时与命令确认的各种答复。

- **回执形状**：``[exit code: N | Ts]`` 打头，stdout 原文在下、stderr 加 ``[stderr] `` 前缀；
  非零退出是 `ToolError`（同一份形状，`tool_success=false`）——模型据此分流；
- **超时**：``timeout`` 秒到点后杀进程组，回执带 ``Error: Command timed out after Ns
  (budget Ms).`` + 一句「可用更大的 ``timeout`` 重跑」（实测耗时与本次预算都写出来）
  与已读到的 partial stdout / stderr（半截输出不丢）；
- **执行失败**（cwd 被删）：``[exit code: -1]\\nError executing command: …``；
- **非 yolo 会话**：每条非空命令一律先问；答复各出口——
  认不出的答复 → **重问**（不改写原问句，换成``⚠️ Please choose one of the options.``）、
  未答占位符 → 拒绝、取消哨兵 → 拒绝、``y`` → 执行、``yolo`` → 执行并把会话切成 yolo
  （此后不再问）；
- 只有空串免问。全空白命令仍须确认，旧配置不能授权任何非空命令。

断言面：事件时间线（工具回执、ask 载荷与次数）、workspace 文件、配置保存回执。
"""

from __future__ import annotations

import re

import pytest
import yaml

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
BASH_MODEL = "probe/tools-bash"
BASH_CONFIRM_MODEL = "probe/tools-bash-confirm"
BASH_RELOAD_MODEL = "probe/tools-bash-reload"

#: 前端在确认页点取消时回写的哨兵 / 未答占位符（提问协议的一部分，不是展示文案）。
CANCEL_TOKEN = "__wing_ask_cancelled__"
UNANSWERED = "(user did not answer)"

REJECTED = "❌ Command rejected by user."
RE_ASK = "⚠️ Please choose one of the options."

#: 危险命令问句的 tab 标签（回写前缀）。
CONFIRM_HEADER = "Dangerous command"


def _result(session: Session, call_id: str) -> Event:
    matches = [
        event
        for event in session.watch.events(type="tool_call_result")
        if event.data["tool_call_id"] == call_id
    ]
    assert len(matches) == 1, [event.data for event in matches]
    return matches[0]


def _ask_count(session: Session) -> int:
    return len(session.watch.events(type="ask"))


@pytest.mark.probe_env(models=[BASH_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_bash_output_shapes_timeout_and_missing_cwd(probe: Probe) -> None:
    """四条命令钉住回执形状、超时半截输出与执行失败（cwd 被删）。

    WHEN yolo 会话里依次跑「stdout+stderr 都非空」「非零退出」「静默成功」「超时」
    与「workspace 被删后再跑一条」
    THEN 成功项形状逐字对上、非零退出是 `tool_success=false` 的同一份形状、超时回执带
    ``timed out`` 与 partial stdout/stderr、删掉 cwd 后的那条报
    ``[exit code: -1]\\nError executing command: …`` 且轮次照常收尾。
    """
    probe.register(
        BASH_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Bash",
                    {"command": "printf out; printf err 1>&2"},
                    id="b_streams",
                ),
                ToolCall("Bash", {"command": "printf boom 1>&2; exit 3"}, id="b_fail"),
                ToolCall("Bash", {"command": "true"}, id="b_silent"),
                ToolCall(
                    "Bash",
                    {
                        "command": "printf partial; printf perr 1>&2; sleep 5",
                        "timeout": 1,
                    },
                    id="b_timeout",
                ),
                ToolCall("Bash", {"command": "printf '\\377\\376'"}, id="b_non_utf8"),
            ]
        ),
        Turn.of(text="first batch"),
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Bash",
                    {"command": "cd / && rm -rf " + str(probe.workspace / "run")},
                    id="b_cleanup",
                )
            ]
        ),
        Turn.of(text="cleanup"),
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf hi"}, id="b_no_cwd")]),
        Turn.of(text="no cwd"),
    )

    session = await probe.session(
        model=BASH_MODEL,
        tools=["Bash"],
        yolo=True,
        workspace=probe.workspace / "run",
    )
    await session.chat("run the first batch")

    streams = _result(session, "b_streams")
    assert streams.data["tool_success"] is True, streams.data
    assert re.fullmatch(
        r"\[exit code: 0 \| \d+s\]\nout\n\[stderr\] err",
        str(streams.data["tool_result"]),
    ), streams.data["tool_result"]

    failed = _result(session, "b_fail")
    assert failed.data["tool_success"] is False, failed.data
    assert re.fullmatch(
        r"\[exit code: 3 \| \d+s\]\n\[stderr\] boom",
        str(failed.data["tool_result"]),
    ), failed.data["tool_result"]

    silent = _result(session, "b_silent")
    assert silent.data["tool_success"] is True, silent.data
    assert re.fullmatch(r"\[exit code: 0 \| \d+s\]", str(silent.data["tool_result"])), (
        silent.data
    )

    timed_out = _result(session, "b_timeout")
    assert timed_out.data["tool_success"] is False, timed_out.data
    assert re.fullmatch(
        r"\[exit code: -1\]\nError: Command timed out after \ds \(budget 1s\)\.\n"
        r"The process group was killed\. Re-run with a larger `timeout` "
        r"argument \(seconds\) if it needs longer, or narrow the command if "
        r"it scans a large tree\.\n\n"
        r"--- partial stdout ---\npartial\n\n"
        r"--- partial stderr ---\nperr",
        str(timed_out.data["tool_result"]),
    ), timed_out.data["tool_result"]

    non_utf8 = _result(session, "b_non_utf8")
    assert non_utf8.data["tool_success"] is True, non_utf8.data
    assert str(non_utf8.data["tool_result"]).endswith("\n\ufffd\ufffd"), non_utf8.data

    # ── cwd 被删：执行失败是 ToolError，轮次不因此中断 ──
    await session.chat("remove the workspace")
    assert _result(session, "b_cleanup").data["tool_success"] is True
    assert not (probe.workspace / "run").exists()

    await session.chat("run without a workspace")
    no_cwd = _result(session, "b_no_cwd")
    assert no_cwd.data["tool_success"] is False, no_cwd.data
    assert str(no_cwd.data["tool_result"]).startswith(
        "[exit code: -1]\nError executing command: "
    ), no_cwd.data
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[BASH_CONFIRM_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_dangerous_command_reask_unanswered_cancel_y_and_yolo(
    probe: Probe,
) -> None:
    """非 yolo 会话的危险命令确认：重问 / 未答 / 取消 / 放行 / yolo 升级。

    WHEN 非 yolo 会话连发六条命令：先答认不出的词、再答未答占位符；再取消一条；
    再答 ``y``；再依次用**裸 token**、**全空白**、**夹空行的未答占位符** 回写同一条
    待答调用；最后答 ``yolo``，然后发第六条
    THEN 认不出的答复触发**重问**（新问句是选项提示，命令仍未执行）、未答占位符与取消
    哨兵都收场为拒绝（文件不存在）、``y`` 执行且文件内容逐字、裸 token / 全空白都按
    "认不出"重问、夹空行的答复里空行被忽略后仍是"未答"→拒绝、``yolo`` 执行并把会话
    切成 yolo——第六条命令不再产生 ask。
    """
    probe.register(
        BASH_CONFIRM_MODEL,
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf one > one.txt"})]),
        Turn.of(text="first handled"),
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf two > two.txt"})]),
        Turn.of(text="second handled"),
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf three > three.txt"})]),
        Turn.of(text="third handled"),
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf four > four.txt"})]),
        Turn.of(text="fourth handled"),
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf five > five.txt"})]),
        Turn.of(text="fifth handled"),
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf six > six.txt"})]),
        Turn.of(text="sixth handled"),
    )
    session = await probe.session(model=BASH_CONFIRM_MODEL, tools=["Bash"])

    # ── ① 认不出的答复 → 重问；未答占位符 → 拒绝 ──
    await session.send("run the first command")
    first_ask = await session.watch.expect("ask", within=15)
    assert "printf one > one.txt" in first_ask.data["questions"][0]["question"]
    await session.answer(first_ask, "maybe")

    reasked = await session.watch.expect("ask", within=15)
    assert reasked.data["questions"][0]["question"] == RE_ASK, reasked.data
    assert reasked.data["tool_call_id"] == first_ask.data["tool_call_id"], reasked.data

    await session.answer(reasked, UNANSWERED)
    first_result = await session.watch.expect("turn_result", within=20)
    assert first_result.data["subtype"] == "success", first_result.data
    rejected_one = session.watch.events(
        type="tool_call_result", where={"tool_call_id": first_ask.data["tool_call_id"]}
    )
    assert len(rejected_one) == 1, rejected_one
    assert rejected_one[0].data["tool_success"] is False, rejected_one[0].data
    assert rejected_one[0].data["tool_result"] == REJECTED, rejected_one[0].data
    probe.files.assert_missing("one.txt")

    # ── ② 取消哨兵 → 拒绝 ──
    await session.send("run the second command")
    second_ask = await session.watch.expect("ask", within=15)
    # 取消是**裸哨兵**（确认页 / ACP decline 的同一条回写）：带 `header: ` 前缀会被
    # 当成"答了一个认不出的选项"进而重问，而不是取消。
    await session.answer(second_ask.data["tool_call_id"], CANCEL_TOKEN)
    second_result = await session.watch.expect("turn_result", within=20)
    assert second_result.data["subtype"] == "success", second_result.data
    cancelled = session.watch.events(
        type="tool_call_result", where={"tool_call_id": second_ask.data["tool_call_id"]}
    )
    assert cancelled[0].data["tool_success"] is False
    assert cancelled[0].data["tool_result"] == REJECTED, cancelled[0].data
    probe.files.assert_missing("two.txt")

    # ── ③ 答 y → 执行 ──
    await session.send("run the third command")
    third_ask = await session.watch.expect("ask", within=15)
    await session.answer(third_ask, "y")
    third_result = await session.watch.expect("turn_result", within=20)
    assert third_result.data["subtype"] == "success", third_result.data
    probe.files.assert_content("three.txt", equals="three")

    # ── ④ 裸 token / 全空白 / 夹空行的答复：前两种按"认不出"重问，最后一种仍是未答 ──
    await session.send("run the fourth command")
    raw_ask = await session.watch.expect("ask", within=15)
    raw_call_id = raw_ask.data["tool_call_id"]
    # 裸 token 不是最新协议（回写契约是逐行 `header: answer`）→ 认不出 → 重问。
    await session.send("yes", tool_call_id=raw_call_id)
    after_bare = await session.watch.expect("ask", within=15)
    assert after_bare.data["questions"][0]["question"] == RE_ASK, after_bare.data
    # 全空白的答复：没有任何非空行 → 同样重问。
    await session.send("\n   \n", tool_call_id=raw_call_id)
    after_blank = await session.watch.expect("ask", within=15)
    assert after_blank.data["questions"][0]["question"] == RE_ASK, after_blank.data
    # 夹着空行的答复（面板逐行回写时可能带空行）：空行被忽略，剩下的仍是"未答"。
    await session.send(
        f"{CONFIRM_HEADER}: {UNANSWERED}\n\n{CONFIRM_HEADER}: {UNANSWERED}",
        tool_call_id=raw_call_id,
    )
    raw_result = await session.watch.expect("turn_result", within=20)
    assert raw_result.data["subtype"] == "success", raw_result.data
    raw_rejected = session.watch.events(
        type="tool_call_result", where={"tool_call_id": raw_call_id}
    )
    assert raw_rejected[0].data["tool_success"] is False
    assert raw_rejected[0].data["tool_result"] == REJECTED, raw_rejected[0].data
    probe.files.assert_missing("four.txt")

    # ── ⑤ 答 yolo → 执行，并把会话切成 yolo ──
    await session.send("run the fifth command")
    fifth_ask = await session.watch.expect("ask", within=15)
    await session.answer(fifth_ask, "yolo")
    fifth_result = await session.watch.expect("turn_result", within=20)
    assert fifth_result.data["subtype"] == "success", fifth_result.data
    probe.files.assert_content("five.txt", equals="five")
    asks_before = _ask_count(session)

    # ── ⑥ 会话已是 yolo：第六条不再问 ──
    sixth = await session.chat("run the sixth command", within=20)
    assert sixth.data["subtype"] == "success", sixth.data
    probe.files.assert_content("six.txt", equals="six")
    assert _ask_count(session) == asks_before, "yolo 升级后不该再问"
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[BASH_RELOAD_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_only_empty_command_skips_confirmation_after_reload(probe: Probe) -> None:
    """重载旧文件并保存无关设置后，每条非空命令仍须单独确认。"""
    probe.register(
        BASH_RELOAD_MODEL,
        Turn.of(tool_calls=[ToolCall("Bash", {"command": ""}, id="empty")]),
        Turn.of(text="empty handled"),
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "   "}, id="blank")]),
        Turn.of(text="blank handled"),
        Turn.of(
            tool_calls=[
                ToolCall("Bash", {"command": "printf first > first.txt"}, id="first")
            ]
        ),
        Turn.of(text="first handled"),
        Turn.of(
            tool_calls=[
                ToolCall("Bash", {"command": "echo second > second.txt"}, id="second")
            ]
        ),
        Turn.of(text="second handled"),
    )
    session = await probe.session(model=BASH_RELOAD_MODEL, tools=["Bash"], yolo=False)
    http = probe.driver_required.http
    path = probe.env.config_path
    old = yaml.safe_load(path.read_bytes())
    # 一个曾经会放行 printf 的规则和一个坏规则都不能改变确认流程。
    old["safe_command_patterns"] = ["^printf ", "["]
    path.write_text(yaml.safe_dump(old, sort_keys=False), encoding="utf-8")
    reloaded = await http.reload()
    assert reloaded["ok"], reloaded
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    assert "safe_command_patterns" not in document
    document["log"]["level"] = "WARNING"
    saved = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert saved["ok"] and saved["reload"]["ok"], saved
    assert saved["changed"] == ["log.level"], saved
    assert (
        yaml.safe_load(path.read_bytes())["safe_command_patterns"]
        == old["safe_command_patterns"]
    )

    empty = await session.chat("run an empty command", within=20)
    assert empty.data["subtype"] == "success", empty.data
    empty_result = _result(session, "empty")
    assert empty_result.data["tool_success"] is True, empty_result.data
    assert re.fullmatch(
        r"\[exit code: 0 \| \d+s\]", str(empty_result.data["tool_result"])
    ), empty_result.data
    session.watch.assert_never("ask")

    # 命令保留原始空格，答复才会去掉首尾空白。
    await session.send("run a whitespace-only command")
    ask = await session.watch.expect("ask", within=15)
    assert ask.data["tool_call_id"] == "blank"
    assert "```bash\n   \n```" in ask.data["questions"][0]["question"]
    assert not session.watch.events(
        "tool_execution_timing", where={"tool_call_id": "blank"}
    )
    await session.answer(ask, "  y  ")
    blank = await session.watch.expect("turn_result", within=20)
    assert blank.data["subtype"] == "success", blank.data
    blank_result = _result(session, "blank")
    assert blank_result.data["tool_success"] is True, blank_result.data
    assert re.fullmatch(
        r"\[exit code: 0 \| \d+s\]", str(blank_result.data["tool_result"])
    ), blank_result.data
    assert _ask_count(session) == 1

    await session.send("write the first file")
    ask = await session.watch.expect("ask", within=15)
    assert ask.data["tool_call_id"] == "first"
    assert "printf first > first.txt" in ask.data["questions"][0]["question"]
    probe.files.assert_missing("first.txt")
    await session.answer(ask, "  Y  ")
    first = await session.watch.expect("turn_result", within=20)
    assert first.data["subtype"] == "success", first.data
    assert _result(session, "first").data["tool_success"] is True
    probe.files.assert_content("first.txt", equals="first")

    await session.send("write the second file")
    ask = await session.watch.expect("ask", within=15)
    assert ask.data["tool_call_id"] == "second"
    assert "echo second > second.txt" in ask.data["questions"][0]["question"]
    await session.answer(ask, "n")
    second = await session.watch.expect("turn_result", within=20)
    assert second.data["subtype"] == "success", second.data
    refused = _result(session, "second")
    assert refused.data["tool_success"] is False
    assert refused.data["tool_result"] == REJECTED
    probe.files.assert_missing("second.txt")
    assert _ask_count(session) == 3
    session.watch.assert_never("error")
