"""记录里的模型 id 跟随配置演化 —— resume 用**当前映射**，落盘快照随之对齐。

``SessionMetadata`` 的模型身份是三元组 ``(model_id, provider_name, model_name)``：
``model_id`` 是引用词，另外两个是写入时刻的运行期事实快照。恢复链固定、无候选集合、
不猜测——id 命中即用**当前映射**（``name`` / ``provider`` 跟随配置演化）。

钉的不变量：声明里把某个 ``id`` 的调用名改掉之后 resume，上游收到的必须是新调用名、
而 ``model_id`` 不变；``/api/session/info`` 与 ``sync_session`` 的 agent 快照同值，
盘上记录也对齐到新快照。

记录形态按真实产物构造：先跑一个真会话 → 逐出（磁盘成为唯一事实来源）→ 改
``config.yaml`` + reload → resume。
"""

from __future__ import annotations


import pytest
import yaml
from _session_helpers import evict_and_wait_inactive

from wing_probe import Probe, Turn

#: 映射演化场景：同一个 id 的调用名在配置里改名。
MAPPED_ID = "map-id"
OLD_NAME = "probe/map-v1"
NEW_NAME = "probe/map-v2"
MAPPED_SPEC = {"id": MAPPED_ID, "name": OLD_NAME}


@pytest.mark.probe_env(models=[MAPPED_SPEC])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_recorded_id_follows_the_current_mapping_on_resume(probe: Probe) -> None:
    """记录里的 id 命中 → 用**当前映射**：改名后 resume 打到新调用名，id 不变。"""
    probe.register(OLD_NAME, Turn.of(text="v1 reply"), Turn.of(text="v2 reply"))
    probe.register(NEW_NAME, Turn.of(text="renamed reply"))
    driver = probe.driver_required
    http = driver.http

    session = await probe.session(model=MAPPED_ID)
    await session.chat("alpha")
    assert probe.requests.count(OLD_NAME) == 1, probe.requests.summary()

    await evict_and_wait_inactive(probe, session.session_id)
    recorded = probe.history(session.session_id).metadata() or {}
    assert recorded.get("model_id") == MAPPED_ID, recorded
    assert recorded.get("model_name") == OLD_NAME, recorded

    # 配置演化：同一个 id 换个调用名（id 是引用词，name 只是发给上游的值）。
    config = yaml.safe_load(probe.env.config_path.read_text(encoding="utf-8"))
    models = config["providers"][0]["models"]
    target = next(
        item for item in models if isinstance(item, dict) and item["id"] == MAPPED_ID
    )
    target["name"] = NEW_NAME
    probe.env.config_path.write_text(
        yaml.safe_dump(config, sort_keys=False, allow_unicode=True), encoding="utf-8"
    )
    reload_result = await http.reload()
    assert reload_result.get("ok") is True, reload_result

    # resume：id 命中 → name / provider 跟随新映射（不是回落旧快照）。
    resumed = await probe.resume(session.session_id)
    await http.subscribe(session.session_id, driver.client_id)

    info = await http.get_session_info(session.session_id)
    assert info["model_id"] == MAPPED_ID, info
    assert info["model"] == NEW_NAME, info
    assert info["provider_name"] == "probe", info

    sync = await resumed.watch.expect("sync_session", within=5.0)
    assert sync.data["agent"]["model_id"] == MAPPED_ID, sync.data["agent"]
    assert sync.data["agent"]["model_name"] == NEW_NAME, sync.data["agent"]

    # 盘上记录对齐到新快照（id 不变、调用名跟着配置走）。
    aligned = probe.history(resumed).metadata() or {}
    assert aligned.get("model_id") == MAPPED_ID, aligned
    assert aligned.get("model_name") == NEW_NAME, aligned

    # 下一轮请求打到新调用名（旧名字的剧本不再被消费）。
    result = await resumed.chat("beta")
    assert result.data["subtype"] == "success", result.data
    assert probe.requests.count(NEW_NAME) == 1, probe.requests.summary()
    assert probe.requests.count(OLD_NAME) == 1, probe.requests.summary()
