"""terminal-reap —— 网关终端（PTY 槽位）的周期回收。

槽位是**并发**预算而不是历史预算（见 ``wing.gateway.terminal.service`` 的
``MAX_TERMINALS`` / ``TERMINAL_IDLE_TTL_SECONDS``）：没人看的终端要能被还回来，
否则一个退出的 shell 会永久占掉一个名额。``TerminalService.create`` 撞上限时自己
先收一轮（常态路径零开销），这个 job 补的是**没人再建终端**那条路——闲置的终端
不等下一次 create 才被收掉。
"""

from __future__ import annotations

from wing.background.job import PeriodicJob
from wing.gateway.terminal.service import TERMINAL_IDLE_TTL_SECONDS, TerminalService

#: job 名称（宿主里的身份；重装靠它 replace）。
JOB_NAME = "terminal-reap"

#: 回收周期与首轮延迟（秒）：每 60 s 扫一遍；首轮也在启动后 60 s 而不是立刻——
#: 终端槽位是内存态，进程刚起来时没有可回收的东西，不必抢开机第一波。
TERMINAL_REAP_INTERVAL_SECONDS = 60.0


def terminal_reap_job(terminals: TerminalService) -> PeriodicJob:
    """回收「没人看」的终端（依赖：gateway 的终端服务）。

    每轮调 :meth:`TerminalService.reap`：shell 已退出的收掉，无 viewer 静默超过
    :data:`TERMINAL_IDLE_TTL_SECONDS` 的也收掉，有 viewer 的一律不碰。载荷是协程
    （``reap`` 自身就是 async），由调度器直接 await。

    ``terminals`` 是**显式入参**，不是「回调触发时再去 ``app.state`` 上找」：装配
    发生在 ``GatewayServer._enter_operational`` ⑤，早于 ``create_app``——所以实例由
    ``GatewayServer`` 建好，同一份既交这里、又交给 ``create_app``（挂上
    ``app.state.terminals`` 给路由读）。装 job 时依赖已经就绪，不存在「首轮触发
    之前 app 必须已经建好」这条隐式时序。
    """

    async def _reap() -> list[str]:
        return await terminals.reap(idle_seconds=TERMINAL_IDLE_TTL_SECONDS)

    return PeriodicJob(
        name=JOB_NAME,
        interval_seconds=TERMINAL_REAP_INTERVAL_SECONDS,
        callback=_reap,
        initial_delay_seconds=TERMINAL_REAP_INTERVAL_SECONDS,
    )
