# wing/tools/internal/rg.py
"""ripgrep 调用封装 —— Glob / Grep 共用的子进程入口。

**必须异步流式**：Grep / Glob 是 ``async def`` 工具，而单进程单事件循环是全部会话
共用的。同步的 ``subprocess.run`` 会把整个网关按住（一次 Grep 期间别的会话的
token 流、Esc / interrupt、HTTP 全部停摆），``communicate()`` 式的全量捕获又会把
ripgrep 的全部输出读进内存（语料多大就吃多大）。这里改成逐行读 + 有界 + 可取消，
内存与「模型真正拿到的行数」成正比。
"""

import asyncio
from dataclasses import dataclass
from pathlib import Path

from wing.common.process import kill_process_group
from wing.schema import ToolError

#: ripgrep 子进程的超时（秒）——与改造前 ``subprocess.run(timeout=60)`` 等价。
RG_TIMEOUT = 60.0

#: stderr 只保留尾部这么多字节：错误文案只用到结尾几行，全量捕获是无界的。
STDERR_LIMIT = 64 * 1024

#: ``asyncio.StreamReader.readline()`` 的行长上限。默认 64 KiB 太紧——超长行会抛
#: ``ValueError``。content 模式的行被 ``--max-columns=200`` 截到 ~230 字符，其它
#: 模式的行是路径，1 MiB 有几百倍余量。
LINE_LIMIT = 1 << 20


@dataclass(frozen=True)
class RgRun:
    """一次 ripgrep 调用的**有界**结果（流式读出来的那一部分）。"""

    lines: list[str]
    truncated: bool
    """读满 ``max_lines`` 之后还探到一行——调用方据此打截断标记。"""
    stderr: str
    """只留尾部 ``STDERR_LIMIT`` 字节。"""
    returncode: int | None
    """ripgrep 的退出码；``None`` = 读满提前终止（那不是错误）。"""


async def run_rg(
    args: list[str], cwd: str | Path, *, max_lines: int | None = None
) -> RgRun:
    """跑一次 ripgrep，逐行读 stdout，最多要 ``max_lines`` 行。

    到顶就杀进程（等价于 shell 里的 ``rg … | head -N``）：不再为后面用不到的
    输出把整棵树扫完。超时与取消都 SIGKILL 整个进程组——读流期间的每个 ``await``
    都是事件循环的让出点，所以其他会话照常跑，Esc 也能真的打断搜索。
    """
    try:
        process = await asyncio.create_subprocess_exec(
            "rg",
            *args,
            cwd=str(cwd),
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            # 独立进程组：killpg 一次杀干净（rg 自己也可能起子进程）。
            start_new_session=True,
            limit=LINE_LIMIT,
        )
    except FileNotFoundError:
        raise ToolError("ripgrep (rg) not found. Please install ripgrep.") from None

    stdout, stderr = process.stdout, process.stderr
    assert stdout is not None and stderr is not None  # PIPE 已指定，读流必存在
    tail_task = asyncio.create_task(_read_tail(stderr, STDERR_LIMIT))

    lines: list[str] = []
    truncated = False
    try:
        async with asyncio.timeout(RG_TIMEOUT):
            while raw := await stdout.readline():
                line = raw.decode("utf-8", errors="replace").rstrip("\n")
                if not line:
                    continue
                if max_lines is not None and len(lines) >= max_lines:
                    truncated = True
                    break
                lines.append(line)
    except TimeoutError:
        await _abort(process, tail_task)
        raise ToolError("ripgrep command timed out") from None
    except asyncio.CancelledError:
        await _abort(process, tail_task)
        raise

    if truncated:
        kill_process_group(process)
    await process.wait()
    return RgRun(
        lines=lines,
        truncated=truncated,
        stderr=await tail_task,
        returncode=None if truncated else process.returncode,
    )


async def _abort(
    process: asyncio.subprocess.Process, tail_task: asyncio.Task[str]
) -> None:
    """超时 / 取消的中止路径：杀掉整个进程组、收尸、把 stderr 读取任务收干净。

    不收 ``tail_task`` 会留下 pending task（事件循环关闭时报 "Task was destroyed
    but it is pending"）；进程组已死，stderr 立刻 EOF，所以这里不会挂住。
    """
    kill_process_group(process)
    await process.wait()
    await asyncio.gather(tail_task, return_exceptions=True)


async def _read_tail(stream: asyncio.StreamReader, limit: int) -> str:
    """把流读到底，只保留末尾 ``limit`` 字节（不保留=无界，保留全量=今天的样子）。"""
    buffer = bytearray()
    while chunk := await stream.read(65536):
        buffer.extend(chunk)
        if len(buffer) > limit:
            del buffer[: len(buffer) - limit]
    # 截断点可能落在多字节字符中间：errors="replace" 兜住，不丢整段文案。
    return bytes(buffer).decode("utf-8", errors="replace")
