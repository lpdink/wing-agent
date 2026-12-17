"""配置保存事务的**形态面**：稀疏文档 → 盘上字节 → 回读。

既有 settings 场景钉「值真的生效」（``extra_body`` / ``reasoning_effort`` 进下一个
请求体）、「密文只写不回显」、「旧指纹 409」。本文件补 ``config/emit.py`` +
``config/document.py`` 的**结构形态**，断言锚在**落盘字节**上：

1. ``null`` 值（``agents[].max_turns: null``）与需要引号的字符串（``"[unclosed"``：
   不加引号读不回来）——写完的文件必须能被 ``yaml.safe_load`` 原样读回；
2. schema 之外的**未知键**：父容器在 ⇒ 原样写回父容器末尾；父容器被整段删掉 ⇒
   兜底写回文件末尾（绝不丢用户的键）；空对象值（``gateway: {}``）在有未知键挂靠时
   写成块而不是 ``{}``（否则未知键无处可挂）；
3. 未知键不属于 ``changed``（它不在稀疏文档里）——保存同一份文档是幂等的；
4. 列表项的**身份重名**（两个 provider 同名）让密钥配对失去唯一解：``null`` 哨兵不猜，
   保存被拒且回执点名被**丢弃**的路径；列表变短（身份对不上）同理；等长改名则按下标
   回落**保留**原值，并把「按位置保留」这条歧义写进回执；
5. 写盘失败（``core/`` 只读）⇒ 500（协议级失败才用 HTTP 错误码）。

所有断言都走公开面：``GET /api/settings/get`` → 改文档 → ``POST /api/settings/set`` → 读磁盘。
"""

from __future__ import annotations

import hashlib
import os

import pytest
import yaml

from wing_probe import DriverHttp, DriverHttpError, Probe

SAVE_MODEL = "probe/config-save"

#: 未知键的取值：保存后必须逐字回来（前向兼容承诺）。
GATEWAY_NOTE = "keep-me-inside-gateway"
PROVIDER_NOTE = "keep-me-inside-provider"


async def _get(http: DriverHttp) -> dict:
    return await http.request("GET", "/api/settings/get")


async def _save(http: DriverHttp, base: str, document: dict) -> dict:
    return await http.request(
        "POST", "/api/settings/set", body={"base": base, "document": document}
    )


@pytest.mark.probe_env(models=[SAVE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_saved_bytes_round_trip_nulls_quotes_and_unknown_keys(
    probe: Probe,
) -> None:
    """null / 需引号的字符串 / 未知键的落盘形态（可读回、未知键原样保留）。"""
    http = probe.driver_required.http
    config_path = probe.env.config_path

    # ① 手工往盘上加两个未知键（父容器分别是顶层对象与列表项）——这就是「旧版本写下的
    #    配置」的形态，读面的 values 不会包含它们，只有落盘路径负责原样写回。
    raw = yaml.safe_load(config_path.read_text(encoding="utf-8"))
    raw["gateway"]["probe_developer_note"] = GATEWAY_NOTE
    raw["providers"][0]["vendor_hint"] = PROVIDER_NOTE
    config_path.write_text(
        yaml.safe_dump(raw, sort_keys=False, allow_unicode=True), encoding="utf-8"
    )
    hand_written = config_path.read_bytes()

    current = await _get(http)
    assert current["fingerprint"] == hashlib.sha256(hand_written).hexdigest()
    assert "probe_developer_note" not in current["values"]["gateway"]

    # ② 空对象值（没有未知键挂靠）⇒ 显式写 `{}`；`log:` 后面只有注释会读成 null。
    document = current["values"]
    document["log"] = {}
    empty_object = await _save(http, current["fingerprint"], document)
    assert empty_object["ok"] is True, empty_object
    text = config_path.read_text(encoding="utf-8")
    assert "log: {}" in text, text
    assert yaml.safe_load(text)["log"] == {}

    # ③ 改三处：null 值 / 需要引号的字符串 / 有未知键挂靠的空对象。
    document["agents"][0]["max_turns"] = None
    document["agents"][0]["system_prompt"] = "[unclosed"
    document["gateway"] = {}

    receipt = await _save(http, empty_object["fingerprint"], document)
    assert receipt["ok"] is True, receipt
    # 变更精确到叶子：改的两处 + 被 `gateway: {}` 抹掉的 gateway 叶子；未知键不在其中。
    assert {"agents[0].system_prompt", "agents[0].max_turns"} <= set(
        receipt["changed"]
    ), receipt["changed"]
    assert any(path.startswith("gateway.") for path in receipt["changed"]), receipt
    assert "gateway" not in receipt["changed"], receipt["changed"]
    assert not any("probe_developer_note" in path for path in receipt["changed"]), (
        receipt
    )
    # 未知键不在稀疏文档里，因此不算变更：再存一次同样的文档 = 幂等。
    assert receipt["warnings"] == [], receipt

    text = config_path.read_text(encoding="utf-8")
    assert "max_turns: null" in text, text
    assert 'system_prompt: "[unclosed"' in text, text
    parsed = yaml.safe_load(text)
    assert parsed["agents"][0]["max_turns"] is None
    assert parsed["agents"][0]["system_prompt"] == "[unclosed"
    # 空对象 + 有未知键挂靠 ⇒ 写成块（`gateway: {}` 会把未知键挤成顶层键）。
    assert "gateway: {}" not in text, text
    assert parsed["gateway"]["probe_developer_note"] == GATEWAY_NOTE, parsed["gateway"]
    assert parsed["providers"][0]["vendor_hint"] == PROVIDER_NOTE, parsed["providers"][
        0
    ]
    # 未知键就写在它的父容器里（不是文件末尾）——上面两条 `parsed[...]` 断言即证据，
    # 不再对 emit 的注释文案 / 分组横幅文案下赌注。

    # ④ 再存一次（同一份文档）：changed 为空、字节稳定（未知键不制造 diff 噪声）。
    again = await _save(http, receipt["fingerprint"], document)
    assert again["ok"] is True, again
    assert again["changed"] == [], again["changed"]
    assert config_path.read_bytes() == text.encode("utf-8")

    # ⑤ 把整个 gateway 段删掉：未知键的父容器不在了 ⇒ 兜底写回文件末尾，绝不丢失。
    del document["gateway"]
    dropped = await _save(http, again["fingerprint"], document)
    assert dropped["ok"] is True, dropped
    assert dropped["changed"] == [], dropped["changed"]
    text = config_path.read_text(encoding="utf-8")
    lines = text.rstrip("\n").split("\n")
    assert lines[-1] == f"probe_developer_note: {GATEWAY_NOTE}", lines[-4:]
    # 文件仍然可解析（文件末尾的未知键没有把 YAML 写坏）。
    assert yaml.safe_load(text)["probe_developer_note"] == GATEWAY_NOTE


@pytest.mark.probe_env(models=[SAVE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_unknown_key_collision_rejects_save(probe: Probe) -> None:
    http = probe.driver_required.http
    path = probe.env.config_path
    data = yaml.safe_load(path.read_bytes())
    data["future"] = "root"
    data["gateway"]["future"] = "child"
    path.write_text(yaml.safe_dump(data, sort_keys=False), encoding="utf-8")
    original = path.read_bytes()
    backup = path.with_name("config.yaml.bak")
    backup.write_bytes(b"previous backup")

    current = await _get(http)
    del current["values"]["gateway"]
    receipt = await _save(http, current["fingerprint"], current["values"])
    assert receipt["ok"] is False, receipt
    assert (
        receipt["fingerprint"]
        == (await _get(http))["fingerprint"]
        == current["fingerprint"]
    )
    assert [(p["path"], p["kind"]) for p in receipt["problems"]] == [
        (None, "invalid_value")
    ]
    assert receipt["reload"] is None
    assert receipt["changed"] == []
    assert path.read_bytes() == original
    assert backup.read_bytes() == b"previous backup"


AMBIGUOUS_IDENTITY_CONFIG = """\
providers:
  - name: dup
    base_url: http://127.0.0.1:1/v1
    api_key: first-secret
    models: [{name: m-one}]
  - name: dup
    base_url: http://127.0.0.1:1/v1
    api_key: second-secret
    models: [{name: m-two}]
  - 5
agents:
  - name: default
    model: m-one
"""


@pytest.mark.probe_env(connect=False, config_text=AMBIGUOUS_IDENTITY_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_duplicate_identity_refuses_to_guess_secrets(probe: Probe) -> None:
    """身份重名 ⇒ 密钥配对没有唯一解：不猜、保存被拒、回执点名被丢弃的路径。"""
    http = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)
    try:
        current = await _get(http)
        # 读面如实报两条重复问题（值与路径都不猜）。
        assert ("providers[1].name", "duplicate") in {
            (p["path"], p["kind"]) for p in current["problems"]
        }, current["problems"]
        assert current["secrets"]["providers[0].api_key"] == {
            "state": "set",
            "hint": "cret",
        }, current["secrets"]
        # 列表里的非映射条目（手写坏文件）：密钥配对时的身份索引直接跳过它。
        assert current["values"]["providers"][2] == 5, current["values"]["providers"]

        # 回传同一份文档（密文哨兵 null）：重名身份在 (a) 阶段就被判为**不可用**，因此连 (b) 的等长下标回落也不许走
        # （`document._resolve_list` 的 consumed/unusable 守卫）⇒ 该密钥落 (c) 丢弃，回执的措辞是「已移除」；
        # 两条 provider 同名 ⇒ 跨字段检查拒绝保存（一个字节都不写）。
        document = current["values"]
        receipt = await _save(http, current["fingerprint"], document)
        assert receipt["ok"] is False, receipt
        assert ("providers[1].name", "duplicate") in {
            (p["path"], p["kind"]) for p in receipt["problems"]
        }, receipt["problems"]
        dropped = [w for w in receipt["warnings"] if "providers[0].api_key" in w]
        assert dropped and all("已移除" in w for w in dropped), receipt
        assert not any("按位置保留" in w for w in receipt["warnings"]), receipt
        # 文件未被触碰（全有或全无）。
        assert receipt["fingerprint"] == current["fingerprint"]
    finally:
        await http.close()


@pytest.mark.probe_env(connect=False, config_text=AMBIGUOUS_IDENTITY_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_shrinking_a_secret_list_reports_the_dropped_leaf(probe: Probe) -> None:
    """列表变短且身份对不上 ⇒ 该密钥被丢弃（回执 warnings 点名），而不是静默错配。

    文案的逐字口径已由 ``test_settings_secrets.py`` 整串钉住（同一条常量）；这里只钉
    **这条路径**（长度不等 ⇒ (c)），并对文案做"不是按位置保留"的区分。
    """
    http = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)
    try:
        current = await _get(http)
        document = current["values"]
        # 只留一项，且改名为新身份（长度不等 ⇒ (c) 分支：宁可不猜）。
        document["providers"] = [
            {
                "name": "renamed",
                "base_url": probe.env.provider.base_url,
                "api_key": None,
                "models": [{"name": SAVE_MODEL}],
                # 未知键混在被丢弃的子树里：走查不认识的键时跳过，不因此漏判。
                "vendor_hint": PROVIDER_NOTE,
            }
        ]
        document["agents"] = [
            {"name": "default", "model": SAVE_MODEL, "default": True, "tools": []}
        ]

        receipt = await _save(http, current["fingerprint"], document)
        # 丢弃不是"悄悄清空"：`api_key` 是必填 ⇒ 保存被拒 + 回执点名被丢弃的路径。
        assert receipt["ok"] is False, receipt
        assert any(
            "providers[0].api_key" in w and "已移除" in w for w in receipt["warnings"]
        ), receipt
        assert not any("按位置保留" in w for w in receipt["warnings"]), receipt
        assert ("providers[0].api_key", "missing_required") in {
            (p["path"], p["kind"]) for p in receipt["problems"]
        }, receipt["problems"]
        # 文件未被触碰：旧密钥仍在盘上（用户重填后才会被替换）。
        saved = yaml.safe_load(probe.env.config_path.read_text(encoding="utf-8"))
        assert saved["providers"][0]["api_key"] == "first-secret", saved["providers"][0]
    finally:
        await http.close()


@pytest.mark.probe_env(models=[SAVE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_missing_providers_is_reported_without_writing(probe: Probe) -> None:
    http = probe.driver_required.http
    current = await _get(http)
    before = probe.env.config_path.read_bytes()
    document = dict(current["values"])
    del document["providers"]
    receipt = await _save(http, current["fingerprint"], document)
    assert receipt["ok"] is False, receipt
    assert ("providers", "missing_required") in {
        (p["path"], p["kind"]) for p in receipt["problems"]
    }, receipt["problems"]
    assert probe.env.config_path.read_bytes() == before


@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_write_failure_surfaces_as_http_500(probe: Probe) -> None:
    """写盘失败（目录只读）⇒ 协议级失败：500，而不是 200 + ok=false。

    只读窗口很短且本场景不驱动轮次，因此 ``core/``（与 ``wing.db`` 同居）不会在窗口内
    被后台任务写入——加锁的只有"这一份 config.yaml 的原子写"。
    """
    if os.geteuid() == 0:
        pytest.skip("root ignores the directory mode")

    http = probe.driver_required.http
    current = await _get(http)
    document = current["values"]
    document["agents"][0]["system_prompt"] = "cannot write this"

    core_dir = probe.env.config_path.parent
    original = core_dir.stat().st_mode
    os.chmod(core_dir, 0o500)
    try:
        with pytest.raises(DriverHttpError) as failure:
            await _save(http, current["fingerprint"], document)
        assert failure.value.status == 500, failure.value.call.render()
        assert "failed to write config.yaml" in failure.value.call.text, (
            failure.value.call.render()
        )
    finally:
        os.chmod(core_dir, original)

    # 恢复可写后同一次保存照常成功（失败没有留下半份文件）。
    receipt = await _save(http, current["fingerprint"], document)
    assert receipt["ok"] is True, receipt


@pytest.mark.probe_env(models=[SAVE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_positional_secret_warnings_name_the_reason(probe: Probe) -> None:
    """等长下标回落保留密钥时，回执说清**为什么**（缺身份 vs 身份对不上）。"""
    http = probe.driver_required.http
    current = await _get(http)
    keep = current["values"]["providers"][0]["models"]
    base_url = current["values"]["providers"][0]["base_url"]

    # ① 身份值缺席（没有 name）：按位置保留，原因子句是「该项没有 name」。
    without_name = dict(current["values"])
    without_name["providers"] = [
        {"base_url": base_url, "api_key": None, "models": keep}
    ]
    receipt = await _save(http, current["fingerprint"], without_name)
    assert receipt["ok"] is False, receipt
    assert any(
        "providers[0].api_key" in w and "该项没有 name" in w
        for w in receipt["warnings"]
    ), receipt
    assert ("providers[0].name", "missing_required") in {
        (p["path"], p["kind"]) for p in receipt["problems"]
    }, receipt["problems"]

    # ② 身份值对不上（改名）：仍按位置保留，原因子句换成「与磁盘上的项不一致」。
    renamed = dict(current["values"])
    renamed["providers"] = [
        {
            "name": "renamed-provider",
            "base_url": base_url,
            "api_key": None,
            "models": keep,
        }
    ]
    receipt = await _save(http, current["fingerprint"], renamed)
    assert receipt["ok"] is True, receipt
    assert any(
        "providers[0].api_key" in w and "与磁盘上的项不一致" in w
        for w in receipt["warnings"]
    ), receipt
    saved = yaml.safe_load(probe.env.config_path.read_text(encoding="utf-8"))
    # 按位置保留的是**原值**（真实密钥跟到了新名字下），回执已出声提醒用户核对。
    assert saved["providers"][0]["api_key"] == "probe-key", saved["providers"][0]


@pytest.mark.probe_env(models=[SAVE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_changed_paths_cover_growing_a_list(probe: Probe) -> None:
    """``changed`` 对列表**变长**按下标递归（``max(len(old), len(new))`` 的那一半）。"""
    http = probe.driver_required.http
    current = await _get(http)
    document = current["values"]
    document["providers"] = list(document["providers"]) + [
        {
            "name": "second",
            "base_url": probe.env.provider.base_url,
            "api_key": "second-key",
            "models": [{"name": "probe/config-save-second"}],
        }
    ]
    receipt = await _save(http, current["fingerprint"], document)
    assert receipt["ok"] is True, receipt
    # 新下标逐叶子报出；旧下标没有内容变化，因此不出现在 changed 里。
    assert {path for path in receipt["changed"] if path.startswith("providers[1]")} == {
        "providers[1].name",
        "providers[1].base_url",
        "providers[1].api_key",
        "providers[1].models[0].name",
    }, receipt["changed"]
    assert not any(path.startswith("providers[0]") for path in receipt["changed"]), (
        receipt["changed"]
    )
    saved = yaml.safe_load(probe.env.config_path.read_text(encoding="utf-8"))
    assert [provider["name"] for provider in saved["providers"]] == [
        "probe",
        "second",
    ], saved["providers"]
