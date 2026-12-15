"""Bash 工具本体：危险命令确认链、执行/超时/打断语义。

`is_dangerous_command` 的判定逻辑已有测试（test_dangerous_command.py），这里测
命令执行侧的路由与拆卸：确认对话框的四种归宿、超时后进程组清理、取消时
不留迟到副作用、中断钩子的注册/注销配对。
"""

from __future__ import annotations

import asyncio
import os
import re
import sys
import time
from pathlib import Path
from typing import cast

import pytest

from _support import wait_until_async
from wing.config import get_wing_home
from wing.schema import ToolError
from wing.event import ASK_CANCEL_TOKEN, UNANSWERED_ANSWER
from wing.tools.builtin.bash import (
    FEEDBACK_TIMEOUT,
    _Capture,
    _format_result,
    _format_timeout_result,
    _join,
    _parse_feedback,
    _pump,
    execute_shell,
)

pytestmark = pytest.mark.asyncio

#: 长睡进程的秒数。`pgrep -f` 看的是**整机**进程表：一台机器上并行开几个 worktree
#: 跑同一套用例时，固定的 `sleep 3737` 会被别人的用例扫到（假红）。唯一性放进**小数位**
#: （`120.<pid>`）而不是整数部分：整数成千上万秒意味着任何一次被打断的轮次都会在机器上
#: 留一个活好几小时的孤儿，而 120 秒的窗口够跑完断言、又不至于攒下来。
_SLEEP_SECONDS = f"120.{os.getpid()}"


class _StubCtx:
    """最小 ToolContext 替身：记录 ask_feedback 调用与中断钩子生命周期。"""

    def __init__(
        self,
        *,
        yolo: bool = False,
        cwd: Path | None = None,
        answers: list[str] | Exception | None = None,
    ) -> None:
        self.session_id = "sess-bash-test"
        self.yolo = yolo
        self.cwd = cwd
        self._answers: list = (
            []
            if answers is None
            else (answers if isinstance(answers, list) else [answers])
        )
        self.asks: list[tuple] = []
        self.events: list = []
        self.hooks: dict[str, object] = {}
        self._hook_seq = 0

    # ── ToolContext 面 ──
    def set_yolo(self, value: bool) -> None:
        self.yolo = value

    def set_cwd(self, path: Path | None) -> None:
        self.cwd = path

    async def ask_feedback(self, event, timeout: float) -> str:
        self.asks.append((event, timeout))
        answer = self._answers.pop(0) if self._answers else "y"
        if isinstance(answer, Exception):
            raise answer
        return answer

    def emit(self, event) -> None:
        self.events.append(event)

    def register_interrupt_hook(self, hook) -> str:
        self._hook_seq += 1
        hook_id = f"hook-{self._hook_seq}"
        self.hooks[hook_id] = hook
        return hook_id

    def unregister_interrupt_hook(self, hook_id: str) -> None:
        self.hooks.pop(hook_id, None)


async def _pgrep(pattern: str) -> list[str]:
    proc = await asyncio.create_subprocess_shell(
        f"pgrep -f '{pattern}' || true",
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    out, _ = await proc.communicate()
    return [line for line in out.decode().splitlines() if line.strip()]


# ── 路由：危险命令 / 白名单 ────────────────────────────────────


class TestExecuteShellRouting:
    async def test_yolo_skips_confirmation(self, tmp_path):
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        result = await execute_shell("echo skip-ask", ctx=ctx)

        assert "skip-ask" in result and ctx.asks == []

    async def test_whitelisted_command_skips_confirmation(self, tmp_path, monkeypatch):
        monkeypatch.setattr(
            "wing.tools.builtin.bash.is_dangerous_command", lambda cmd: False
        )
        ctx = _StubCtx(yolo=False, cwd=tmp_path)

        result = await execute_shell("echo safe", ctx=ctx)

        assert "safe" in result and ctx.asks == []

    async def test_dangerous_command_asks_before_running(self, tmp_path):
        ctx = _StubCtx(yolo=False, cwd=tmp_path, answers=["Dangerous command: y"])

        result = await execute_shell("echo confirmed", ctx=ctx)

        assert "confirmed" in result
        ((event, timeout),) = ctx.asks
        assert timeout == FEEDBACK_TIMEOUT
        ((question,),) = [event.questions]
        assert question["id"] == "dangerous_command"
        assert question["header"] == "Dangerous command"
        assert question["multiSelect"] is False
        assert [o["label"] for o in question["options"]] == ["y", "n", "yolo"]
        assert "Dangerous command detected" in question["question"]
        assert "echo confirmed" in question["question"]


class TestDangerousCommandAnswers:
    async def test_no_rejects_command(self, tmp_path):
        ctx = _StubCtx(cwd=tmp_path, answers=["Dangerous command: n"])

        with pytest.raises(ToolError, match="Command rejected by user"):
            await execute_shell("echo nope", ctx=ctx)

    async def test_yolo_answer_enables_yolo_and_runs(self, tmp_path):
        ctx = _StubCtx(cwd=tmp_path, answers=["Dangerous command: yolo"])

        result = await execute_shell("echo yolo-run", ctx=ctx)

        assert "yolo-run" in result
        assert ctx.yolo is True  # 记忆到会话，后续命令不再询问

    async def test_invalid_answer_reprompts(self, tmp_path):
        ctx = _StubCtx(cwd=tmp_path, answers=["maybe", "Dangerous command: y"])

        result = await execute_shell("echo retried", ctx=ctx)

        assert "retried" in result
        assert len(ctx.asks) == 2
        first, second = (ask[0].questions[0]["question"] for ask in ctx.asks)
        assert first.startswith("⚠️ Dangerous command detected")
        assert second == "⚠️ Please choose one of the options."

    async def test_feedback_timeout_fails_closed(self, tmp_path):
        ctx = _StubCtx(cwd=tmp_path, answers=asyncio.TimeoutError())

        with pytest.raises(ToolError, match="Feedback timeout"):
            await execute_shell("echo never", ctx=ctx)

    @pytest.mark.parametrize(
        ("raw", "expected"),
        [
            # 唯一契约：`header: answer`（单问题也一行）
            ("Dangerous command: y", "y"),
            ("Dangerous command:  Y ", "y"),
            ("Dangerous command: N", "n"),
            ("Dangerous command: YOLO", "yolo"),
            # 裸 token 是已退役的面板回写格式，不再接受
            ("y", None),
            ("YOLO", None),
            ("yes", None),
            ("", None),
        ],
    )
    async def test_parse_feedback(self, raw, expected):
        assert _parse_feedback(raw) == expected

    async def test_panel_shaped_answer_is_accepted(self, tmp_path):
        """面板回写 `header: answer`（questions 形态的逐字契约）同样生效。"""
        ctx = _StubCtx(cwd=tmp_path, answers=["Dangerous command: y"])

        result = await execute_shell("echo panel-answer", ctx=ctx)

        assert "panel-answer" in result
        assert ctx.yolo is False

    async def test_cancel_rejects_command(self, tmp_path):
        """用户取消提问 → 命令不执行（最保守归宿，等价于拒绝）。"""
        ctx = _StubCtx(cwd=tmp_path, answers=[ASK_CANCEL_TOKEN])

        with pytest.raises(ToolError, match="Command rejected by user"):
            await execute_shell("echo cancelled", ctx=ctx)

    async def test_unanswered_confirm_rejects_without_reprompting(self, tmp_path):
        """「未答」（取消卡片 / 跳过本题）按拒绝收场，不重问。

        ACP 回退路径上客户端取消 permission 卡片、或选 Skip，回写的都是这个占位；
        判成「答错」会重问同一张卡——用户再取消就成死循环。
        """
        ctx = _StubCtx(
            cwd=tmp_path, answers=[f"Dangerous command: {UNANSWERED_ANSWER}"]
        )

        with pytest.raises(ToolError, match="Command rejected by user"):
            await execute_shell("echo unanswered", ctx=ctx)

        assert len(ctx.asks) == 1


# ── 执行：成功 / 失败 / 超时 / 异常 ────────────────────────────


class TestExecuteCommand:
    async def test_success_includes_exit_code_and_elapsed(self, tmp_path):
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        result = await execute_shell("echo out; echo err >&2", ctx=ctx)

        assert "out" in result and "[stderr] err" in result
        assert result.startswith("[exit code: 0 | ")
        assert ctx.hooks == {}  # 中断钩子注销

    async def test_nonzero_exit_raises_with_output(self, tmp_path):
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        with pytest.raises(ToolError) as excinfo:
            await execute_shell("echo partial; exit 3", ctx=ctx)

        assert "[exit code: 3 | " in str(excinfo.value)
        assert "partial" in str(excinfo.value)
        assert ctx.hooks == {}

    async def test_env_carries_session_id(self, tmp_path):
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        result = await execute_shell("echo $WING_SESSION_ID", ctx=ctx)

        assert "sess-bash-test" in result

    async def test_timeout_kills_process_group_and_reports_partial(self, tmp_path):
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        with pytest.raises(ToolError) as excinfo:
            await execute_shell(
                f"echo before; sleep {_SLEEP_SECONDS}", ctx=ctx, timeout=1
            )

        message = str(excinfo.value)
        assert message.startswith("[exit code: -1]")
        assert "Command timed out after" in message
        assert "--- partial stdout ---" in message and "before" in message
        assert await _pgrep(f"slee[p] {_SLEEP_SECONDS}") == []
        assert ctx.cwd == tmp_path  # 超时不动工作目录

    async def test_spawn_failure_wrapped_as_tool_error(self, tmp_path):
        ctx = _StubCtx(yolo=True, cwd=tmp_path / "gone")

        with pytest.raises(ToolError, match="Error executing command"):
            await execute_shell("echo x", ctx=ctx)

    async def test_cancellation_kills_process_and_propagates(self, tmp_path):
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        task = asyncio.create_task(
            execute_shell(f"sleep {_SLEEP_SECONDS}", ctx=ctx, timeout=60)
        )
        # 钩子注册 = 子进程已起、进程组已知（打断清理的前提）。
        await wait_until_async(lambda: bool(ctx.hooks))
        task.cancel()

        with pytest.raises(asyncio.CancelledError):
            await task

        assert await _pgrep(f"slee[p] {_SLEEP_SECONDS}") == []
        assert ctx.hooks == {}


# ── 结果格式化 / 输出收集 ─────────────────────────────────────


class TestFormatting:
    async def test_result_without_output_is_exit_code_only(self):
        assert _format_result(0, "", "", 2) == "[exit code: 0 | 2s]"

    async def test_result_with_stderr_only(self):
        assert _format_result(1, "", "bad", 1) == "[exit code: 1 | 1s]\n[stderr] bad"

    async def test_timeout_result_without_partial_output(self):
        assert _format_timeout_result("", "", 5) == (
            "[exit code: -1]\nError: Command timed out after 5s"
        )

    async def test_timeout_result_includes_both_streams(self):
        out = _format_timeout_result("out", "err", 5)

        assert "--- partial stdout ---\nout" in out
        assert "--- partial stderr ---\nerr" in out


#: 落盘路径在标记里的那段话（`common/truncate.SpillWriter.note()`）。
_SPILL_RE = re.compile(r"full result saved to: (?P<path>\S*wing_truncated_\S+?\.txt)")


def _capture(max_chars: int = 100, keep_chars: int = 10, **kwargs) -> _Capture:
    """收集器替身：落盘目录用当前 `WING_HOME`（每测试一枚临时目录）。"""
    return _Capture(
        max_chars=max_chars,
        keep_chars=keep_chars,
        tmp_dir=get_wing_home() / "tmp",
        **kwargs,
    )


def _spill_path(text: str) -> Path:
    match = _SPILL_RE.search(text)
    assert match is not None, text
    return Path(match.group("path"))


class TestCapture:
    """有界收集器：未超限逐字等价、超限头尾 + 落盘、落盘再封顶。"""

    async def test_under_limit_text_is_the_raw_output(self):
        """未超限 → 原文（与今天的 `bytes.decode` 路径逐字相同）。"""
        capture = _capture()
        capture.feed(b"hello ")
        capture.feed("wörld".encode())
        capture.eof()

        assert capture.text() == "hello wörld"

    async def test_incremental_decode_matches_one_shot_decode(self):
        """多字节字符被 chunk 切断也不能散架（字符口径，不是字节口径）。"""
        payload = "aé漢🙂" * 3
        capture = _capture(max_chars=1000)

        raw = payload.encode()
        for index in range(len(raw)):
            capture.feed(raw[index : index + 1])
        capture.eof()

        assert capture.text() == payload

    async def test_truncated_utf8_tail_matches_bytes_decode(self):
        """流尾半截字符按 `replace` 补 U+FFFD——与今天的解码口径差一个字都不行。"""
        capture = _capture(max_chars=1000)
        capture.feed(b"ok\xe6")
        capture.eof()

        assert capture.text() == b"ok\xe6".decode("utf-8", errors="replace")

    async def test_at_exact_max_length_is_not_truncated(self):
        """阈值口径与 `_maybe_truncate` 共用：`len(result) <= max_length` 不截断。"""
        capture = _capture(max_chars=8, keep_chars=3)
        capture.feed(b"12345678")
        capture.eof()

        assert capture.text() == "12345678"

    async def test_over_limit_keeps_head_and_tail_and_spills_the_whole_stream(self):
        payload = "HEAD" + "x" * 500 + "TAIL"
        capture = _capture(max_chars=100, keep_chars=5)

        capture.feed(payload.encode())
        capture.eof()

        text = capture.text()
        saved = _spill_path(text)
        assert text == (
            f"HEADx\n... [truncated, original length: 508 chars, "
            f"full result saved to: {saved}. Use Read tool to view it.]\nxTAIL"
        )
        # 落盘文件是这一条流的**完整**原文（标记与头尾只对模型可见的字符串生效）。
        assert saved.read_text(encoding="utf-8") == payload
        assert saved.parent == get_wing_home() / "tmp"
        assert saved.name.startswith("wing_truncated_")

    async def test_over_limit_only_keeps_keep_chars_in_memory(self):
        """内存里只留头尾各 keep_chars 个字符：灌 8 MB 也不涨。"""
        capture = _capture(max_chars=64, keep_chars=7)

        for _ in range(128):
            capture.feed(b"a" * 65536)
        capture.eof()

        assert len(capture._head) == len(capture._tail) == 7
        text = capture.text()
        assert "original length: 8388608 chars" in text
        assert len(text) < 400

    async def test_spill_is_capped_and_counting_continues(self):
        """落盘封顶：越过上限后只计数不写盘，标记里说明到了上限。"""
        capture = _capture(max_chars=10, keep_chars=4, spill_cap_bytes=32)

        capture.feed(b"a" * 1000)
        capture.eof()

        text = capture.text()
        saved = _spill_path(text)
        assert saved.read_bytes() == b"a" * 32
        assert "capped at the 32 bytes spill cap" in text
        assert "original length: 1000 chars" in text

    async def test_zero_keep_chars_still_truncates(self):
        capture = _capture(max_chars=10, keep_chars=0)
        capture.feed(b"abcdefghijklmno")
        capture.eof()

        text = capture.text()
        assert "original length: 15 chars" in text
        assert "abc" not in text and "no\n" not in text


class _FakeStream:
    def __init__(self, chunks: list[bytes], error: Exception | None = None) -> None:
        self._chunks = list(chunks)
        self._error = error

    async def read(self, n: int) -> bytes:
        if self._error is not None and not self._chunks:
            raise self._error
        return self._chunks.pop(0) if self._chunks else b""


class _Never(_FakeStream):
    """永不到头的流：`read` 一直挂着，直到 reader 被取消。"""

    async def read(self, n: int) -> bytes:
        await asyncio.sleep(60)
        return b""


def _as_stream(stream: object) -> asyncio.StreamReader:
    """假件冒充 StreamReader（`_pump` 只消费 `read` 一个方法）。"""
    return cast("asyncio.StreamReader", stream)


class TestPump:
    async def test_pumps_until_eof(self):
        capture = _capture()

        await _pump(_as_stream(_FakeStream([b"out", b"-more"])), capture)

        assert capture.text() == "out-more"

    async def test_missing_stream_is_skipped(self):
        capture = _capture()

        await _pump(None, capture)

        assert capture.text() == ""

    async def test_read_error_keeps_what_was_already_read(self):
        """管道读取失败（对端已关）当作读完：已收到的字节仍要留下。"""
        capture = _capture()

        await _pump(
            _as_stream(_FakeStream([b"first"], error=OSError("closed"))), capture
        )

        assert capture.text() == "first"


class TestJoin:
    async def test_waits_for_readers_to_finish(self):
        capture = _capture()
        task = asyncio.create_task(_pump(_as_stream(_FakeStream([b"out"])), capture))

        await _join([task], timeout=1.0)

        assert task.done() and capture.text() == "out"

    async def test_pending_readers_are_cancelled_and_awaited(self):
        """有界等待：hang 住的 reader 到点被取消，不留悬空 task。"""
        capture = _capture()
        tasks = [
            asyncio.create_task(_pump(_as_stream(_Never([])), capture))
            for _ in range(2)
        ]

        await _join(tasks, timeout=0.05)

        assert all(task.cancelled() for task in tasks)


def _python_out(text: str) -> str:
    """一条把 `text` 原样写到 stdout 的命令（用当前解释器，不赌 PATH）。"""
    return f"""{sys.executable} -c "import sys; sys.stdout.write('{text}')" """.strip()


class TestLargeOutput:
    """大输出：不起死锁（今天的假超时）、不失控（今天的 6.5 GB）。"""

    async def test_512k_stdout_does_not_wait_for_the_timeout(self, tmp_path):
        """>128 KiB 的输出曾经死锁在管道上，直到 timeout 才报「超时」。"""
        payload = "a" * (512 * 1024)
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        started = time.monotonic()
        result = await execute_shell(_python_out(payload), ctx=ctx, timeout=30)
        elapsed = time.monotonic() - started

        assert elapsed < 5, (
            f"超过 5s 才返回（timeout=30）——管道又被写满了：{elapsed:.1f}s"
        )
        assert result.startswith("[exit code: 0 | ")
        assert "original length: 524288 chars" in result
        saved = _spill_path(result)
        assert saved.read_text(encoding="utf-8") == payload

    async def test_large_stderr_does_not_wait_for_the_timeout(self, tmp_path):
        command = f"""{sys.executable} -c "import sys; sys.stderr.write('e' * 524288)" """.strip()
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        started = time.monotonic()
        result = await execute_shell(command, ctx=ctx, timeout=30)

        assert time.monotonic() - started < 5
        assert "[stderr] eeee" in result
        assert "original length: 524288 chars" in result

    async def test_runaway_output_is_bounded_on_the_timeout_path(
        self, tmp_path, monkeypatch
    ):
        """`yes` 类失控输出：结果与落盘都封顶（今天这里把网关吃成 6.5 GB）。"""
        monkeypatch.setattr("wing.tools.builtin.bash.SPILL_CAP_BYTES", 4096)
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        with pytest.raises(ToolError) as excinfo:
            await execute_shell("yes hello", ctx=ctx, timeout=1)

        text = str(excinfo.value)
        assert "Command timed out after" in text
        assert len(text) < 2000, len(text)
        assert _spill_path(text).stat().st_size == 4096
        assert "capped at the 4096 bytes spill cap" in text

    async def test_truncated_result_is_not_truncated_again_by_the_executor(
        self, tmp_path
    ):
        """Bash 自己产出标记之后，`_maybe_truncate` 拿到的是已经短了的字符串。"""
        from wing.agent.tool_executor import _maybe_truncate

        ctx = _StubCtx(yolo=True, cwd=tmp_path)
        result = await execute_shell(_python_out("a" * 524288), ctx=ctx, timeout=30)

        assert _maybe_truncate(result) == result

    async def test_disabled_truncation_still_caps_and_warns_once(
        self, tmp_path, monkeypatch, wing_warnings, _isolate_config
    ):
        """截断关掉 = 不截断，但仍然兜硬上限（否则 6.5 GB 的形态原样回来）。"""
        _isolate_config.tool_result_truncate.max_length = None
        monkeypatch.setattr("wing.tools.builtin.bash._DISABLED_HARD_CAP_CHARS", 500)
        monkeypatch.setattr("wing.tools.builtin.bash._warned_hard_cap", False)
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        first = await execute_shell(_python_out("a" * 4096), ctx=ctx, timeout=30)
        second = await execute_shell(_python_out("a" * 4096), ctx=ctx, timeout=30)

        assert "original length: 4096 chars" in first
        assert _spill_path(first).read_text(encoding="utf-8") == "a" * 4096
        assert "original length: 4096 chars" in second
        warnings = [m for m in wing_warnings if "still capped at 500 chars" in m]
        assert len(warnings) == 1, warnings
