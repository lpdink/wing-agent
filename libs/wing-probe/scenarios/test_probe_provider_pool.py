"""provider 池的在途计数：``/api/system/reload`` 后旧实例仍在服务，计数不得丢失。

契约（``wing_provider_inflight`` 是唯一可观测面）：

- reload 只重建实例、不打断在途调用——旧实例进入"退场中"，在途那一笔仍算在
  它的 name 上；
- ``/metrics`` 的 ``wing_provider_inflight{provider=...}`` 因此必须把**退场实例**的
  在途数一起算进来：只看在场实例会把这个窗口里的并发报成 0（前端与容量观测
  按它算真实并发）；
- 退场实例服务完在途请求即关闭并离开集合——计数回到 0（不泄漏）。

这里用 Anthropic 协议：除了计数，还顺带钉住"退场实例的传输层在最后一笔调用
结束后真的被关掉"（否则进程里的连接池会随每次 reload 泄漏）。
"""

from __future__ import annotations

import asyncio

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import Probe, Turn

MODEL = "probe/pool-inflight"

#: 生成中的流：分片 + 片间延迟把「在途」窗口撑到秒级（hold 闸门之外的第二保险）。
TEXT = "pool-inflight-answer-with-enough-chunks-to-stay-in-flight"
CHUNK = 4
DELAY = 0.05


@pytest.mark.probe_env(models=[MODEL], provider_extra={"protocol": "anthropic"})
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_inflight_counts_calls_on_retired_instances(probe: Probe) -> None:
    """reload 落在在途流上：计数仍为 1（退场实例），收尾后回 0。

    WHEN 一轮流式生成在途时 POST /api/system/reload
    THEN ① reload 返回时该轮尚未收尾；② ``/metrics`` 的在途计数仍为 1（旧实例）；
         ③ 该轮照常成功收尾（在途调用不被打断）；④ 计数回到 0（退场实例已关闭）。
    """
    probe.register(
        MODEL,
        Turn.of(text=TEXT, chunk=CHUNK, delay=DELAY),
        Turn.of(text="after reload"),
    )
    session = await probe.session(model=MODEL)
    http = probe.driver_required.http

    with probe.provider.hold_first_content(MODEL) as reached:
        await session.send("start a long stream")
        await session.watch.expect("turn_started", within=10)
        try:
            await asyncio.wait_for(reached.wait(), timeout=15)
        except TimeoutError as exc:  # pragma: no cover - 只在网关卡死时触发
            raise AssertionError(
                "stream never reached its first content frame"
            ) from exc

        # ① 在途：刷新前的一次抓取给出基线（在场实例的计数）
        before = await scrape_metrics(http)
        assert before.value("wing_provider_inflight", provider="probe") == 1.0

        reload_result = await http.reload()
        assert reload_result["ok"] is True, reload_result
        provider_item = next(
            item for item in reload_result["results"] if item["name"] == "provider"
        )
        assert provider_item["detail"] == "rebuilt 1 provider(s)", provider_item
        # reload 必须落在在途轮内（否则下面的计数断言什么都没测到）
        assert not [
            event for event in session.watch.pending() if event.type == "turn_result"
        ], "reload 返回时该轮已结束：场景没压中在途窗口"

        # ② 退场实例的在途调用仍计入该 name：新实例此刻是 0，计数只可能来自旧实例。
        during = await scrape_metrics(http)
        assert during.value("wing_provider_inflight", provider="probe") == 1.0

    # ③ 在途轮不受影响：正常收尾，正文完整。
    result = await session.watch.expect("turn_result", within=30)
    assert result.data["subtype"] == "success", result.data
    assert result.data["result"] == TEXT, result.data
    session.watch.assert_never("error")

    # ④ 退场实例关闭、离开集合：计数回 0（不泄漏）。
    after = await scrape_metrics(http)
    assert after.value("wing_provider_inflight", provider="probe") == 0.0

    # reload 之后的新请求走新实例（会话照常可用）
    follow = await session.chat("again")
    assert follow.data["result"] == "after reload", follow.data
