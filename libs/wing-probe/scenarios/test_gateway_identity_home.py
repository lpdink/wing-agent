"""``GET /api/health`` 的 ``home``：网关进程自己读的那一份 ``WING_HOME``。

CLI 认网关的判据一直是 ``service == "wing-gateway"``，而默认端口 32523 被每个
profile 共用 —— 一个空 ``WING_HOME`` 的 CLI 会把隔壁 home 的网关认成自己的：
``wing ps`` 列出别人的 17 个任务、``wing status`` 报别人的 uptime、``wing stop``
对着别人的网关发 ``POST /api/shutdown``。``home`` 就是那道身份判据的凭据：网关自报
它解析后的 ``WING_HOME`` 根目录，前端拿它和自己的 ``wing_home::root()`` 比对
（``crates/wing/src/cmd/gateway_identity.rs``）。

本场景在真网关 + 假 Provider 上把这条契约钉在公开 HTTP 面上：

- ``home`` 非 null，且等于**网关子进程**的 ``$WING_HOME``（probe 给它那只临时
  目录，``env_vars()``），不是任何一边的 ``~/.wing``；
- 口径只有一份：``str(get_wing_home().parent)``（后端读 ``$WING_HOME/core``，
  父目录即根）。写成别的拼接 —— 比如 ``$HOME/.wing`` 或带 ``/core`` 的路径 ——
  两边就再也对不上，判据反而会把自家网关拦下；
- 它是绝对路径（相对的 ``home`` 会让 CLI 那段字面比较随 cwd 漂移）。
"""

from __future__ import annotations

from pathlib import Path

import pytest

from wing_probe import DriverHttp, Probe

pytestmark = [pytest.mark.asyncio]


@pytest.mark.timeout(120)
async def test_health_reports_the_gateways_own_wing_home(probe: Probe) -> None:
    http = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)

    health = await http.health()

    # 网关子进程的 WING_HOME 就是 probe 为它准备的那只临时 home。
    assert health["home"] == str(probe.env.wing_home), health

    # 不是任何一边的 `~/.wing`：真回落到默认 home 的话，两个 home 的 CLI 就比不出来了。
    assert Path(health["home"]) != Path.home() / ".wing", health

    # 根目录，不是 `.../core`：与 `get_wing_home().parent` 同一口径。
    assert not Path(health["home"]).name == "core", health
    assert Path(health["home"]).is_absolute(), health
