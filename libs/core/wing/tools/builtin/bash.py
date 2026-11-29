# wing/tools/builtin/bash.py
"""Shell command execution tool."""

import asyncio
import os
import time

from wing.agent import ToolContext
from wing.agent.tool_context import measure_tool_execution
from wing.common.logger import log, utf8_safe
from wing.common.process import kill_process_group
from wing.schema import ToolError
from wing.tool_registry import tool_registry
from wing.event import ASK_CANCEL_TOKEN, UNANSWERED_ANSWER
from wing.tools.internal.feedback import FEEDBACK_TIMEOUT
from wing.tools.internal.shell_safety import is_dangerous_command


@tool_registry.register(name="Bash", add_description=True)
async def execute_shell(command: str, ctx: ToolContext, timeout: int = 30) -> str:
    """Execute a shell command.

    Executed commands see env var `WING_SESSION_ID` = this session's id.

    Args:
        command: The command to execute.
        timeout: Maximum wait time in seconds.

    Returns:
        Command output with exit code.
    """
    if not ctx.yolo:
        if is_dangerous_command(command):
            return await _handle_dangerous_command(command, ctx, timeout)

    return await _execute_command(command, ctx, timeout)


#: 危险命令确认的提问坐标与选项（label 即回写 token）。answer 的 tab 标签取
#: header，回写据此剥前缀。
_CONFIRM_QUESTION_ID = "dangerous_command"
_CONFIRM_HEADER = "Dangerous command"
_CONFIRM_CHOICES = {
    "y": "Run this command once.",
    "n": "Reject it; nothing is executed.",
    "yolo": "Run it and skip this check for the session.",
}


async def _handle_dangerous_command(
    command: str, ctx: ToolContext, timeout: int
) -> str:
    """Handle dangerous command by requesting user confirmation."""
    from wing.event import AskEvent, AskOption, AskQuestion

    question = f"⚠️ Dangerous command detected:\n```bash\n{command}\n```\nProceed?"

    while True:
        ask = AskQuestion(
            id=_CONFIRM_QUESTION_ID,
            header=_CONFIRM_HEADER,
            question=question,
            options=[
                AskOption(label=label, description=description)
                for label, description in _CONFIRM_CHOICES.items()
            ],
        )
        try:
            feedback = await ctx.ask_feedback(
                AskEvent(
                    session_id=ctx.session_id,
                    questions=[ask.model_dump(by_alias=True, exclude_none=True)],
                ),
                timeout=FEEDBACK_TIMEOUT,
            )
        except asyncio.TimeoutError:
            raise ToolError(
                "⚠️ Feedback timeout. The command was considered dangerous. "
                "Please try a different approach or ask user to respond in time."
            )

        if feedback.strip() == ASK_CANCEL_TOKEN:
            raise ToolError("❌ Command rejected by user.")

        action = _parse_feedback(feedback)
        if action is None:
            # 「未答」不是「答错」：客户端取消卡片 / 跳过本题都落到占位符上，把它们判成
            # 答错会重问同一张卡——用户再取消就成死循环，安全确认的拒绝路径打不通。
            # 未答按拒绝收场：只有明确的 y / yolo 才执行。
            if _is_unanswered(feedback):
                raise ToolError("❌ Command rejected by user.")
            question = "⚠️ Please choose one of the options."
            continue

        if action == "yolo":
            ctx.set_yolo(True)
            return await _execute_command(command, ctx, timeout)

        if action == "y":
            return await _execute_command(command, ctx, timeout)

        raise ToolError("❌ Command rejected by user.")


def _is_unanswered(feedback: str) -> bool:
    """答复里每一行都是「未答」占位——客户端取消卡片 / 跳过本题，而不是答错。"""
    answers: list[str] = []
    for line in feedback.strip().splitlines():
        line = line.strip()
        if not line:
            continue
        prefix = f"{_CONFIRM_HEADER}: "
        answers.append(line[len(prefix) :].strip() if line.startswith(prefix) else line)
    return bool(answers) and all(answer == UNANSWERED_ANSWER for answer in answers)


def _parse_feedback(feedback: str) -> str | None:
    """答复 → ``y`` / ``n`` / ``yolo``；认不出的答复返回 None。

    唯一回写契约是 `header: answer` 逐行（单问题也一行），与 Rust 面板 / ACP /
    ``wing run -r <sid> --tool-call-id <id> -p "Dangerous command: y"`` 的示例一致；裸 token
    不是最新协议，直接判无效（调用方重问）。
    """
    lines = [line for line in feedback.strip().splitlines() if line.strip()]
    if not lines:
        return None
    answer = lines[-1].strip()
    prefix = f"{_CONFIRM_HEADER}: "
    if not answer.startswith(prefix):
        log.info("_parse_feedback('%s') -> None", utf8_safe(feedback))
        return None
    value = answer[len(prefix) :].strip().lower()
    if value in _CONFIRM_CHOICES:
        log.info("_parse_feedback('%s') -> '%s'", utf8_safe(feedback), value)
        return value
    log.info("_parse_feedback('%s') -> None", utf8_safe(feedback))
    return None


async def _drain_pipes(
    process: asyncio.subprocess.Process, timeout: float = 1.0
) -> tuple[bytes, bytes]:
    """Drain stdout/stderr pipes after process exit, with bounded total wait."""
    stdout_chunks: list[bytes] = []
    stderr_chunks: list[bytes] = []

    async def _read_stream(
        stream: asyncio.StreamReader | None, chunks: list[bytes]
    ) -> None:
        if stream is None:
            return
        while not stream.at_eof():
            try:
                chunk = await stream.read(65536)
                if not chunk:
                    break
                chunks.append(chunk)
            except OSError:
                break

    try:
        await asyncio.wait_for(
            asyncio.gather(
                _read_stream(process.stdout, stdout_chunks),
                _read_stream(process.stderr, stderr_chunks),
            ),
            timeout=timeout,
        )
    except asyncio.TimeoutError:
        pass
    return b"".join(stdout_chunks), b"".join(stderr_chunks)


async def _execute_command(command: str, ctx: ToolContext, timeout: int) -> str:
    """Execute a shell command with interrupt hook for process cleanup."""
    cwd = ctx.cwd

    try:
        start_time = time.monotonic()
        process = await asyncio.create_subprocess_shell(
            command,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            cwd=str(cwd) if cwd else None,
            # Explicit override (never rely on inheritance — the gateway process
            # env may carry a stale value): every executed shell learns the id
            # of the session that owns this tool call.
            env={**os.environ, "WING_SESSION_ID": ctx.session_id},
            start_new_session=True,
        )

        hook_id = ctx.register_interrupt_hook(lambda: kill_process_group(process))
        try:
            try:
                with measure_tool_execution(timeout):
                    await asyncio.wait_for(process.wait(), timeout=timeout)
            except asyncio.TimeoutError:
                stdout, stderr = await _drain_pipes(process, timeout=0.5)
                kill_process_group(process)
                post_out, post_err = await _drain_pipes(process, timeout=0.3)
                stdout += post_out
                stderr += post_err
                elapsed = int(time.monotonic() - start_time)
                raise ToolError(_format_timeout_result(stdout, stderr, elapsed))

            stdout, stderr = await _drain_pipes(process, timeout=1.0)
        except asyncio.CancelledError:
            # 被打断：杀进程组（幂等——hook 通常已杀过）后透传取消。兜住
            # 「取消在 hook 之后才到达 / 重投取消」的窗口，绝不留迟到副作用。
            # 权衡：进程已被 reap 时 `process.pid` 仍在，`os.killpg` 会对着
            # 陈旧 pgid 打一枪（通常 ESRCH 无害）；换成 `returncode is None`
            # 短路会丢掉「组长已死、孤儿仍在」的清理形态，故保留现状——窗口
            # 是 reap → killpg 的微秒级，hook 重放让每次打断最多试 3 次。
            kill_process_group(process)
            raise
        finally:
            ctx.unregister_interrupt_hook(hook_id)

        rc = process.returncode if process.returncode is not None else -1
        elapsed = int(time.monotonic() - start_time)
        result = _format_result(rc, stdout, stderr, elapsed)
        if rc != 0:
            raise ToolError(result)
        return result

    except ToolError:
        raise
    except Exception as e:
        raise ToolError(f"[exit code: -1]\nError executing command: {e}")


def _format_result(returncode: int, stdout: bytes, stderr: bytes, elapsed: int) -> str:
    stdout_str = stdout.decode("utf-8", errors="replace") if stdout else ""
    stderr_str = stderr.decode("utf-8", errors="replace") if stderr else ""
    parts = []
    if stdout_str:
        parts.append(stdout_str)
    if stderr_str:
        parts.append(f"[stderr] {stderr_str}")
    result = "\n".join(parts) if parts else ""
    return (
        f"[exit code: {returncode} | {elapsed}s]\n{result}"
        if result
        else f"[exit code: {returncode} | {elapsed}s]"
    )


def _format_timeout_result(stdout: bytes, stderr: bytes, elapsed: int) -> str:
    stdout_str = stdout.decode("utf-8", errors="replace") if stdout else ""
    stderr_str = stderr.decode("utf-8", errors="replace") if stderr else ""
    parts = [f"Error: Command timed out after {elapsed}s"]
    if stdout_str:
        parts.append(f"\n--- partial stdout ---\n{stdout_str}")
    if stderr_str:
        parts.append(f"\n--- partial stderr ---\n{stderr_str}")
    return "[exit code: -1]\n" + "\n".join(parts)
