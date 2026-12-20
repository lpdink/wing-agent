# wing/tools/builtin/bash.py
"""Shell command execution tool.

两条不变量：

- **排空与等待并发**：``process.wait()`` 期间必须有人在读 stdout / stderr。今天
  ``wait()`` 之后再读的写法会让 >128 KiB（64 KiB 的 ``StreamReader`` 上限 + 64 KiB
  的管道缓冲）的输出死锁在 ``write(2)`` 上，工具只能死等满 timeout 再报「超时」。
- **收集有界**：边跑边收的一方自己必须封顶，否则 ``yes`` 会把它灌成 GB 级
  （``_Capture``：头尾驻留 + 超出落盘 + 落盘再封顶）。
"""

import asyncio
import codecs
import os
import shlex
import time
from pathlib import Path

from wing.agent import ToolContext
from wing.agent.tool_context import (
    measure_tool_execution,
    tool_cwd,
    tool_execution_origin,
)
from wing.common.logger import log, utf8_safe
from wing.common.process import kill_process_group
from wing.common.truncate import head_tail_marker_parts
from wing.config import get_config, get_wing_home
from wing.schema import ToolError
from wing.spill import SPILL_CAP_BYTES, SpillWriter, spill_dir
from wing.tool_registry import tool_registry
from wing.event import ASK_CANCEL_TOKEN, UNANSWERED_ANSWER
from wing.tools.internal.feedback import FEEDBACK_TIMEOUT
from wing.tools.internal.shell_safety import is_dangerous_command


#: Bash 的默认超时预算（秒）。绝大多数调用不传 timeout——默认值就是它们的真实
#: 预算：30 秒把一整档正常命令（du / grep 扫大目录 / pytest 单文件）砍在半路，
#: 而 120 秒是「模型会自己显式给预算」的分界线（更长的命令模型会自己说）。
DEFAULT_TIMEOUT_SECONDS = 120


@tool_registry.register(name="Bash", add_description=True)
async def execute_shell(
    command: str, ctx: ToolContext, timeout: int = DEFAULT_TIMEOUT_SECONDS
) -> str:
    """Execute a shell command.

    Executed commands see `WING_SESSION_ID` and, when available, the batch's
    `WING_MODEL_NAME` and `WING_WORKSPACE`.

    Args:
        command: The command to execute.
        timeout: Maximum wait time in seconds (default 120). Pass a larger
            value explicitly for builds, test suites, or large directory scans.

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
                    questions=[ask.to_wire()],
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


#: 每次从管道里取多少字节。等于 ``asyncio.streams._DEFAULT_LIMIT``：取满一次就把
#: StreamReader 的缓冲放空，协议随之恢复读，管道不会被反压卡住。
_READ_CHUNK = 65536

#: 截断被关掉（``tool_result_truncate.max_length`` 为 null / 负数）时仍然兜的**字符**上限。按字符记账（不是字节）：
#: 8 M 字符 ≈ 8 MiB 的 ASCII 原文，``text()`` 再拼一份、两条流各一份，最坏几十 MiB——关掉截断不该等于把今天的
#: 6.5 GB 请回来。
_DISABLED_HARD_CAP_CHARS = 8 * 1024 * 1024

_warned_hard_cap = False


def _capture_limits() -> tuple[int, int]:
    """(触发截断的字符阈值, 头尾各保留多少字符)，取自 ``tool_result_truncate``。"""
    cfg = get_config().tool_result_truncate
    if cfg.max_length is None or cfg.max_length < 0:
        _warn_hard_cap_once()
        return _DISABLED_HARD_CAP_CHARS, cfg.keep_chars
    return cfg.max_length, cfg.keep_chars


def _warn_hard_cap_once() -> None:
    """「截断关了但还有硬上限」每个进程只喊一次，别让每次 Bash 调用都刷屏。"""
    global _warned_hard_cap
    if _warned_hard_cap:
        return
    _warned_hard_cap = True
    log.warning(
        "tool_result_truncate is disabled; Bash output is still capped at %d chars",
        _DISABLED_HARD_CAP_CHARS,
    )


class _Capture:
    """一条输出流的有界收集器：头尾驻留 + 超出落盘 + 落盘封顶。

    ``max_chars`` 之前照收原文（「未超限」那条路径与今天逐字节等价）；越过后把已经
    收下的原文写进落盘文件，之后每个 chunk 直接进文件，内存里只留头尾各 ``keep_chars``
    个字符；落盘自身封顶在 ``SPILL_CAP_BYTES``，越过就继续排空、只计数不写盘。
    字符口径与 ``tool_result_truncate.max_length`` 一致（增量 UTF-8 解码，不是字节）。

    ``text()`` 才是模型看到的那份字符串：未超限是原文，超限是「头 + 标记 + 尾」——
    标记文案与 ``agent/tool_executor`` 的截断共用 ``wing.common.truncate`` 那一份，落盘
    （目录 / 命名 / 封顶 / 失败降级）共用 ``wing.spill`` 那一份。
    """

    def __init__(
        self,
        *,
        max_chars: int,
        keep_chars: int,
        tmp_dir: Path,
        spill_cap_bytes: int | None = None,
    ) -> None:
        self._max = max_chars
        self._keep = max(keep_chars, 0)
        self._tmp_dir = tmp_dir
        self._spill_cap = (
            SPILL_CAP_BYTES if spill_cap_bytes is None else spill_cap_bytes
        )
        self._decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        self._total = 0
        self._raw: list[str] = []  # 越过阈值之前收到的原文
        self._head = ""
        self._tail = ""
        self._spill: SpillWriter | None = None
        self._cut_short = False

    def feed(self, chunk: bytes) -> None:
        """收一段字节（流还没到 EOF）。"""
        self._accept(self._decoder.decode(chunk))

    def eof(self) -> None:
        """流到 EOF：把解码器里悬着的半截字符按 ``replace`` 吐出来。

        差了这一步就比 ``bytes.decode('utf-8', errors='replace')`` 少一个 U+FFFD。
        """
        self._accept(self._decoder.decode(b"", True))

    def cut_short(self) -> None:
        """流被掐断（reader 在 join 超时里被取消）：标记里要说清楚。

        不标的话 ``original length: N chars`` 会拿「已读到的量」冒充完整长度，落盘文件
        也不是全文——§失败可见性：宁可说「断了」，不能让模型以为拿到的是全部。
        """
        self._cut_short = True

    def close(self) -> None:
        """关掉落盘文件（幂等）。``_execute_command`` 的 ``finally`` 里总会调一次。"""
        if self._spill is not None:
            self._spill.close()

    def discard(self) -> None:
        """这次调用的结果没人要（被打断）：落盘文件一并删掉，不留孤儿。"""
        if self._spill is not None:
            self._spill.discard()

    def text(self) -> str:
        """已收下的内容：未超限 → 原文；超限 → 头 + 标记 + 尾。"""
        if self._spill is None:
            return "".join(self._raw)
        self.close()
        keep = min(self._keep, self._total // 2)
        note = self._spill.note()
        if self._cut_short:
            note = f"stream cut off after {self._total} chars; {note}"
        return head_tail_marker_parts(
            self._head[:keep],
            self._tail[-keep:] if keep else "",
            original_length=self._total,
            note=note,
        )

    def _accept(self, text: str) -> None:
        if not text:
            return
        self._total += len(text)
        if self._spill is None:
            self._raw.append(text)
            if self._total > self._max:
                self._start_spill()
            return
        self._spill.write(text)
        self._track_ends(text)

    def _start_spill(self) -> None:
        """刚越过阈值：已收下的原文倒进落盘文件，此后只留头尾。"""
        buffered = "".join(self._raw)
        self._raw.clear()
        self._spill = SpillWriter(self._tmp_dir, self._spill_cap)
        self._spill.write(buffered)
        self._head = buffered[: self._keep]
        self._tail = buffered[-self._keep :] if self._keep else ""

    def _track_ends(self, text: str) -> None:
        if len(self._head) < self._keep:
            self._head += text[: self._keep - len(self._head)]
        if self._keep:
            self._tail = (self._tail + text)[-self._keep :]


async def _pump(stream: asyncio.StreamReader | None, capture: _Capture) -> None:
    """把一条管道排空进 ``capture``，直到 EOF 或读失败。

    与 ``process.wait()`` 并发跑：子进程写满管道时不会再卡在 ``write(2)`` 上。

    **收集侧出什么事都不能停读**：reader 一死，管道又会被写满，子进程卡回 ``write(2)``
    ——「早跑完了却报 Command timed out」原样回来（触发条件从「输出 >128 KiB」换成
    「收集抛了一次」）。所以 ``feed`` 抛异常就停止收集、继续排空。
    """
    if stream is None:
        return
    collecting = True
    while True:
        try:
            chunk = await stream.read(_READ_CHUNK)
        except OSError:
            break
        if not chunk:
            break
        if not collecting:
            continue
        try:
            capture.feed(chunk)
        except Exception as error:  # noqa: BLE001 — 见上：绝不因收集失败停读
            collecting = False
            log.warning("pipe capture failed, draining without collecting: %s", error)
    if collecting:
        capture.eof()


async def _join(
    readers: list[asyncio.Task[None]], timeout: float
) -> list[asyncio.Task[None]]:
    """有界等残流。返回被取消（= 没读完）的 reader 清单：调用方据此标「流被掐断」。"""
    done, pending = await asyncio.wait(readers, timeout=timeout)
    for task in pending:
        task.cancel()
    if pending:
        await asyncio.gather(*pending, return_exceptions=True)
    for task in done:
        error = task.exception() if not task.cancelled() else None
        if error is not None:
            log.warning("pipe reader failed: %s", error)
    return list(pending)


def _sandboxed_command(command: str) -> str:
    backend = os.environ.get("WING_EVAL_TOOL_SANDBOX")
    if backend == "sandbox-exec":
        profile = os.environ.get("WING_EVAL_SANDBOX_PROFILE")
        if profile:
            return shlex.join([backend, "-f", profile, "/bin/sh", "-c", command])
    if backend == "bwrap":
        workspace = os.environ.get("WING_EVAL_WORKSPACE")
        if workspace:
            blocked = [
                item
                for item in os.environ.get("WING_EVAL_DENY_ROOTS", "").split(os.pathsep)
                if item
            ]
            prefix = [backend, "--die-with-parent", "--ro-bind", "/", "/"]
            for path in blocked:
                prefix.extend(["--tmpfs", path])
            prefix.extend(["--bind", workspace, workspace, "--chdir", workspace])
            return shlex.join([*prefix, "/bin/sh", "-c", command])
    return command


async def _execute_command(command: str, ctx: ToolContext, timeout: int) -> str:
    """Execute a shell command with interrupt hook for process cleanup."""
    cwd = tool_cwd(ctx)
    command = _sandboxed_command(command)
    origin = tool_execution_origin()
    env = {**os.environ, "WING_SESSION_ID": ctx.session_id}
    for key, value in (
        ("WING_MODEL_NAME", origin.model_name if origin else None),
        ("WING_WORKSPACE", origin.workspace if origin else None),
    ):
        if value:
            env[key] = value
        else:
            env.pop(key, None)
    # 收集边界在起进程之前就定好：配置读不出来时不该留下一个没人管的子进程。
    max_chars, keep_chars = _capture_limits()

    try:
        start_time = time.monotonic()
        process = await asyncio.create_subprocess_shell(
            command,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            cwd=str(cwd) if cwd else None,
            env=env,
            start_new_session=True,
        )

        hook_id = ctx.register_interrupt_hook(lambda: kill_process_group(process))
        # 落盘目录与 `_maybe_truncate` 同一个（`wing.spill.spill_dir`；保留期清扫见
        # `wing.background.spill_retention`）。
        tmp_dir = spill_dir(get_wing_home())
        out = _Capture(max_chars=max_chars, keep_chars=keep_chars, tmp_dir=tmp_dir)
        err = _Capture(max_chars=max_chars, keep_chars=keep_chars, tmp_dir=tmp_dir)
        # 排空从一开始就与 wait() 并发——这是「>128 KiB 输出死锁」的正解。
        readers = {
            asyncio.create_task(_pump(process.stdout, out)): out,
            asyncio.create_task(_pump(process.stderr, err)): err,
        }
        try:
            try:
                with measure_tool_execution(timeout):
                    await asyncio.wait_for(process.wait(), timeout=timeout)
            except asyncio.TimeoutError:
                kill_process_group(process)
                # 有界等残流：kill 之后剩下的那一截。等不到就标「断了」（见下）。
                for task in await _join(list(readers), 0.5):
                    readers[task].cut_short()
                elapsed = int(time.monotonic() - start_time)
                raise ToolError(
                    _format_timeout_result(out.text(), err.text(), elapsed, timeout)
                )

            for task in await _join(list(readers), 1.0):
                readers[task].cut_short()
        except asyncio.CancelledError:
            # 被打断：杀进程组（幂等——hook 通常已杀过）后透传取消，兜住「取消在 hook 之后才到达 / 重投取消」的窗口。
            # 权衡：进程已被 reap 时 `os.killpg` 会对着陈旧 pgid 打一枪（通常 ESRCH 无害）；换成 `returncode is None`
            # 短路会丢掉「组长已死、孤儿仍在」的清理形态，故保留现状——窗口是微秒级。
            kill_process_group(process)
            for task in readers:
                task.cancel()
            await asyncio.gather(*readers, return_exceptions=True)
            # 打断的结果是合成的 interrupted，落盘路径不会交给任何人 → 别留孤儿文件。
            out.discard()
            err.discard()
            raise
        finally:
            out.close()
            err.close()
            ctx.unregister_interrupt_hook(hook_id)

        rc = process.returncode if process.returncode is not None else -1
        elapsed = int(time.monotonic() - start_time)
        result = _format_result(rc, out.text(), err.text(), elapsed)
        if rc != 0:
            raise ToolError(result)
        return result

    except ToolError:
        raise
    except Exception as e:
        raise ToolError(f"[exit code: -1]\nError executing command: {e}")


def _format_result(returncode: int, stdout: str, stderr: str, elapsed: int) -> str:
    parts = []
    if stdout:
        parts.append(stdout)
    if stderr:
        parts.append(f"[stderr] {stderr}")
    result = "\n".join(parts) if parts else ""
    return (
        f"[exit code: {returncode} | {elapsed}s]\n{result}"
        if result
        else f"[exit code: {returncode} | {elapsed}s]"
    )


def _format_timeout_result(stdout: str, stderr: str, elapsed: int, limit: int) -> str:
    """超时回执：实测耗时与**本次预算**都写出来，并点名可调的 ``timeout`` 参数。

    ``elapsed`` 是实测值、``limit`` 是这次给的预算——两个数放在一起，模型才分得清
    「预算给少了」还是「命令真卡住」；只说 ``timed out after 30s`` 时模型看不出
    那是默认值砍的，下一条往往换成别的命令而不是加预算重跑。
    """
    parts = [
        f"Error: Command timed out after {elapsed}s (budget {limit}s).",
        "The process group was killed. Re-run with a larger `timeout` argument "
        "(seconds) if it needs longer, or narrow the command if it scans "
        "a large tree.",
    ]
    if stdout:
        parts.append(f"\n--- partial stdout ---\n{stdout}")
    if stderr:
        parts.append(f"\n--- partial stderr ---\n{stderr}")
    return "[exit code: -1]\n" + "\n".join(parts)
