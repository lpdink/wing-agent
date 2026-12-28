"""校验系统重载逐项结果、配置重读、会话开关及在途请求的连续性。"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest
import yaml

from wing_probe import LoggedRequest, Probe, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
RELOAD_MODEL = "probe/reload-switches"
CONFIG_MODEL = "probe/reload-config"

#: reload 响应的名字序（公开契约）。
EXPECTED_ITEMS = [
    "config.yaml",
    "prompt commands",
    "provider",
    "skills & rules",
    "log level",
]

#: 请求体里影响服务端处理的开关（前缀身份的一部分）。
FLAG_KEYS = ("enable_thinking", "preserve_thinking", "reasoning_effort")

#: provider 配置透传键（改 config.yaml 后经 reload 生效的观测点）。
CONFIG_MARKER_KEY = "probe_config_marker"
CONFIG_MARKER_VALUE = "reloaded-from-disk"


def _edit_config(probe: Probe, mutate: Callable[[dict[str, Any]], None]) -> None:
    """改盘上的 ``config.yaml``（load → mutate → dump），下一次 reload 才生效。"""
    config: dict[str, Any] = yaml.safe_load(
        probe.env.config_path.read_text(encoding="utf-8")
    )
    mutate(config)
    probe.env.config_path.write_text(
        yaml.safe_dump(config, sort_keys=False, allow_unicode=True), encoding="utf-8"
    )


def _flags(body: dict) -> dict:
    return {key: body.get(key) for key in FLAG_KEYS}


def _assert_prefix_identity(
    before: LoggedRequest, after: LoggedRequest, *, shared: int
) -> None:
    """共享前缀逐项对账：system / tools 声明 / 处理开关 / 前 ``shared`` 条消息。"""
    assert after.body["messages"][0] == before.body["messages"][0], (
        "system 段必须逐字节一致"
    )
    assert after.body["tools"] == before.body["tools"], "tools 声明必须一致"
    assert _flags(after.body) == _flags(before.body), "处理开关必须一致"
    for position in range(shared):
        left = before.context().messages[position]
        right = after.context().messages[position]
        assert (left.role, left.content) == (right.role, right.content), (
            position,
            left.summary(),
            right.summary(),
        )


def _assert_reload_items(reload_result: dict, *, rebuilt_providers: int) -> list[dict]:
    """reload 响应的逐项契约：名字序恰好五项、逐项 ok、provider 计数确定。"""
    assert reload_result["ok"] is True, reload_result
    items = reload_result["results"]
    assert [item["name"] for item in items] == EXPECTED_ITEMS, items
    assert [item["ok"] for item in items] == [True] * len(EXPECTED_ITEMS), items
    provider = items[EXPECTED_ITEMS.index("provider")]
    assert provider.get("detail") == f"rebuilt {rebuilt_providers} provider(s)", (
        provider
    )
    return items


@pytest.mark.probe_env(models=[RELOAD_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_reload_reports_every_item_and_keeps_recorded_switches(
    probe: Probe,
) -> None:
    """reload 逐项 ok；记录在案的 provider 开关重贴，下一次请求前缀不漂移。"""
    probe.register(RELOAD_MODEL, Turn.of(text="reply one"), Turn.of(text="reply two"))
    session = await probe.session(model=RELOAD_MODEL)
    http = probe.driver_required.http

    # 显式动作：记录在案的 provider 级开关。默认请求体带 enable_thinking=true
    # （provider 构造时 setdefault），所以可观测的翻转是 true → false。
    await http.update_session(
        session.session_id, thinking=False, reasoning_effort="high"
    )

    result = await session.chat("alpha")
    assert result.data["subtype"] == "success", result.data
    before = probe.request(RELOAD_MODEL, 0)
    assert _flags(before.body) == {
        "enable_thinking": False,
        "preserve_thinking": True,
        "reasoning_effort": "high",
    }, before.body

    # 内存里只有本场景这一个会话 → provider 项计数确定。
    _assert_reload_items(await http.reload(), rebuilt_providers=1)

    # 会话仍可继续对话：下一轮正常收尾。
    follow_up = await session.chat("beta")
    assert follow_up.data["subtype"] == "success", follow_up.data
    session.watch.assert_never("error")

    after = probe.request(RELOAD_MODEL, 1)
    # 记录重贴：新 provider 实例上的开关与 reload 前一致（否则退回配置默认
    # True——请求体字段翻转、前缀漂移）。
    assert _flags(after.body) == _flags(before.body), (before.body, after.body)
    # 前缀身份：system / tools / 旧消息逐项一致。
    _assert_prefix_identity(before, after, shared=len(before.context().messages))

    # live 状态与记录一致（不只是请求体凑对了）。
    info = await session.info()
    assert info["thinking"] is False, info
    assert info["reasoning_effort"] == "high", info


@pytest.mark.probe_env(models=[CONFIG_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_reload_rereads_provider_config_from_disk(probe: Probe) -> None:
    """config.yaml 的 provider 配置变更经 reload 生效（重读磁盘 + 重建 client）。"""
    probe.register(CONFIG_MODEL, Turn.of(text="reply one"), Turn.of(text="reply two"))
    session = await probe.session(model=CONFIG_MODEL)
    http = probe.driver_required.http

    await session.chat("alpha")
    before = probe.request(CONFIG_MODEL, 0)
    assert CONFIG_MARKER_KEY not in before.body, before.body

    def add_marker(config: dict[str, Any]) -> None:
        extra = config["providers"][0].setdefault("extra_body", {})
        extra[CONFIG_MARKER_KEY] = CONFIG_MARKER_VALUE

    _edit_config(probe, add_marker)
    _assert_reload_items(await http.reload(), rebuilt_providers=1)

    await session.chat("beta")
    after = probe.request(CONFIG_MODEL, 1)
    # 新 provider 按新配置构建：透传键出现（旧实例会缺它）。
    assert after.body.get(CONFIG_MARKER_KEY) == CONFIG_MARKER_VALUE, after.body
    # 前缀身份不受影响（system / tools / 旧消息）。
    _assert_prefix_identity(before, after, shared=len(before.context().messages))


#: 在途 reload 场景的慢速流（分片 4 字符 + 30ms 帧间隔 → 约 0.9s 的流）。窗口必须显著大于「reload 往返 + 调度抖动」，
#: 否则 reload 可能在流结束后才落地——测试静默失去在途语义。
INFLIGHT_MODEL = "probe/reload-inflight"
INFLIGHT_TEXT = (
    "reload-me-while-i-stream the-request-is-long-enough-to-keep-the-window-"
    "open for-a-deterministic-reload-under-ci-load"
)


@pytest.mark.probe_env(models=[INFLIGHT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_reload_during_inflight_stream_keeps_turn_alive(probe: Probe) -> None:
    """在途流式生成中触发 reload：该轮不受影响、无错误单元（#172 回归）。

    旧实现 reload 逐会话 aclose 掉旧 client——在途流被 abort、重试栈绑死
    死 client，本轮必然以 error_during_execution 收场且不可自愈。共享池 +
    退场语义下：旧实例服务完在途请求才关闭，新一轮请求用新配置的新实例。
    """
    probe.register(
        INFLIGHT_MODEL,
        Turn.of(text=INFLIGHT_TEXT, chunk=4, delay=0.03),
        Turn.of(text="after reload"),
    )
    session = await probe.session(model=INFLIGHT_MODEL)
    http = probe.driver_required.http

    # 先改盘上 config：marker 透传键只有 reload 后的新实例才带上（观测点）。
    def add_marker(config: dict[str, Any]) -> None:
        extra = config["providers"][0].setdefault("extra_body", {})
        extra[CONFIG_MARKER_KEY] = CONFIG_MARKER_VALUE

    _edit_config(probe, add_marker)

    await session.send("start a long stream")
    # 等到流确实已经开始（在途正中；首帧无延迟）。
    await session.watch.expect("text", within=15)

    _assert_reload_items(await http.reload(), rebuilt_providers=1)
    # reload 必须**落在在途轮内**：返回时该轮尚未收尾（窗口 ~0.9s，reload
    # 往返毫秒级——这里没有等待，pending 是即时快照）。不这么钉，reload 若
    # 飘到流结束后，所有后续断言在旧代码上也会通过——回归灵敏度靠它保住。
    assert not [
        event for event in session.watch.pending() if event.type == "turn_result"
    ], "reload 返回时该轮已结束：场景没压中在途窗口（调大 delay 或检查调度）"

    # ── 在途轮：照常收尾（success），落盘完整、无错误单元 ──
    turn = await session.watch.expect("turn_result", within=30)
    assert turn.data["subtype"] == "success", turn.data
    session.watch.assert_never("error")

    view = session.history
    messages = view.messages()
    assert [message["role"] for message in messages] == ["user", "assistant"], (
        view.describe()
    )
    assert messages[-1].get("content") == INFLIGHT_TEXT, view.describe()
    events = view.events()
    assert "error" not in {event["type"] for event in events}, view.describe()
    assert not [event for event in events if event.get("is_error")], view.describe()
    view.assert_chain_invariants()

    # ── 下一轮：新实例生效（marker 出现），前缀身份照常 ──
    follow_up = await session.chat("continue")
    assert follow_up.data["subtype"] == "success", follow_up.data
    after = probe.request(INFLIGHT_MODEL, 1)
    assert after.body.get(CONFIG_MARKER_KEY) == CONFIG_MARKER_VALUE, after.body
