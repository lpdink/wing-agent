"""配置文档的**读面**（``GET /api/settings/{get,status}``）—— 盘上那份文件说了什么。

settings 的既有场景钉的是「保存事务」、「密文只写不回显」、「分组/模板形态」；
本文件补的是**文档读取本身的形态空间**（``config/document.py`` 的稀疏视图 / 掩码 /
密文三态 / 问题定位），每一条都由一份**手写 config.yaml** 表达，断言锚在 HTTP 响应体
与磁盘字节上：

1. 文件**缺席**不是错误：指纹是 ``absent``、文档是空；随后 ``set``（base=absent）
   把文件建出来（无 ``.bak``——没有旧文件可备份），``changed`` 精确到**叶子**
   （产品口径：缺席与空容器等价，``_diff`` 因此递归下钻）；
2. ``null`` 文档（空的 YAML 文档）⇒ 空映射 ⇒ 降级启动 + 两条 ``empty_list`` 问题；
3. 顶层不是映射 ⇒ ``ConfigDocumentError`` ⇒ ``get`` 返回 ``values={}`` + 一条
   ``path=None`` 的文档级问题（不是 500）；
4. 密文三态：``set``（≥8 字符给末 4 位 hint）/ ``empty``（空串）/ 掩码把两者都写成
   ``null``，前端因此只靠 ``secrets`` 表区分；
5. 手写坏文件里的非字符串密文值（``api_key: null`` / ``api_key: 12345``）：
   三态不猜——``null`` = ``empty``，其余 = ``set``；
6. 字段级 + 跨字段问题一次列全（同一份坏文件里塞满各类错误，逐条对 path + kind），
   包括 ``providers[].models[]`` 写成字符串时的**写法建议**（``model_type`` 的 hint）——
   那是 `/api/settings/get` 与启动横幅共用的同一份问题清单。
"""

from __future__ import annotations

import hashlib

import pytest

from wing_probe import DriverHttp, Probe, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
DOC_MODEL = "probe/config-document"


def _minimal_document(probe: Probe, model: str = DOC_MODEL) -> dict:
    """世界最小的合法稀疏文档（provider 指回假 Provider；其余全用声明默认值）。"""
    return {
        "providers": [
            {
                "name": "probe",
                "base_url": probe.env.provider.base_url,
                "api_key": "probe-key",
                "models": [{"name": model}],
            }
        ],
        "agents": [{"name": "default", "model": model, "default": True, "tools": []}],
    }


def _setup_http(probe: Probe) -> DriverHttp:
    """降级启动的 env（``connect=False``）用独立的 HTTP 客户端观测。"""
    return DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)


async def _get(http: DriverHttp) -> dict:
    return await http.request("GET", "/api/settings/get")


async def _status(http: DriverHttp) -> dict:
    return await http.request("GET", "/api/settings/status")


async def _save(http: DriverHttp, base: str | None, document: dict) -> dict:
    return await http.request(
        "POST", "/api/settings/set", body={"base": base, "document": document}
    )


@pytest.mark.probe_env(models=[DOC_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_missing_config_file_reads_as_absent_then_a_save_adopts_it(
    probe: Probe,
) -> None:
    """文件缺席 ⇒ 指纹 absent / 空文档；``set`` 建出文件（无 .bak）、容器路径全报 changed。"""
    probe.register(DOC_MODEL, Turn.of(text="adopted"))
    http = probe.driver_required.http
    config_path = probe.env.config_path

    document = _minimal_document(probe)

    # ① 文件缺席：不是错误，是「空文档 + absent 指纹」。
    config_path.unlink()
    gone = await _get(http)
    assert gone["fingerprint"] == "absent", gone
    assert gone["values"] == {}, gone["values"]
    assert gone["secrets"] == {}, gone["secrets"]
    # 空文档仍然报问题（两个必填列表都没有）——读路径不因文件缺席而变成假绿。
    assert {(p["path"], p["kind"]) for p in gone["problems"]} == {
        ("agents", "missing_required"),
        ("agents", "empty_list"),
        ("providers", "missing_required"),
        ("providers", "empty_list"),
    }, gone["problems"]

    # ② 用 absent 指纹保存：文件被建出来，没有旧文件可备份。
    receipt = await _save(http, "absent", document)
    assert receipt["ok"] is True, receipt
    assert receipt["problems"] == [], receipt
    assert receipt["backup_path"] is None, receipt
    assert not config_path.with_name("config.yaml.bak").exists()
    # 旧侧缺席与空容器等价 ⇒ 变更精确到叶子（不是容器路径）。
    assert "providers[0].name" in receipt["changed"], receipt["changed"]
    assert "agents[0].model" in receipt["changed"], receipt["changed"]
    assert "providers" not in receipt["changed"], receipt["changed"]
    assert receipt["restart_required"] == [], receipt

    assert config_path.is_file()
    saved = config_path.read_bytes()
    adopted = hashlib.sha256(saved).hexdigest()
    assert receipt["fingerprint"] == adopted

    # ③ 回读：文档就是刚保存的那份（密文叶子 = null 占位 + 末 4 位 hint）。
    after = await _get(http)
    assert after["fingerprint"] == adopted
    assert after["values"]["providers"][0]["name"] == "probe"
    assert after["values"]["providers"][0]["api_key"] is None
    assert after["secrets"]["providers[0].api_key"] == {"state": "set", "hint": "-key"}
    assert after["problems"] == [], after["problems"]

    # ④ 采纳之后的配置真的能用：一轮对话跑通（剧本按 model 名路由）。
    session = await probe.session(model=DOC_MODEL)
    result = await session.chat("after adoption")
    assert result.data["subtype"] == "success", result.data


@pytest.mark.probe_env(connect=False, config_text="null\n")
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_null_document_boots_degraded_and_reports_empty_lists(
    probe: Probe,
) -> None:
    """空的 YAML 文档（``null``）⇒ 空映射 ⇒ 降级启动 + 精确的空列表问题。"""
    http = _setup_http(probe)
    try:
        assert (await http.health())["status"] == "ok"

        document = await _get(http)
        # 指纹是文件字节的 sha256（坏到读不出文档也算），文档本体是空。
        assert document["fingerprint"] == hashlib.sha256(b"null\n").hexdigest()
        assert document["values"] == {}
        assert document["setup_mode"] is True
        assert {(p["path"], p["kind"]) for p in document["problems"]} == {
            ("agents", "missing_required"),
            ("agents", "empty_list"),
            ("providers", "missing_required"),
            ("providers", "empty_list"),
        }, document["problems"]

        status = await _status(http)
        assert status["valid"] is False
        assert status["setup_mode"] is True
        assert status["fingerprint"] == document["fingerprint"]

        # 存一份合法文档 ⇒ 就地转入正常模式（配置不是"空"，是"还没写"）。
        receipt = await _save(http, status["fingerprint"], _minimal_document(probe))
        assert receipt["ok"] is True, receipt
        assert receipt["setup_mode_exited"] is True, receipt
        assert (await _status(http))["valid"] is True
    finally:
        await http.close()


@pytest.mark.probe_env(connect=False, config_text="- one\n- two\n")
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_non_mapping_document_is_a_problem_not_a_500(probe: Probe) -> None:
    """顶层不是映射 ⇒ 一条 path=None 的文档级问题（读三点全部照常应答）。"""
    http = _setup_http(probe)
    try:
        assert (await http.health())["status"] == "ok"

        document = await _get(http)
        assert document["values"] == {}
        assert document["secrets"] == {}
        assert document["fingerprint"] == hashlib.sha256(b"- one\n- two\n").hexdigest()
        assert len(document["problems"]) == 1, document["problems"]
        problem = document["problems"][0]
        assert problem["path"] is None
        assert "顶层必须是映射" in problem["message"], problem
        assert problem["hint"], problem

        # status 走同一条出口：同一句话、同样的 valid 口径。
        status = await _status(http)
        assert status["valid"] is False
        assert [p["message"] for p in status["problems"]] == [problem["message"]]
    finally:
        await http.close()


SECRET_STATES_CONFIG = """\
vendor_extension:
providers:
  - name: p-empty
    base_url: http://127.0.0.1:1/v1
    api_key: ""
    models: [{name: m-empty}]
  - name: p-set
    base_url: http://127.0.0.1:1/v1
    api_key: probe-secret-4242
    models: [{name: m-set}]
agents:
  - name: default
    model: m-set
"""


@pytest.mark.probe_env(connect=False, config_text=SECRET_STATES_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_secret_states_distinguish_empty_from_set(probe: Probe) -> None:
    """``api_key: ""`` 与真值都掩码成 null，只有 ``secrets`` 表能说出三态（含末 4 位）。"""
    http = _setup_http(probe)
    try:
        document = await _get(http)
        # 未知顶层键不算问题（前向兼容原样保留在 extra，不进 values）。
        assert document["problems"] == [], document["problems"]
        assert "vendor_extension" not in document["values"]

        assert document["values"]["providers"][0]["api_key"] is None
        assert document["values"]["providers"][1]["api_key"] is None
        assert document["secrets"] == {
            "providers[0].api_key": {"state": "empty", "hint": None},
            "providers[1].api_key": {"state": "set", "hint": "4242"},
        }, document["secrets"]
    finally:
        await http.close()


NON_STRING_SECRETS_CONFIG = """\
providers:
  - name: p-null
    base_url: http://127.0.0.1:1/v1
    api_key: null
    models: [{name: m-a}]
  - name: p-number
    base_url: http://127.0.0.1:1/v1
    api_key: 12345
    models: [{name: m-b}]
agents:
  - name: default
    model: m-a
"""


@pytest.mark.probe_env(connect=False, config_text=NON_STRING_SECRETS_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_handwritten_non_string_secret_values_are_classified_without_guessing(
    probe: Probe,
) -> None:
    """``null`` ⇒ empty、其余非字符串 ⇒ set（读面不校验，只如实分类）。"""
    http = _setup_http(probe)
    try:
        document = await _get(http)
        assert document["secrets"] == {
            "providers[0].api_key": {"state": "empty", "hint": None},
            "providers[1].api_key": {"state": "set", "hint": None},
        }, document["secrets"]
        # 手写坏值同时进问题清单（字段级），不是被读面悄悄吞掉。
        assert ("providers[1].api_key", "invalid_value") in {
            (p["path"], p["kind"]) for p in document["problems"]
        }, document["problems"]
    finally:
        await http.close()


#: 一份「塞满各类错误」的配置：字段级与跨字段问题各若干条（每条都对应一个分支）。
BROKEN_CONFIG = """\
log: 5
hooks: nope
gateway:
  auth:
    keys:
      - key: ""
tool_result_truncate:
  keep_chars: -1
providers:
  - name: "bad name!"
    base_url: http://127.0.0.1:1/v1
    image_max_bytes: 0
    models:
      - name: " leading"
      - name: ok-one
        id: " trailing"
      - name: ok-two
        id: ""
      - name: ok-three
        id: xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
      - name: ok-four
        id: "ctl\\u0001char"
      - name: dup-name
      - name: dup-name
      - name: "   "
  - name: p-no-models
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
  - name: p-bare-model
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models: [bare-string]
  - name: p-window
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models:
      - name: widest
        context_window_tokens: 1000
        keep_recent_tokens: 2000
      - name: bad-window
        context_window_tokens: big
  - name: 5
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models: [{name: shared-id, id: shared}]
  - name: 6
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
  - name: p-dup-models
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models:
      - name: same-call-name
      - name: same-call-name
      - name: shared-id
        id: shared
  - name: p-shape
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models:
      - name: 5
      - name: ok-id
        id: 5
  - name: p-first-owner
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models: [{name: owner-one, id: contested-id}]
  - name: p-second-owner
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models: [{name: owner-two, id: contested-id}]
agents:
  - name: default
    model: not-a-model
  - name: default
    model: ok-one
  - name: third
    model: 42
  - just-a-string
"""


@pytest.mark.probe_env(connect=False, config_text=BROKEN_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_problem_list_covers_field_level_and_cross_field_checks(
    probe: Probe,
) -> None:
    """一份坏配置 → 字段级 + 跨字段问题各就各位（path + kind 逐条对账）。"""
    http = _setup_http(probe)
    try:
        document = await _get(http)
        found = {(p["path"], p["kind"]) for p in document["problems"]}

        # ① 字段级（pydantic 校验器）：调用名 / id / provider 名 / 数值下界。
        assert found >= {
            ("providers[0].name", "invalid_value"),
            ("providers[0].image_max_bytes", "invalid_value"),
            ("providers[0].models[0].name", "invalid_value"),
            ("providers[0].models[1].id", "invalid_value"),
            ("providers[0].models[2].id", "invalid_value"),
            ("providers[0].models[3].id", "invalid_value"),
            ("providers[0].models[4].id", "invalid_value"),
            ("providers[0].models[7].name", "invalid_value"),
            ("providers[1].models", "missing_required"),
            ("providers[2].models[0]", "invalid_value"),
            ("agents[2].model", "invalid_value"),
            ("agents[3]", "invalid_value"),
            ("log", "invalid_value"),
            ("tool_result_truncate.keep_chars", "invalid_value"),
            ("gateway.auth.keys[0].key", "invalid_value"),
            ("providers[4].name", "invalid_value"),
            ("providers[9].models[0].id", "duplicate"),
            ("providers[7].models[0].name", "invalid_value"),
            ("providers[7].models[1].id", "invalid_value"),
        }, sorted(found)

        # ② 字符串模型声明的**写法建议**：pydantic 只说"要对象"，这里告诉用户怎么写。
        bare = [
            p for p in document["problems"] if p["path"] == "providers[2].models[0]"
        ]
        assert len(bare) == 1, bare
        # hint 是面板 footer 文案（不在「加载期 raise 逐字红线」那一类里）：
        # 只钉"它给出了对象形态的改写建议"，不冻结整句与其中的示例值。
        assert "对象形态" in bare[0]["hint"], bare[0]
        assert "name:" in bare[0]["hint"], bare[0]

        # ③ 跨字段：provider 内重复调用名、重复 provider/agent 名、压缩双阈值、未命中。
        assert ("providers[0].models[6].name", "duplicate") in found, sorted(found)
        assert ("agents[1].name", "duplicate") in found, sorted(found)
        assert (
            "providers[3].models[0].keep_recent_tokens",
            "invalid_value",
        ) in found, sorted(found)
        assert ("agents[0].model", "unknown_reference") in found, sorted(found)

        # ④ 文案契约：未命中文案带 available ids 与调用名提示（唯一实现）。
        unknown = next(
            p for p in document["problems"] if p["path"] == "agents[0].model"
        )
        assert "available ids:" in unknown["message"], unknown
        window = next(
            p
            for p in document["problems"]
            if p["path"] == "providers[3].models[0].keep_recent_tokens"
        )
        assert "must be less than context_window_tokens" in window["message"], window

        # ⑤ 掩码与三态：坏文件里 api_key 缺失 ⇒ absent（表格里给出 (not set) 的依据）。
        assert document["secrets"]["providers[0].api_key"] == {
            "state": "absent",
            "hint": None,
        }, document["secrets"]

        # ⑥ 手写坏文件经面板修好：旧侧是标量、新侧是容器（或缺席 ⇒ 与空容器等价，
        #    下行递归）的键在「标量 vs 容器」那一侧记**该节点**路径后停（不猜子路径），
        #    修好之后网关就地转入正常模式。
        receipt = await _save(http, document["fingerprint"], _minimal_document(probe))
        assert receipt["ok"] is True, receipt
        assert receipt["setup_mode_exited"] is True, receipt
        assert "log" in receipt["changed"], receipt["changed"]
        assert "hooks" in receipt["changed"], receipt["changed"]
    finally:
        await http.close()
