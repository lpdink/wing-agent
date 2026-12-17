# wing/tools/internal/rg.py
"""ripgrep 调用封装 —— Glob / Grep 共用的子进程入口。

**必须异步流式**：Grep / Glob 是 ``async def`` 工具，而单进程单事件循环是全部会话
共用的。同步的 ``subprocess.run`` 会把整个网关按住（一次 Grep 期间别的会话的
token 流、Esc / interrupt、HTTP 全部停摆），``communicate()`` 式的全量捕获又会把
ripgrep 的全部输出读进内存（语料多大就吃多大）。

这里改成逐行读 + 可取消：Grep 传 ``max_lines=head_limit``，读满就停，内存与「模型
真正拿到的行数」成正比；Glob 不设行数上界（它要的就是全部命中路径，内存仍与命中数
同阶），但同样逐行读、随时可取消，不再一次性 decode / split 整份 stdout。
"""

import asyncio
import signal
from dataclasses import dataclass
from pathlib import Path

from wing.common.process import kill_process_group
from wing.schema import ToolError

#: 一次 ripgrep 调用的硬上限（秒）：从 spawn 到「进程退出 + stderr 读完」都在内。
RG_TIMEOUT = 60.0

#: stderr 只保留尾部这么多字节：错误文案只用到结尾几行，全量捕获是无界的。
STDERR_LIMIT = 64 * 1024

#: ``asyncio.StreamReader.readline()`` 的行长上限。默认 64 KiB 太紧（超长行抛 ``ValueError``）。实际输出远小于它：
#: content 模式带 ``--max-columns=200``，ripgrep 把超长的匹配行和上下文行都换成占位串，行里只剩路径 + 行号；
#: 其它模式的行是路径或计数。1 MiB 对 PATH_MAX（4 KiB）也有 250× 余量。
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
    """ripgrep 的退出码；``None`` 表示主动截断发出的 SIGKILL。"""


async def run_rg(
    args: list[str], cwd: str | Path, *, max_lines: int | None = None
) -> RgRun:
    """跑一次 ripgrep，逐行读 stdout，最多要 ``max_lines`` 行。

    到顶就杀进程（等价于 shell 里的 ``rg … | head -N``）：不再为后面用不到的
    输出把整棵树扫完。读流期间的每个 ``await`` 都是事件循环的让出点，所以其他
    会话照常跑，Esc 也能真的打断搜索。

    超时（``RG_TIMEOUT``）与取消都 SIGKILL 整个进程组；**任何**离开本函数的路径
    （超时 / 取消 / 读流或收尾期间的异常）都先收干净进程组再往外抛：留下仍在跑的
    rg 会一直占着管道，是收不回来的孤儿。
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
    if stdout is None or stderr is None:  # PIPE 已指定，读流必存在（防御性判空）
        kill_process_group(process)
        raise ToolError("ripgrep: subprocess pipes are unavailable")
    tail_task = asyncio.create_task(_read_tail(stderr, STDERR_LIMIT))

    lines: list[str] = []
    truncated = False
    killed_for_limit = False
    try:
        # 超时包住**整次交互**：读流、收尸、等 stderr 读完。只包读流的话，
        # 「关了 stdout 却不退出」的 rg 会让 wait() 永久挂住（没有超时，也没有
        # 任何用户可见的信号）。
        async with asyncio.timeout(RG_TIMEOUT):
            while raw := await stdout.readline():
                # 与文本模式读出来的行同形：行尾的 ``\r``（CRLF 文件）不进回执。
                line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
                if not line:
                    continue
                if max_lines is not None and len(lines) >= max_lines:
                    truncated = True
                    break
                lines.append(line)
            if truncated:
                killed_for_limit = process.returncode is None
                kill_process_group(process)
            code = await process.wait()
            stderr_text = await tail_task
    except TimeoutError:
        await _abort(process, tail_task)
        raise ToolError("ripgrep command timed out") from None
    except ValueError:
        # 单行超过 LINE_LIMIT：``readline()`` 清掉缓冲并抛，后面的字节已经不是
        # 完整的行了。宁可报错也不交回一份错位的输出（实际参数下到不了这里，
        # 依据见 LINE_LIMIT）。
        await _abort(process, tail_task)
        raise ToolError(f"ripgrep output line exceeded {LINE_LIMIT} bytes") from None
    except BaseException:  # 取消（CancelledError）等：收干净再透传
        await _abort(process, tail_task)
        raise
    return RgRun(
        lines=lines,
        truncated=truncated,
        stderr=stderr_text,
        returncode=None if killed_for_limit and code == -signal.SIGKILL else code,
    )


async def _abort(
    process: asyncio.subprocess.Process, tail_task: asyncio.Task[str]
) -> None:
    """统一清理路径：杀掉整个进程组、收尸、把 stderr 读取任务收干净。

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
