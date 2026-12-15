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
from wing.tool_registry import tool_registry
from wing.tools.builtin.bash import (
    DEFAULT_TIMEOUT_SECONDS,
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


# ── 对外形状：schema 的默认预算 ────────────────────────────────


class TestSchemaSurface:
    async def test_schema_advertises_default_timeout(self):
        """schema 的 `default` 从函数签名内省而来：改默认值，模型看到的那份自动跟。

        它与执行侧的默认值是同一处声明（`DEFAULT_TIMEOUT_SECONDS`）；描述里再点一句
        「default 120」，模型不至于只看 `default` 字段而忽略它。

        写成 `async def` 是随本模块的 `pytestmark = pytest.mark.asyncio`：同步用例带
        这条标记会被 pytest-asyncio 报 PytestWarning（「marked ... but not async」）。
        """
        tool = tool_registry.get_tool("Bash")
        assert tool is not None
        properties = tool.to_openai()["function"]["parameters"]["properties"]

        assert properties["timeout"]["default"] == DEFAULT_TIMEOUT_SECONDS == 120
        assert "default 120" in tool.description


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
        assert _format_timeout_result("", "", 5, 120) == (
            "[exit code: -1]\n"
            "Error: Command timed out after 5s (budget 120s).\n"
            "The process group was killed. Re-run with a larger `timeout` "
            "argument (seconds) if it needs longer, or narrow the command if "
            "it scans a large tree."
        )

    async def test_timeout_result_reports_measured_elapsed_and_budget(self):
        """实测耗时与本次预算都写出来，并点名 `timeout` 参数。

        两个数混成一个，模型分不清「预算给少了」还是「命令真卡住」；不提参数名，
        它不知道该往哪加预算——下一条往往换成别的命令而不是加预算重跑。
        """
        out = _format_timeout_result("", "", 7, 300)

        assert "Command timed out after 7s (budget 300s)." in out
        assert "`timeout`" in out

    async def test_timeout_result_includes_both_streams(self):
        out = _format_timeout_result("out", "err", 5, 120)

        assert "--- partial stdout ---\nout" in out
        assert "--- partial stderr ---\nerr" in out


#: 落盘路径在标记里的那段话（`wing.spill.SpillWriter.note()`）。
_SPILL_RE = re.compile(r"full result saved to: (?P<path>\S*wing_truncated_\S+?\.txt)")


def _tmp_dir() -> Path:
    """落盘目录：当前 `WING_HOME` 下的 `tmp`（每测试一枚临时目录）。"""
    return get_wing_home() / "tmp"


def _capture(max_chars: int = 100, keep_chars: int = 10, **kwargs) -> _Capture:
    return _Capture(
        max_chars=max_chars, keep_chars=keep_chars, tmp_dir=_tmp_dir(), **kwargs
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
        """内存里只留头尾各 keep_chars 个字符：灌 8 MB，一个字节都不留在 `_raw` 里。"""
        capture = _capture(max_chars=64, keep_chars=7)

        for _ in range(128):
            capture.feed(b"a" * 65536)
        capture.eof()

        assert capture._raw == []  # 越过阈值那一批已经倒进落盘文件、不在内存里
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

    async def test_head_keeps_filling_across_chunks(self):
        """阈值那一批不够填满头（阈值 < keep）：后面的 chunk 接着填，尾一直跟到最后。"""
        capture = _capture(max_chars=4, keep_chars=6)
        for char in "abcdefghijkl":
            capture.feed(char.encode())
        capture.eof()

        text = capture.text()

        assert text.startswith("abcdef\n"), text
        assert text.endswith("\nghijkl"), text
        assert "original length: 12 chars" in text

    async def test_cut_short_stream_says_so_in_the_marker(self):
        """reader 被取消（join 超时）→ 标记里说明「断了」，N 不冒充完整长度。"""
        capture = _capture(max_chars=10, keep_chars=3)
        capture.feed(b"a" * 100)
        capture.cut_short()
        capture.eof()

        text = capture.text()

        assert "stream cut off after 100 chars;" in text
        assert "full result saved to:" in text

    async def test_discard_removes_the_spill_file(self):
        """被打断的那次调用路径不会交给任何人：落盘文件也要一起删掉，不留孤儿。"""
        capture = _capture(max_chars=10, keep_chars=3)
        capture.feed(b"a" * 100)
        capture.eof()
        saved = _spill_path(capture.text())

        capture.discard()

        assert not saved.exists()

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

    @property
    def remaining(self) -> int:
        """还没被读走的 chunk 数（断言「reader 有没有提前退出」）。"""
        return len(self._chunks)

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

    async def test_capture_failure_keeps_draining_the_pipe(self):
        """收集侧抛异常 → 停止收集、**继续排空**（reader 一死，子进程又卡在写管道上）。"""

        class _BoomCapture(_Capture):
            def feed(self, chunk: bytes) -> None:
                raise RuntimeError("capture exploded")

        stream = _FakeStream([b"one", b"two", b"three"])
        capture = _BoomCapture(max_chars=100, keep_chars=10, tmp_dir=_tmp_dir())

        await _pump(_as_stream(stream), capture)

        assert stream.remaining == 0, "reader 提前退出了：管道会被写满"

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

        assert await _join([task], timeout=1.0) == []

        assert task.done() and capture.text() == "out"

    async def test_reader_failure_is_logged_not_raised(self, wing_warnings):
        """reader 自己炸了只记一条 warning——排空失败不该把工具调用一起带走。"""

        async def _boom() -> None:
            raise ValueError("reader exploded")

        task = asyncio.create_task(_boom())

        assert await _join([task], timeout=1.0) == []
        assert any("reader exploded" in message for message in wing_warnings)

    async def test_pending_readers_are_cancelled_and_awaited(self):
        """有界等待：hang 住的 reader 到点被取消、不留悬空 task，并如实报「没读完」。"""
        capture = _capture()
        tasks = [
            asyncio.create_task(_pump(_as_stream(_Never([])), capture))
            for _ in range(2)
        ]

        cancelled = await _join(tasks, timeout=0.05)

        assert set(cancelled) == set(tasks)
        assert all(task.cancelled() for task in tasks)


def _python_out(count: int, char: str = "a") -> str:
    """一条往 stdout 打 ``count`` 个 ``char`` 的命令（用当前解释器，不赌 PATH）。

    体量走 ``*`` 而不是把字面量拼进命令行：Linux 单条 argv 上限 128 KiB
    （``MAX_ARG_STRLEN``），把 512 KiB 的字面量塞进 ``-c`` 的引号里会直接
    ``[Errno 7] Argument list too long``，命令根本没跑（macOS 上不设这个限）。
    """
    return f"""{sys.executable} -c "import sys; sys.stdout.write('{char}' * {count})" """.strip()


class TestLargeOutput:
    """大输出：不起死锁（今天的假超时）、不失控（今天的 6.5 GB）。"""

    async def test_512k_stdout_does_not_wait_for_the_timeout(self, tmp_path):
        """>128 KiB 的输出曾经死锁在管道上，直到 timeout 才报「超时」。"""
        payload = "a" * (512 * 1024)
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        started = time.monotonic()
        result = await execute_shell(_python_out(512 * 1024), ctx=ctx, timeout=30)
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
        result = await execute_shell(_python_out(524288), ctx=ctx, timeout=30)

        assert _maybe_truncate(result) == result

    async def test_cut_off_stream_is_marked_in_the_result(
        self, tmp_path, _isolate_config
    ):
        """有进程还攥着管道 → 残流等不到 EOF → 标记说「断了」，不拿已读量冒充全文。

        那个进程得跳出进程组（`os.setsid()`），否则 `kill_process_group` 把它一起收走、
        管道立刻 EOF，这条路径就走不到。输出只有 200 字符，但 `original length` 若不加
        说明，模型会以为拿到的是全文。
        """
        _isolate_config.tool_result_truncate.max_length = 50
        _isolate_config.tool_result_truncate.keep_chars = 5
        ctx = _StubCtx(yolo=True, cwd=tmp_path)
        escaped = (
            f"""{sys.executable} -c "import os, time; os.setsid(); time.sleep(10)" """
        )

        with pytest.raises(ToolError) as excinfo:
            await execute_shell(
                f"({escaped.strip()} &); {_python_out(200)}; sleep 30",
                ctx=ctx,
                timeout=1,
            )

        result = str(excinfo.value)
        assert "Command timed out after" in result, result
        assert "stream cut off after 200 chars;" in result, result
        assert _spill_path(result).read_text(encoding="utf-8") == "a" * 200

    async def test_small_threshold_does_not_nest_two_markers(
        self, tmp_path, _isolate_config
    ):
        """阈值小到「信封把截断后的消息顶回阈值之上」也不能再截一刀（标记套标记）。

        `[exit code: …]` 首行 + 标记本身会把 Bash 的截断结果顶过 120 字符，
        今天这条路上模型会看到两个 `original length`、两个落盘文件。
        """
        from wing.agent.tool_executor import _maybe_truncate

        _isolate_config.tool_result_truncate.max_length = 120
        _isolate_config.tool_result_truncate.keep_chars = 20
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        result = await execute_shell(_python_out(360), ctx=ctx, timeout=30)

        assert len(result) > 120, "夹具自检：信封要把它顶回阈值之上"
        assert result.count("[truncated,") == 1, result
        assert _maybe_truncate(result) == result

    async def test_disabled_truncation_still_caps_and_warns_once(
        self, tmp_path, monkeypatch, wing_warnings, _isolate_config
    ):
        """截断关掉 = 不截断，但仍然兜硬上限（否则 6.5 GB 的形态原样回来）。"""
        _isolate_config.tool_result_truncate.max_length = None
        monkeypatch.setattr("wing.tools.builtin.bash._DISABLED_HARD_CAP_CHARS", 500)
        monkeypatch.setattr("wing.tools.builtin.bash._warned_hard_cap", False)
        ctx = _StubCtx(yolo=True, cwd=tmp_path)

        first = await execute_shell(_python_out(4096), ctx=ctx, timeout=30)
        second = await execute_shell(_python_out(4096), ctx=ctx, timeout=30)

        assert "original length: 4096 chars" in first
        assert _spill_path(first).read_text(encoding="utf-8") == "a" * 4096
        assert "original length: 4096 chars" in second
        warnings = [m for m in wing_warnings if "still capped at 500 chars" in m]
        assert len(warnings) == 1, warnings
