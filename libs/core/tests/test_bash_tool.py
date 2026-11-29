"""Bash 工具本体：危险命令确认链、执行/超时/打断语义。

`is_dangerous_command` 的判定逻辑已有测试（test_dangerous_command.py），这里测
命令执行侧的路由与拆卸：确认对话框的四种归宿、超时后进程组清理、取消时
不留迟到副作用、中断钩子的注册/注销配对。
"""

from __future__ import annotations

import asyncio
import os
from pathlib import Path
from typing import cast

import pytest

from _support import wait_until_async
from wing.schema import ToolError
from wing.event import ASK_CANCEL_TOKEN, UNANSWERED_ANSWER
from wing.tools.builtin.bash import (
    FEEDBACK_TIMEOUT,
    _drain_pipes,
    _format_result,
    _format_timeout_result,
    _parse_feedback,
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


# ── 结果格式化 / 管道排空 ─────────────────────────────────────


class TestFormatting:
    async def test_result_without_output_is_exit_code_only(self):
        assert _format_result(0, b"", b"", 2) == "[exit code: 0 | 2s]"

    async def test_result_with_stderr_only(self):
        assert _format_result(1, b"", b"bad", 1) == (
            "[exit code: 1 | 1s]\n[stderr] bad"
        )

    async def test_timeout_result_without_partial_output(self):
        assert _format_timeout_result(b"", b"", 5) == (
            "[exit code: -1]\nError: Command timed out after 5s"
        )

    async def test_timeout_result_includes_both_streams(self):
        out = _format_timeout_result(b"out", b"err", 5)

        assert "--- partial stdout ---\nout" in out
        assert "--- partial stderr ---\nerr" in out


class _FakeStream:
    def __init__(self, chunks: list[bytes], error: Exception | None = None) -> None:
        self._chunks = list(chunks)
        self._error = error

    def at_eof(self) -> bool:
        return not self._chunks

    async def read(self, n: int) -> bytes:
        if self._error is not None and not self._chunks:
            raise self._error
        return self._chunks.pop(0) if self._chunks else b""


def _as_process(proc: object) -> "asyncio.subprocess.Process":
    """假件冒充进程（`_drain_pipes` 只消费 stdout/stderr 两个属性）。"""
    return cast("asyncio.subprocess.Process", proc)


class _FakeProcess:
    def __init__(self, stdout: _FakeStream | None, stderr: _FakeStream | None) -> None:
        self.stdout = stdout
        self.stderr = stderr


class TestDrainPipes:
    async def test_collects_both_streams(self):
        proc = _FakeProcess(_FakeStream([b"out"]), _FakeStream([b"err"]))

        stdout, stderr = await _drain_pipes(_as_process(proc))

        assert (stdout, stderr) == (b"out", b"err")

    async def test_missing_streams_are_skipped(self):
        proc = _FakeProcess(None, None)

        assert await _drain_pipes(_as_process(proc)) == (b"", b"")

    async def test_read_error_ends_draining_quietly(self):
        """管道读取失败（对端已关）当作读完：已收到的字节仍要返回。"""
        proc = _FakeProcess(
            _FakeStream([b"first"], error=OSError("closed")), _FakeStream([])
        )

        stdout, stderr = await _drain_pipes(_as_process(proc))

        assert stdout == b"first" and stderr == b""

    async def test_slow_stream_times_out_without_raising(self):
        """整体等待有上限：排空不能变成新的挂起源。"""

        class _Never(_FakeStream):
            """永不到头的流：`read` 一直挂着，直到排空超时。"""

            async def read(self, n: int) -> bytes:
                await asyncio.sleep(60)
                return b""

        proc = _FakeProcess(_Never([]), _Never([]))

        assert await _drain_pipes(_as_process(proc), timeout=0.05) == (b"", b"")
