# wing-probe：确定性集成测试

> 本页是**使用说明**：怎么跑、怎么加场景、断言能用什么、哪些红线被守。

`libs/wing-probe/` 是一个**不调真实模型、不碰用户 `~/.wing`** 的整机测试台：每个场景自举一个临时 `WING_HOME` + 一个真网关子进程 + 一个进程内假 Provider（按 model 名消费剧本），断言锚定在四个面上——**事件时间线**（WS 实时帧）、**LLM 请求上下文**（假 Provider 留档的请求体）、**落盘 history**（`history.jsonl` 独立解析）、**workspace 文件**。

为什么要有它：上下文红线（compact / rewind / fork 的链语义、tool 配对、瞬态不落盘）属于"改坏了不一定报错、报错了也看不出"的那一类；既有测试要么是 loopback 单测（`libs/core/tests/`），要么依赖真实模型与网络（跑一次要真 API key，无法进 CI——曾经的 `e2e/` 装置已退役，stdio 输出契约由 `crates/wing/src/stdio/` 的序列化单测守）。probe 提供可重复、可断言、离线跑的整机证据。

硬约束（两条，`wing_probe/guard.py` 的 AST 门禁 + `tests/test_guard.py` / `tests/test_no_wing_imports.py` 每次运行强制）：

- **probe 不得 `import wing`**——它是"外部实现"，只通过 HTTP / WS 公开协议观测产品；
- **场景不得直接写本进程的环境或工作目录**（`os.environ` 的赋值 / 删除 / 写方法、`os.putenv`、`os.chdir`）——场景按文件并行，进程级全局状态一改就串到邻居；网关子进程的环境经 `env=` 显式传，临时改环境用 pytest 的 `monkeypatch`（自动回滚，不在门禁判据内）。

## 怎么跑

| 命令 | 做什么 |
|------|--------|
| `make test-probe` | 全部：基础设施自测 + 场景（= `uv run pytest libs/wing-probe/ --timeout=120 --dist loadfile -n 1.5×核数`） |
| `make test-probe PROBE_WORKERS=1` | 串行跑（与 `-n 1` 不同：不经过 xdist，输出与失败语义都是原样的） |
| `make test-probe-cov` | 同一套场景 + **集成覆盖率采集**（`wing` 网关与 `wing_sdk` 客户端和工具宿主）→ `coverage-probe.json`。与基线做 A/B 的对比链路见 `docs/dev/coverage.md` |
| `uv run pytest libs/wing-probe/tests/` | 只跑基础设施自测（绝大多数不起网关，秒级；就绪握手的反例要真网关，见 `test_env_readiness.py`） |
| `uv run pytest libs/wing-probe/scenarios/test_rewind.py::test_rewind_skips_event_ancestors -v --timeout=120` | 单个场景 |
| `make test` | 三组（python / probe / rust）**并行**跑完，末尾统一给结论（失败详情在结论之前）——见 `scripts/collect_output.sh` |
| CI | `probe-check` job（与 `python-check` / `rust-check` 并列）跑 `make test-probe`；集成覆盖率的 A/B 报告在独立的 `probe-coverage` workflow（不改门禁） |

前提：仓库根跑过 `uv sync`（产出 `.venv/bin/wing-gateway`），并安装 `ripgrep` 供 Grep 和 Glob 场景使用。全程离线、无外部 API key、不读写 `~/.wing`。

环境变量：

| 变量 | 默认 | 作用 |
|------|------|------|
| `PROBE_WORKERS` | `1.5×核数` | 场景并行度（`make test-probe` 的 `-n`，派发方式固定为 `--dist loadfile`）。取法见下面「为什么敢并行」：曲线在 1.5× 核数附近拐平，再往上只加 CPU 不加墙钟。要更大/更小用 `PROBE_WORKERS=<n>` 显式给（每 worker 约 0.1~0.2GB）。`WING_TEST_SERIAL=1` 同样归串行 |
| `WING_GATEWAY_BIN` | 空 | 显式指定网关可执行文件（覆盖解析顺序）；指向不存在的文件直接报错，不静默回落 |
| `PROBE_DUMP` | `on-fail` | 现场转储策略：`on-fail` / `always` / `never`（非法值报错） |

**为什么敢并行**：场景之间零共享——各自的 tmp `WING_HOME`、各自的网关子进程、各自的假 Provider、各自 OS 分配的端口；并行不改变隔离语义，共享环境才会。（同窗口、本机 12 核、3 轮中位数；窗口内有其它 agent 在跑，绝对值只可同窗口比。）

**① 派发方式：`--dist loadfile`（按文件），不是 xdist 默认的 `load`（按单条用例）。** 这一组是 **straggler 决定的**：worker 之间不偷活，队列在约 9s 就发空，剩下的墙钟等于「最慢那个 worker 手里的用例堆」。`load` 的逐条派发会让同一个 worker 攒到整族慢用例——安静窗口实测：最慢 worker 26 例共 21.1s，其中 `test_wake_restart` 6.3s + `test_wake_timer` 3.8s（两个重尾用例落在同一个 worker），而三个 worker 在 8.4s 就没活了；按文件派发把慢族的累积上限压到「一个文件」（1~3 例），最慢 worker 落到 18.2s。同窗口交错 3 轮中位数：`load` `-n 12 / 20` = 22.8 / 20.2s → `loadfile` 19.2 / 17.3s（`loadscope` 在 `-n 12` 是 18.2s，与 `loadfile` 同侧 ⇒ 起作用的确实是「文件/模块」这一级粒度）。

**机制不是「用例跑得更快」**，三条实测把它排除掉：两种派发下 worker 的忙碌总时间相同（159.5s vs 163.0s）、用例之间的空闲≈0（0.02~0.07s/worker，所以不是逐条派发的往返延迟）、首个用例都在 0.2~0.5s 开跑（所以不是收集阶段），而墙钟在两个模式下都 ≈ 最慢 worker 的忙碌时间 + 0.5s。

**② worker 数 = 1.5×核数。** 快停机之后每例只剩一次网关启动（~0.22s：新解释器把导入图跑一遍，CPU 密集），曲线在 1.5× 附近拐平——同窗口 3 轮中位数：`-n 12/14/16/18/20/24` → **19.2 / 18.3 / 17.7 / 17.4 / 17.3 / 18.0s**，CPU（user+sys）**104 / 114 / 121 / 127 / 129 / 136s**。`-n 18`（1.5×）与 `-n 20` 的墙钟差 0.04s（在噪声内）而 CPU 差 2s，2× 反而回退 0.7s，所以取 1.5×。默认最多 32 个 worker。每个 worker 连同真网关约用 0.1～0.2 GB，64 核机器若按 1.5× 启动 96 个 worker，内存常驻可达约 16 GB。

**③ 跨文件状态**：`loadfile` 会让同一个 worker **连续**跑多个文件，所以「用例之间零共享」必须真的成立（而不是靠"每条用例都可能落到不同 worker"）。约束是本包的设计本身：每个用例自带 tmp `WING_HOME` + 网关子进程 + 假 Provider，没有任何用例直接改 `os.environ` / `cwd`（临时环境走 `monkeypatch` 自动还原）——这条现在是**门禁**（见上文硬约束第二条），不是自觉。实测两遍：串行 589 例（**一个进程**跑完全部文件）全绿；**逆序文件顺序**（改变所有"前一个文件"的配对）全绿。

**编队内为什么不收**：`make test` 里另外两组按共享档收到约 1/3 核数，probe 保持 1.5× 核数——
它等的是网关子进程而不是算力，少给 worker 只会更慢。12 核上的合计与取舍见
[test-speed.md](test-speed.md) §1。并行下 fixture 跑在 worker 进程里，artifacts 台账（转储路径 / 逃生舱理由）经 `pytest_sessionfinish` / `pytest_testnodedown` 汇回 controller，终端汇总与串行时一致。

**就绪握手：`/api/health` 的 200 不等于「这个网关是我们的」。** `reserve_port()` 是 `bind(0)` 后立刻释放（关闭 socket 后存在竞态），从预留到子进程真正 bind 之间有窗口——子进程要跑完解释器启动 + `import wing`，过载的 CI 上以秒计。窗口里**另一个 probe env** 拿到同一个端口，那个端口上就听着别人的网关：`/api/health` 无鉴权、照常 200（`wait_for_health` 只在每次 GET **前**看进程死活，半途时刻会漏），我们的子进程反而在 `GatewayServer.start()` 的端口占用检查上 `sys.exit(1)` 退了。判错的代价不是红而是**假绿**：整套场景对着别人的 `WING_HOME` 跑断言（还会顺手改掉邻居的 `config.yaml`）。2026-11-10 的 CI 就是这么挂的——`test_settings_restart_required.py` 挂在 `assert process.poll() is None`（`assert 1 is None`），而它前面所有 settings 断言全过（打的是邻居的网关）。

所以 200 之后还有两道：先看一眼子进程（此刻已退出 ⇒ 应答者不是我们），再**核对身份**——`GET /api/settings/get` 的两个 env 唯一事实：`config_path`（应答者读的那份 `config.yaml` 的绝对路径）与 `fingerprint`（那份文件的 sha256，本 env 刚写下它）。**两个都要对**：只看指纹不够——`config_text` 逐字落盘、端口由 `-p` 覆盖，两个 env 用同一份原文时字节相同、指纹也相同。不符即 `GatewayPortCollision`（可重试：换端口重来，上限仍是 `gateway_attempts`）。

两个方向都不许误判。**"核对不了"退化为只看进程死活**（不制造假红）：不带 key 时被 401/403（auth 打开但场景只写了 tool_runtime key），或子进程读的那份文件根本不存在（场景把 `WING_HOME` 重定向走了）。**"不是我们的网关"要的是肯定证据**：带着 admin key 仍被拒才算；`settings/get` 干脆打不通时，只有子进程已退才判端口被抢，否则按"网关不再应答"报（不去赖端口）。代价是每次 env 启动多一个 `settings/get`（毫秒级；单请求超时 `HEALTH_REQUEST_TIMEOUT`）。判据与反例钉在 `tests/test_env_readiness.py`（邻居的网关绝不被报成"就绪"、同一份 `config_text` 的两个 env 也不行、干净环境下核对真的跑了、auth 下用的是场景自己的 admin key）。

**为什么台账钩子住 `libs/wing-probe/conftest.py`，而不在 `scenarios/` 里**：pytest 的 conftest 加载只从某个路径**向上**走（`Config._importconftest`：`for parent in reversed((directory, *directory.parents))`），而从不下潜；**xdist 的 controller 不做收集**，只为 `args` 调这个函数。于是 `pytest libs/wing-probe/`（`make test-probe` 的原样调用）时 controller 只加载 args 那一层的 conftest——把台账的合并/汇总钩子放进嵌套的 `scenarios/conftest.py`，串行照常工作、一开 `-n` 就成死代码：失败现场的转储路径与逃生舱理由整体消失（CI 的 `probe-check` 没有 artifacts 上传步骤，终端汇总就是这些路径的聚汇点），而测试仍然全绿。`tests/test_conftest_layout.py` 用 AST 门禁守这条位置约定（改名的同义本地函数不算数）。

网关二进制解析顺序（`wing_probe.env.resolve_gateway_bin`）：`$WING_GATEWAY_BIN` → 与 `sys.executable` 同目录 → 仓库 `.venv/bin/wing-gateway` → `PATH`。

失败（含 teardown 不变量失败）时自动转储到 `<tmp>/probe/artifacts/`：`timeline.jsonl`（全事件）/ `frames.jsonl`（原始帧，含 `_chunk` 重组前的样子）/ `http.jsonl` / `requests.json`（LLM 请求留档）/ `sessions/*`（各会话的 `history.jsonl` + `metadata.json` 拷贝）/ `gateway.log` / `dump.txt`（逃生舱理由等）。失败报告的末行与终端汇总都打印该路径；本地排查"绿场景长什么样"用 `PROBE_DUMP=always`。

## 目录

```
libs/wing-probe/
├── wing_probe/            # 基础设施（不得 import wing）
│   ├── env.py             # ProbeEnv：临时 WING_HOME + 端口 + 网关子进程生命周期
│   ├── probe.py           # Probe 门面：会话工厂 / 视图 / 现场转储 / 逃生舱
│   ├── driver/            # http（动作封装 + 留档）· ws（订阅 + 信封重组）· session（会话句柄）
│   ├── provider/          # script（剧本模型）· server（假 Provider + 发射时刻账本）· sse（编码）· request_log · context（ContextView）
│   ├── watch/             # timeline（事件缓存 + 游标）· expect（五原语）· report（失败报告）
│   ├── history/           # view（history.jsonl 解析 + 事实视图）· invariants（四条不变量 + 红线过渡断言）
│   ├── toolhost.py        # 最小 tool host（远程工具探针侧实现；只走公开 HTTP / WS 协议）
│   ├── metrics_text.py    # Prometheus text 0.0.4 独立解析器（反验网关渲染器；自测在 tests/test_metrics_text.py）
│   ├── files.py           # workspace 文件断言
│   └── guard.py           # 两条门禁（AST）：import 门禁 + 场景隔离门禁
├── conftest.py            # 唯一的公共 fixture 定义处（在 args 那一层，不是 scenarios/ 里）
├── tests/                 # 基础设施自测（不起网关；含 conftest 位置门禁；跨文件辅助在 _fake_provider.py）
└── scenarios/             # 整机场景（可用 wing_probe 和 wing_sdk，禁止 import wing）
```

### 主要集成场景

场景文件按主题组织。`test_probe_<主题>_*` 用于同一主题下覆盖多个独立观测面的场景组。

| 测试文件 | 观测面 |
|---|---|
| `test_probe_tools_*.py`、`test_sdk_*.py` | 工具执行、宿主注册与连接生命周期、请求参数、回执和工作区副作用 |
| `test_probe_provider_*.py`、`test_probe_media_*.py` | Anthropic / OpenAI 请求与响应、流中失败与重试、媒体预处理和投影 |
| `test_probe_config_*.py` | 设置文档的读写、校验与热重载，以及命令和 hook 的实际生效 |
| `test_probe_session_*.py`、`test_session_eviction.py` | 会话水合、归档、逐出和异常存储状态 |
| `test_probe_context_*.py`、`test_pending_compact_threshold.py` | 技能与规则、压缩与缓存归因、会话链不变量 |
| `test_probe_wake_*.py`、`test_wake_restart.py` | 触发器排期、重启补偿、取消和失败投递 |
| `test_terminal_gateway.py`、`test_workspace_files.py`、`test_usage_metrics.py` | 终端接管、文件浏览和计量的 HTTP / WebSocket 契约 |

### 设置面场景（`scenarios/test_settings_*.py`，10 个文件 / 17 个用例）

Setting API / setup mode 的整机证据（都在真网关上跑，断言锚定 HTTP 响应体、假 Provider 留档的请求体、
磁盘字节、会话事件四个面）：

| 文件 | 钉住什么 |
|------|----------|
| `test_settings_schema.py` | schema 的 wire 形状：抽查 29 条关键路径（`kind` / `apply` / `secret` / `min_items` / `variants` / `summary_fields` 是数组不是 null）+ 三条全局不变量（根 `key == path == "config"`、`value_hint is None`、`config_path` 绝对路径） |
| `test_settings_apply.py` | **"生效"的硬证据**：改 `extra_body`（单键 map）与 `reasoning_effort` → 下一个请求体真的带上它们；回执 `reload.results` 的六项名字序 |
| `test_settings_invalid.py` | 非法值 → **HTTP 200 + `ok=false`** + 精确 path/kind；文件字节未变；既有会话照常跑完一轮 |
| `test_settings_secrets.py` | get 不回显真值（响应体里搜不到）+ hint 是末 4 位；set 的 `null` **保留**磁盘现值、字符串覆盖生效、嵌套密文（`gateway.auth.keys[0].key`）同样进表 |
| `test_settings_setup_mode.py` | 钱场景：坏配置 → 降级启动 → 503 `setup_mode` → `set` 修好 → `setup_mode_exited=true` → 会话跑通；另两个用例覆盖顶层数字键与 YAML 语法错（`.bak` 逐字留坏文件） |
| `test_settings_list_editing.py` | 新增 provider + 新 model id → `/api/models` 立刻出现且能驱动一轮；删空 `agents` → 精确 `empty_list`、文件未变、恢复后可保存 |
| `test_settings_restart_required.py` | 改 `gateway.port` → 回执点名 + **旧端口照常、新端口无人监听**（不做假热更） |
| `test_settings_groups.py` | 分组顺序、标题、成员覆盖、`section` 同源、`section_doc` 仅在组首项、嵌套节点无 `section`，保存后保持键集和分隔行 |
| `test_settings_file_shape.py` | 保存文件列出所有声明根键，注释不含声明文案且只含规定形态，默认值与 schema 一致，取消注释后仍为合法 YAML |
| `test_settings_backup.py` | 旧指纹 → 409 `conflict` + 文件未被覆盖，重取指纹后幂等保存 `changed == []`。连续保存的 `.bak` 逐字等于每次保存前的文件，单键 `extra_body` 跨无关保存原样保留 |

## 新增一个场景

**场景 = 代码，不写配置文件**：剧本（假 Provider 每一轮吐什么）写在测试函数里；模型名按场景私有（`probe/<主题>-<角度>`），因为剧本按 model 名路由、场景之间零共享。

最小模板（`scenarios/test_<主题>.py`，下面这段是实跑验证过的）：

```python
from __future__ import annotations

import pytest

from wing_probe import Probe, ToolCall, Turn


@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_bash_write_then_history(probe: Probe) -> None:
    """一句话覆盖点（spec 场景名）。"""
    probe.register(                      # ① 先注册剧本：按序消费，多一次请求就 5xx
        "probe/doc-example",
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf ok > out.txt"})]),
        Turn.of(text="written"),
    )
    session = await probe.session(model="probe/doc-example", yolo=True)  # ② 建会话（yolo = Bash 免确认）

    result = await session.chat("please write out.txt")   # ③ send + 等本轮 turn_result（error 立即失败）
    assert result.data["subtype"] == "success", result.data

    session.watch.assert_ordered(                          # ④ 事件（since=0 从时间线起点扫）
        ["tool_call", "tool_call_result", "turn_result"], since=0
    )
    session.watch.assert_never("error")

    probe.files.assert_content("out.txt", equals="ok")     # ⑤ 文件效果

    follow_up = probe.context("probe/doc-example", index=1)  # ⑥ 第 2 次请求的上下文
    follow_up.assert_tool_pairing()

    history = probe.history(session)                       # ⑦ 落盘（history.jsonl 独立解析）
    assert [message["role"] for message in history.messages()] == [
        "user", "assistant", "tool", "assistant",
    ]
    history.assert_chain_invariants()
    history.assert_no_transient_records()
```

四条要点：

1. 用 `probe.register(model, Turn...)` 按顺序注册剧本。`Turn.of(...)` 支持 `text`、`thinking`、`tool_calls`、`usage`、`finish`、`chunk`、`delay`、`first_delay`、`truncated`，以及 Anthropic 协议侧的 `thinking_signature` / `redacted_thinking` / `usage_in_delta`，还有两个相位/噪声旋钮：`header_delay`（**响应头之前**的等待，唯一能触发 `timeout_first_chunk` 的相位）与 `noise` + `noise_after`（原样 SSE 噪声块，插在首帧或首个内容帧之后）。也可用 `Script(...)` 编排多轮。`chunk` 控制正文和推理分片，`ToolCall(..., cut=...)` 控制参数切断，`delay` 控制逐帧节奏，`first_delay` 单独控制前导帧后的第一次等待。等待类旋钮在客户端断开后立刻返回，不会把 teardown 拖到睡满。观察首个正文帧前的状态时，在发请求前进入 `with probe.provider.hold_first_content(model) as reached`。同模型只允许一个待领取的闸门，下一条带正文的流式请求领取它。空正文、纯工具流和非流式请求照常完成。收到 `reached.wait()` 后观察 HTTP 状态或 WS 快照。退出 `with` 时放行，观察截止应早于 Provider 30 秒兜底。兜底会记录模型和请求号并截断流。
2. 剧本**按序消费**，请求次数超出即返回 5xx（`ScriptExhaustedError` 附可读报告）——"不该发生的额外调用"会立刻变红，这是特性不是噪音；
3. 失败报告与场景断言并列：teardown 的内置不变量对**场景创建／挂载的全部会话**（含 fork 出来的子会话）自动运行，失败抛 `ProbeInvariantError`，报告标注 `built-in invariants` + session id + 不变量名；
4. `record_shape` 检查的是**实现写出的记录**（原始形态：null 不写、assistant 不存 `content_blocks` 的派生物、非 assistant 不存块数组）。它读的是全量原始记录，不只活跃链——这是它与 `assert_chain_invariants` 的使用差别。

模型名建议加注释锚定用途；`session.watch` 的游标随 `chat()` 推进会消耗已消费事件——需要回看整轮顺序时用 `since=0` 或 `since=<进入本轮前的 cursor>`。

**环境旋钮**：需要非标准网关配置的场景（例如把逐出 TTL 压到秒级、把上下文窗口调小、加载 hook），用 `@pytest.mark.probe_env(...)` 给 `ProbeEnv` 传启动参数（kwargs 原样透传给 `Probe.start`；缺省不打标记＝标准 probe 配置）：

```python
FAST_EVICTION = {"eviction": {"idle_ttl_seconds": 1.0, "sweep_interval_seconds": 0.5}}

@pytest.mark.probe_env(sessions=FAST_EVICTION)   # → config.yaml 的 sessions: 段

# 其它常用旋钮（kwargs 原名透传 ProbeEnv；None = 不写该段，保持标准配置）：
@pytest.mark.probe_env(models=[{"name": "probe/vlm", "capabilities": {"vision": True}}])
#   → providers[0].models：provider 静态模型声明（str 或对象；能力 / 展示 / 窗口元信息）。
#   注意：它**不改 agent 默认模型**，场景仍须显式 probe.session(model=…) 选剧本——
#   `model=` 的值是 **model_id**（引用词），必须落在 `models` 声明里（未显式给
#   `models` 时基建默认声明模板模型；显式给时模板模型会被补进声明）。

@pytest.mark.probe_env(context_window_tokens=1000, keep_recent_tokens=400)
#   → providers[0].models[]（模型声明是这两个值的唯一来源）：压缩双阈值——
#   early trigger = 窗口 − 保留区、apply = 窗口。旋钮必须是一对合法值（窗口 >
#   保留区，否则探针直接报错——单侧偏离会生成网关拒绝的声明）；偏离产品默认
#   值时写进每条**未自行声明窗口**的模型（场景要按模型给不同阈值时直接在
#   models 里写）；保持默认值时不动声明形态。自动压缩场景把它压到千级，让
#   early / apply 在几轮内确定性触发。

@pytest.mark.probe_env(images={"max_images": 3, "count_quantum": 2})
#   → 顶层 images: 段：读图保留预算/高水位（压小阈值即得确定性的驱逐断言）。

@pytest.mark.probe_env(provider_extra={"image_delivery": "inline"})
#   → 合进 providers[0]：provider 级透传旋钮（如覆盖图片投递形态 inline/followup）。
#   原样透传、不设白名单：键名以产品配置声明为准，先用 grep 确认声明存在——
#   配置层是 extra="ignore"，未声明的键会被静默忽略（不报错、也不生效）。
#   连接池上限默认已是 2000（docs/dev/capacity.md §3.1），一般无需再设；要压回
#   httpx 的 100 做背压实验才用它（{"max_connections": None}）。Probe.start(provider_extra=...) 同一旋钮。

# hooks: 透传 config.yaml 的 hooks: glob；相对路径按**网关进程 cwd**（env.root）解析。
# 惯例：场景在 reload 前把 hook 文件写进 <root>/hooks/，再 POST /api/system/reload
@pytest.mark.probe_env(hooks=["hooks/*.py"])

# auth + api_key: 打开网关鉴权（gateway.auth 段原文，缺省 {"enabled": False}）。
# `auth` 进 ProbeEnv（配置），`api_key` 进 Probe.start → Driver（HTTP 与 WS 都带
# Authorization: Bearer）。auth 打开时 `Probe.shutdown()` 也用 keys 里第一把非
# tool_runtime 的 key（/api/shutdown 同样受鉴权保护）——teardown 的 stop() 是 SIGKILL，
# 不走该端点。覆盖在 tests/test_env_config.py::test_shutdown_api_key_prefers_admin_role
# 与 scenarios/test_stop_paths.py::test_shutdown_uses_an_admin_key_when_auth_is_on。
@pytest.mark.probe_env(auth={"enabled": True, "keys": [{"key": "k"}]}, api_key="k")

# pre_start_dirs: 网关**启动前**要占住的目录（相对 WING_HOME，元素是路径字符串）。
# 产品在启动期就会打开的东西（$WING_HOME/core/wing.db）没法在场景体里再改形态——
# 「库打不开」这类降级现场必须在本进程 spawn 之前摆好。见 scenarios/test_audit_sqlite.py
@pytest.mark.probe_env(pre_start_dirs=["core/wing.db"])

# config_text: **逐字替换**生成的 core/config.yaml（None = 按参数生成，既有行为不变）。
# 它与所有"生成配置"的旋钮互斥（显式偏离默认值即报错——那些旋钮会静默失效）；
# 写一份语法错的配置只有它能表达。常与 connect=False 配套：setup mode 下 /ws 在
# accept 之前就被关（默认的 start 会直接 WsError），修好后再 connect_driver()。
# 见 scenarios/test_settings_setup_mode.py 与 libs/wing-probe/tests/test_env_config.py
@pytest.mark.probe_env(connect=False, config_text="providers: []\nagents: []\n")
```

确定性来自配置而不是等待运气：把阈值压到秒级、断言仍走"轮询到状态翻转（带超时）"。

**跨重启**：`probe.restart_gateway()` 在**同一套隔离目录**上重启网关子进程（换端口；
假 Provider 不重启——剧本与请求留档跨重启连续）。旧句柄不再收事件，用
`probe.resume(session_id)` 在新进程里重新挂载（与真实重启的用户路径一致）。模板见
`scenarios/test_auto_compact.py::test_pending_compact_survives_process_restart`（aux 上的
待生效状态跨重启）与 `scenarios/test_memory_backend_eviction.py`（memory / file 后端
重启后的存在性差异）。

## 观测与断言原语速查

### 事件时间线：`session.watch`（游标模型）

| 原语 | 语义 | 游标 |
|------|------|------|
| `await watch.expect(type, where=?, within=?)` | 游标后**首个**匹配（无则等到 `within`） | 命中即推进 |
| `await watch.expect_none(types, where=?, within=?)` | **未来**窗口内不得出现 | 不动 |
| `watch.assert_never(type, where=?)` | **全时间线**（含已消费）从未出现 | 不动 |
| `watch.assert_ordered(types, where=?, since=?)` | 游标后按序出现（允许夹杂其他事件） | 推进到最后命中处 |
| `watch.events(type=?, where=?)` | 全量查询（自定义断言的入口） | 不动 |

- `type` 可以是单个类型名或一组（或语义）；`where` 是谓词 `lambda event: …` 或"字段子集相等"映射 `{"tool_name": "Bash"}`；
- **时间只能是上限**：`within` 缺省 5s，显式值必须是有限数（`inf` / `None` 被拒绝），`within=0` = 只看当下；断言禁止用 `sleep` 驱动；
- 事件对象：`event.type` / `event.data`（原始 JSON，不做类型化镜像——防漂移）/ `event.index` / `event.at`（相对 env 启动的单调时钟）/ `event.raw`（重组后的原始载荷）/ `event.frames`（传输层帧数，`>1` 表示经 `_chunk` 信封重组）；
- 失败报告：期望描述 → 游标后实际时间线 → 第一处分叉 → 原始帧尾部；
- `session.chat(text, within=…)` = 发送 + 等本轮 `turn_result`；若本轮先出现 `error` 事件则**立即失败**（不等满 `within`）——报告复用 `expect` 的渲染：聚焦 error 事件 + 失败前一个事件起的时间线 + 原始帧尾部 + 转储路径。"模型报错导致轮次没结束"因此是零等待的失败，而不是 30s 超时。

### LLM 请求上下文：`probe.context(model=None, index=0)`

白盒读假 Provider 留档的请求体（`probe.request(...)` 拿原始留档，`probe.requests_for(model)` 拿某 model 全部）。

| API | 用途 |
|-----|------|
| `view.system` / `view.messages`（非 system）/ `view.role_sequence()` / `view.texts(role)` | 请求构成 |
| `view.tool_names` | 本轮声明的工具集 |
| `view.assert_tool_pairing(require_json_args=True)` | 每个 `tool_calls[].id` 都有配对 tool 消息、参数可解析 |
| `view.assert_prefix_like([...])` | 前缀语义等价（KV cache 保护断言） |
| `view.assert_tail_from([...])` | 尾部（保留区）未丢 |

消息规格（`MsgSpec`）三种写法：`{"role": "user", "content": "hi"}` / `"user: hi"` / `MessageView` 对象；映射键允许 `role` / `content` / `tool_call_id` / `name` / `reasoning_content` / `has_tool_calls` / `tool_calls`（拼错的键会报错，不静默通过）。

请求的 system 段来自生成配置里的默认模板 `system_prompt`（`wing_probe.env.DEFAULT_SYSTEM_PROMPT`，**非空**；可用 `render_config_yaml(system_prompt=…)` / `ProbeEnv(system_prompt=…)` 覆盖，`probe.env.system_prompt` 是场景里的对照值）。"system + 摘要"这类前缀断言因此作用在真实的 system 段上，而不是空串上退化。

### 发射时刻（测量器件，非断言）：`probe.provider.frame_emits` / `emits_for(request_index)`

假 Provider 在每帧**交给传输层写之前**记一次 `time.monotonic()`。这不是断言面，用途只有一个：
**算投递延迟**（发射时刻 → 客户端到达时刻）——断言类场景用它没有意义。内存内、不落盘、**只增不减**，
规模由场景的「请求数 × 每轮帧数」决定（约百 B / 0.35µs 一条）；要一份干净账本就新建 provider
（probe 的每个场景本来都新建一个）。账本按请求组织：`emits_for` 直接读该请求的桶（与账本规模无关，
26 万帧下实测 0.2µs），`frame_emits` 才拍平整表——按轮次读，别放进帧循环。

| API | 用途 |
|-----|------|
| `frame_emits: tuple[FrameEmit, ...]` | 只读快照，**访问时**按 `request_index` 再 `frame_index` 拍平（`FrameEmit` = `(request_index, frame_index, at, kind)`）；每次访问 O(总帧数)，只服务测试与交叉核对 |
| `emits_for(request_index)` | 该请求的逐帧时刻（按 `frame_index` 升序，返回副本）；**列表位置即 `frame_index`**。`request_index` 是 `probe.request(...)` 留档的全局 `.index`（不是 `model_index`，也不是 `requests.get(model, index=…)` 的参数），从未留档的下标抛 `IndexError`（打错下标不该得到一张空延迟表） |

口径：`frame_index` 从 0 起只数 `data: {json}` **对象载荷帧**（`SSEFrame` 有三种形态：载荷帧、
`data: [DONE]` 终止帧、以及 `Turn.noise` 的原样噪声帧——后两者都不计），因此与客户端 SSE
解析器读到的事件序一一对应（0 是 role 空帧）。**噪声剧本是唯一例外**：噪声块自带 `data:` 行时
客户端会照常解析成事件、而账本不记，逐位配对因此只对无噪声剧本成立（`tests/test_frame_emits.py`
把这条口径差异钉住）。

没有帧的请求——非流式压缩调用，或在产出任何帧之前就失败（剧本耗尽 5xx）——返回空列表；写失败
（客户端断开）的那帧不进账，所以账本是「传输层接受了的帧」的**上限**（突发写会把内核缓冲填满，
账本可能记满而客户端只读到几帧）；`[DONE]` 也不记账，因此流尾那一帧的等待不在延迟账本里。

**配对按 `kind` 筛，不要按 `frame_index` 直接对齐**：`kind` 是闭合词表
（`sse.FRAME_KINDS`），说明这一帧会变成客户端的哪条 delta 通道——

| `kind` | 帧的内容 | 客户端事件 |
|---|---|---|
| `content` | `delta.content` | `text` |
| `thinking` | `delta.reasoning_content` | `reasoning` |
| `tool_call` | `delta.tool_calls[]` | `tool_call_stream` |
| `meta` | role 空帧 / finish_reason 帧 / usage 帧 | **无**（usage 只经 `llm_call_metrics` 记账） |

即：一条「`chunk=1`、正文 L 字符」的流式轮次在账本里有 L 条纹 `content` 帧 + 3 条纹 `meta`
帧，而客户端只有 L 条 `text` 事件——`sum(1 for e in emits if e.kind == "content") == L`
（`scenarios/test_frame_emit_channels.py` 在真网关上把这条与客户端事件数交叉断言）。

另一条配对约束：`at` 是**绝对**单调时钟（与 `LoggedRequest.at` 同原点，两者相减即「入站 → 发帧」
的耗时），而 `event.at` / `frame.at` 是相对 `env.started_at` 的，相减前先换到同一原点。
账本与请求留档共享「留档表长度发号」这一个号空间：`provider.requests.clear()` 之后新请求从 0
重新发号，账本里的帧随即无法归因——`emits_for` 因此直接抛 `RuntimeError` 而不是把两轮拼成一张表。

### 落盘：`session.history` / `probe.history(session)`

每次访问都**重新解析** `history.jsonl`，所以"操作前后两个视图"就是 `before = session.history` / `await op()` / `after = session.history`。

| API | 用途 |
|-----|------|
| `records` / `by_uuid` / `record_lines` | 全量记录（含损坏行跳过）、uuid 索引、行号 |
| `active_chain()` / `full_chain()` / `messages()` / `events()` | 活跃链（tip 回溯）/ 完整链 / 消息层 / 事件层 |
| `tip_uuid` / `last_record_uuid` / `parent_of(uuid)` / `find(uuid)` / `metadata()` | 拓扑与元数据 |
| `aux(key)` / `aux_path(key)` | 会话 aux kv（如后台压缩的 `pending_compact`）——**每次访问重新读盘**，是"待生效状态是否已落盘"的观测点；`aux_path` 不读盘（存在性断言用） |
| `reload()` / `describe(limit=24)` | 重读 / 人类可读摘要（贴进断言消息） |
| `assert_chain_invariants()` / `assert_tool_pairing()` / `assert_no_transient_records(types=?)` / `assert_record_shape()` | 四条内置不变量（单个视图） |
| `assert_compact_transition(before, after, …)` / `assert_rewind_transition(before, after, target_uuid, …)` / `assert_fork_of(source, child, at_uuid, …)` | 红线过渡断言（返回结构化 `material` 供进一步断言） |
| `fork_metadata(child_session_dir, require=FORK_METADATA_FIELDS)` | 子会话 `metadata.json` 独立解析 + 必需字段 |

### 文件：`probe.files`（workspace 作用域）

| API | 用途 |
|-----|------|
| `assert_exists(path, kind="file"\|"dir")` / `assert_missing(path)` | 存在性 |
| `assert_content(path, contains=… \| equals=… \| matches=…)` | 内容（三者选一；`matches` 走 `re.search` + `MULTILINE`） |
| `read_text(path)` / `paths(ignore=…)` / `snapshot(ignore=…)` / `assert_snapshot(expected)` | 读取 / 清单 / 快照对账 |

路径按 workspace 解析；越界路径由 `resolve()` 拒绝。`probe.files` 用 probe 的默认 workspace（`<root>/workspace`，`probe.session()` 不带 `workspace=` 时的目录）；`probe.files_of(session | session_id)` 用该会话自己的目录——只给 session id（或 resume 出来的、句柄不知道目录的会话）时回读 `metadata.json.workspace`，不会静默落到默认 workspace 上。

## 红线清单与口径声明

**内置不变量**（每个场景 teardown 自动跑；不通过即场景失败）：

1. `chain_topology`（`assert_chain_invariants`）：链拓扑自洽——uuid 存在且唯一、记录种类可识别（Message 或 `role="event"` + 非空 `type`）、每条 `parent_uuid` 都在记录集中、活跃链自 tip 回溯可达根且逐节点衔接（无环）、活跃链末端 == tip == 末条记录；
2. `tool_pairing`（`assert_tool_pairing`）：每个带 `tool_calls` 的 assistant 消息，其每个 `call_id` 都有配对 tool 消息（未终结的半截参数块一律剔除）；
3. `no_transient_records`（`assert_no_transient_records`）：流式 delta / 瞬态事件不得出现在 `history.jsonl`；
4. `record_shape`（`assert_record_shape`）：assistant 记录只存 `content_blocks` 和链上事实，禁止派生扁平字段及顶层 null；非 assistant 记录则禁止携带 `content_blocks`（正文是扁平 `content`）。

既有场景的断言守护产品契约。变更期望值须先获明确授权，并只覆盖产品行为中刻意变更的部分。以下场景曾随产品契约更新：

- `test_system_reload.py` 的 `EXPECTED_ITEMS`：`reload_system` 追加第六项 `log level`（列表末尾），严格相等的整表断言必然要跟着从五项改成六项（既有五项逐字保留）；
- `test_model_id_cross_provider.py`：`..._fails_config_load` 断言"重复 model id ⇒ 网关**拒绝启动**"，与 setup mode（配置非法也要活着）正面互斥 → 改写为"降级启动 + `/api/settings/status` 精确报出问题"（场景名 / docstring 一并改），并**持有 env 以便 teardown**（原先 `ProbeEnv.start` 抛异常路径会漏网关子进程；`ProbeEnv` 也补了 start 中途失败的兜底 terminate + 基础设施自测）。

经明确授权，可等价迁移断言并保留原有故障信号。`test_model_id_record_evolution.py` 在一条旅程中检查配置改名后的冷列表四字段与原始 metadata 字节，显式恢复后检查回写、WS 快照和上游请求名。`test_react_basics.py` 和 `test_record_shape.py` 的同会话终态红线由 fixture teardown 检查，场景内继续验证事件顺序、导出内容和阶段性红线。`test_session_list_filters.py` 和 `test_midjoin_sync.py` 用首正文闸门建立工作相位，仍以真实 HTTP 状态和第二订阅者的 WS 快照为证据。

**红线过渡断言**（场景里显式调用）：`assert_compact_transition`（手动/后台压缩的链形状）、`assert_rewind_transition`（复制行 / 事件节点跳过 / 回退到根）、`assert_fork_of`（子记录 = 源**记录前缀**（append 顺序）+ uuid 全量重映射 + 引用全部落在子记录集内部 + 活跃链 = 记录 tip 回溯（reload 口径自洽；内存态 vs 文件由场景的 `/api/session/get` 与请求体断言承担）+ metadata 快照；被压缩区间随行但不入链）。会话逐出（`scenarios/test_session_eviction.py`）不需要专用 helper——它断言的是"什么都不该变"（逐出/水合前后记录集指纹一致），红线直接由场景内的指纹对比 + 内置不变量承担。

**自动压缩的切点红线**（`scenarios/test_auto_compact.py::test_cut_stops_where_the_trigger_measurement_stops`，判据见 [compaction.md](compaction.md) §2）：切点 = **触发那次测量覆盖的前缀**（携带那条 `prompt_tokens` 的 assistant 之前——它的度量不含自己的产出、其后的工具结果与本轮输入），两个阈值之间的 `keep_recent` 是留给异步摘要的余量、不参与"摘要多少"的判定。场景用 11 轮微缩剧本（窗口 1000 / 保留区 400，usage 每轮 +100）把两头都钉死：压缩请求恰好是那 11 条被度量的消息（"reply 6" 的产出不在里面）、换入后链上只剩"测量之后新增的那段"（被摘要的 11 条一条都不在，保留区按服务端口径 = 1000 − 600 = 400）。这条与"pending 被 rewind 剪断后立刻作废"一并归在同一个语义面：`test_rewind.py::test_rewind_discards_the_pending_compaction` 钉住"悬空 pending 不得挡住后续的 early 压缩（下一次组装即丢弃，而不是空等到 apply 阈值）"。

**token 口径红线**（issue #247；`scenarios/test_auto_compact.py::test_applied_compact_does_not_trust_pre_compact_tokens` / `..._survives_restart` + `scenarios/test_fork.py::test_fork_inside_retained_tail_keeps_token_baseline` + `scenarios/test_rewind.py::test_rewind_keeps_token_baseline_recoverable` 里的链/口径断言）：链上的 `usage_boundary_uuid` 是"此后 usage 度量在当前窗口上"的边界（自动压缩换入 / 手动压缩 / rewind 回退行各写一处）。`GET /api/session/info` 的 `context_stats.total_tokens` 必须取自**压缩后**的窗口——取所有可解析边界里最靠后的那个起点，只采信它之后的服务端 `prompt_tokens`；链上没有边界（从未压缩 / rewind 的会话）→ 全链可采信；最后一条边界悬空 → 一条都不采信、退回估算。不得回落到压缩前的值（那会让压缩阈值对着一份不存在的窗口再压一次、把整条链换成摘要）。同一口径在**网关重启 + resume**、**fork 出的子会话**、**rewind 之后**都成立（边界是链上事实，不在内存里）；内建不变量 `chain_topology` 额外要求**活跃链上最后一条边界可解析**（复制路径漏重映射即报错）。

**前缀身份红线**（KV cache 语义；`scenarios/test_session_persistence.py` + `scenarios/test_fork.py::test_fork_after_compact_keeps_region_out_of_context`）：一次请求的"前缀" = `system` 段（含 `append_system_prompt`）+ `tools` 声明 + 处理开关（`enable_thinking` / `preserve_thinking` / `reasoning_effort`）+ 消息。会话重建后这些必须逐字节复现——**适用面是同一个 session id 的重建**（逐出后水合 resume、网关重启后 restore）；fork 是新会话（session id 变化 → `prompt_cache_key` 变化，且 `before_session_start` 会在子会话上重新注入），只对账消息层前缀与 tools / 开关。场景直接对账**假 Provider 留档的原始请求体**（`probe.request(...).body`），而不是只看链形状：fork 后的 live 上下文与文件视图可能不一致，只有请求体能抓住"已摘要历史被复活""hook 注入丢失"这类回归。消息比较走 `ContextView` 的 role + 归一化 content（各自请求的最后一条会被 `cache_control` 标记序列化成块数组——那是标记位置差异，不是 token 差异）。

**手动压缩的独占语义红线**（`scenarios/test_compact.py`，判据见 [compaction.md](compaction.md)）：`test_manual_compact_refused_while_working`（turn 在飞 → 409，链上没有压缩痕迹）、`test_manual_compact_discards_pending_auto_compact`（手动压缩丢弃待生效的自动压缩：aux 清空、自动摘要永不换入）、`test_message_during_manual_compact_waits`（压缩期间投递的消息在 `compact_done` 之前不得驱动 turn，之后的请求里是压缩后的上下文）、`test_interrupt_cancels_manual_compact`（interrupt 取消在飞压缩 → 409「compaction interrupted」，消息层零变更）、`test_rewind_refused_during_manual_compact`（压缩在飞时 rewind → 409，收口后恢复可用）——压缩拿的是窗口快照，任何期间的改链动作都会被收口时的 `set_tip` 覆盖。两个阈值的服务端口径由 `scenarios/test_auto_compact.py` 的增长式剧本承担（本地估算只在一条可信 usage 都没有时兜底）。

**口径**（与 spec 一致，比 spec 严的部分在此声明）：

- 只保 **`history` 链上的上下文事实**：链拓扑、记录配对、瞬态记录不落盘。**不做**"全事件类型 × `persist` 布尔矩阵"对账（二批）；
- `assert_no_transient_records` 检查**全量记录**而非仅活跃链：瞬态记录一旦落盘，无论之后是否被 rewind / compact 移出链，都是持久化语义被破坏；
- `TRANSIENT_EVENT_TYPES` 列出会话历史禁止持久化的瞬态事件（`text` / `reasoning` / `tool_call_stream` / `tool_call` / `tool_execution_timing` / `tool_call_result` / `assistant_turn` / `tool_result_turn` / `llm_call_metrics` / `user_message_queued` / `user_message_committed` / `user_messages_dropped` / `sync_session` / `session_history_refreshed` / `session_state_changed` / `session_init` / `context_stats` / `branch_targets` / `delivered` / `notice`）。新增会话级 `persist=False` 事件时同步 `wing_probe/history/invariants.py`。
- 事件断言锚定**事件序**，时间只作上限；并行工具用集合语义断言，不依赖完成顺序。

## 停机：快路径与优雅路径

`ProbeEnv` 有两条停机路径，**默认是快的那条**：

| 入口 | 做了什么 | 谁在用 |
|---|---|---|
| `Probe.stop()` / `ProbeEnv.stop()` | **SIGKILL**（不跑 lifespan）+ 收假 Provider | fixture teardown、所有失败收尾 |
| `Probe.shutdown()` / `ProbeEnv.shutdown()` | `POST /api/shutdown` → 等进程自己退（≤5s）→ 兜底 terminate/kill | 需要观察停机语义的场景，在**场景体里**显式调用 |
| `Probe.restart_gateway()`（内部 `_graceful_stop_process`） | 同上（优雅关掉旧进程），再在同一套隔离目录上起新进程 | 跨重启语义（账本延续 / 待生效状态 / 醒来补发） |
| `ProbeEnv.kill_gateway()` | 只 SIGKILL 进程、env 继续可用 | 造「停机窗口里该发生的触发没发生」（唤醒错过补发） |

判据只有一条：**这次停机之后还有没有人观察「停机时发生的事」**。teardown 之后没有
任何断言（内置不变量与现场转储都在 `stop()` 之前完成），而 lifespan 收尾的
`sm.flush_usage()` / `stop_background()` / `close_providers()` / `close_database()`
对「跑完就扔」的进程不产生被观察的结果，却固定要 ~0.30s（构成见 `ProbeEnv.stop` 的
docstring：`/api/shutdown` 自己的延迟 + uvicorn 收尾里的两次固定 `sleep`）——
那是 probe 里最大的一笔无被测语义开销。

因此：**要观察停机语义的场景必须显式 `await probe.shutdown()`**，不要指望 teardown
的隐式行为。

一条边界必须知道：快路径 SIGKILL 的是网关的**进程组**，而 Bash 工具的子进程为了能自己
killpg 也 `start_new_session=True`（自成会话），所以**不在**那个组里。场景因此不该在回合
还在飞的时候结束——优雅路径会等回合收尾，快路径不会，正在跑的工具子进程会被留成孤儿
（`pgrep` 也扫不回来）。

采集集成覆盖率时（`WING_PROBE_COVERAGE=1`，见 `docs/dev/coverage.md`）快路径多一步：先发
`SIGUSR1` 让网关把 coverage 数据刷盘（引导脚本存完即以 SIGKILL 自杀），再按原样组杀兜底。
退出码仍是 `-9`、lifespan 仍一行不跑——机制变了，观测面没变；日志里多一行
`--- probe: coverage flush ---`，快停机的语义标记仍是 `--- probe: fast stop (no lifespan) ---`
（机制无关，场景只钉这个）。

这条边界默认不可见，但可以查：`WING_PROBE_ORPHAN_SCAN=1` 会在每次收尾前扫一遍进程表，
把"会活下来的后代"（不同进程组的）连同命令行记进网关日志的
`--- probe: survivors … ---` 标记里。代价是每次收尾一次 `ps`（~10ms），所以默认关。两条路径的差别由 `scenarios/test_stop_paths.py` 钉在外部可观察量上——
快路径的退出码是 SIGKILL 且 `core/wing.db-wal` 留在盘上（`close_database()` 没跑），
优雅路径的 WAL 被收掉。`kill_gateway` 与 `stop` 共用同一份 SIGKILL 实现，
`restart_gateway` 与 `shutdown` 共用同一份优雅收尾。

三点边界：

- **进程级原语住 `ProbeEnv`**：`kill_gateway()` 是「杀进程但 env 继续用」，facade 不代理它
  （场景写 `probe.env.kill_gateway()`）；`stop` / `shutdown` 才是 facade 的门面。
- **`shutdown()` 之后只剩磁盘面**：它先关 driver，所以现场转储里来自 driver 的三份留档
  （`timeline` / `frames` / `http`）会为空；内置不变量与 sessions 拷贝、网关日志照旧
  （不变量在无 driver 时按磁盘兜底，**不会**因此变成零覆盖）。
- **包外消费者同样受影响**：`scripts/perf/suite_gateway.py` 也调 `probe.stop()`，它测到的
  每场景 `duration_s` 因此不再包含停机等待（该数字只作展示，不进指标门禁）。

## 逃生舱

`probe.without_invariants(reason="...")` 关闭本场景的 teardown 不变量。**必须给理由**，理由写进 `artifacts/dump.txt` 并在终端汇总回显，空理由直接报错。用于有意制造非法中间态的场景，例如断言失败路径的中间产物。

`probe.allow_arguments_error(reason="...")` 是同一纪律的**窄口径**逃生舱：tool 配对不变量不再把 `arguments_error` 视为违规（用于有意构造"模型吐出坏参数"的场景，见 `scenarios/test_malformed_tool_args.py`；链拓扑与"瞬态记录不落盘"继续强制）。单次断言也可以自行放开：`view.assert_tool_pairing(allow_arguments_error=True)`。

## 已知取舍

- **env 是 function 级**：每个场景一个新 tmp + 新网关进程 + 新假 Provider，正确性优先；实测每场景的自举 + 收尾约 0.24s（`start` 0.22s + `Driver.connect` 0.013s + `stop` 0.003s——teardown 走快停机，见上一节；`start` 里 200ms 上下是一个新解释器把网关的导入图跑一遍，其中 `fastapi` 一项占一半上下），**这部分开销靠并行摊掉，不靠共享环境**（并行不改变隔离语义，共享会）。场景数量再多一个量级、或并行度吃满之后，下一条路径仍是 spec 记的 session 级共享网关 + 按 model 名分域的剧本，`Probe` 与 `ProbeEnv` 分离就是为了那时只改 fixture 作用域；
- **边界：这一层只守"多组件同时在场才成立"的契约**（公开 HTTP/WS/CLI 面、模型的可见回执、用户会手写的文件）。内部解析器 / 存储实现 / 派生表 / 日志布局的正确性归 `libs/core/tests`；为了凑覆盖去手改 `wing.db`、伪造产品写不出的磁盘现场（坏 `metadata.json`、`history.jsonl` 换成目录、手写 `.archive/index.json`），是把集成面变成"内部实现的第二份单测"，代价高、脆、且会把事故现场钉成契约。
- **二批**（已收窄）：性能/时延断言、全事件类型 × `persist` 矩阵不在本层做。Anthropic 协议的自有 wire 契约已在 `scenarios/test_probe_provider_anthropic.py` 覆盖（网关 ↔ provider 是本层该守的跨组件面），但纯解析器的畸形字节矩阵仍在单测里。
- 墙钟成本由网关启动、定时场景和最慢的单个测试文件共同决定。`test_worker_interrupt_recovery.py` 真正等待取消阶梯走完（约 18 秒），再断言迟到收口后的恢复。并行调度用 `--dist loadfile`。
- 兜底：`make test-probe` 传 `--timeout=120`（另有场景级 `@pytest.mark.timeout(120)`），网关进程在 teardown 被 SIGKILL（快停机，见「停机：快路径与优雅路径」）；`shutdown()` 那条路径另有 wait → `terminate` → `kill` 的阶梯；
- 网关重试在探测配置里显式打开（`max_retries=2` / `max_retry_delay=1s`，`wing_probe/env.py`）——语义重试场景需要它（`scenarios/test_react_invalid_generation.py`）。计数口径：**一次逻辑调用的剧本消费上界 = 1 + max_retries**，超出即 5xx，仍然可数。

## 附：变异验证怎么复跑

本 change 的验收含三项变异验证（人为在产品代码引入回归 → 对应场景必须变红 → 立即还原）。复跑纪律：`git status` 干净起步 → 改 1 处产品代码 → 跑目标场景看红 → `git checkout -- <file>` 还原 → 重跑确认绿。

| 变异 | 改动点 | 期望变红 |
|------|--------|----------|
| transient 落盘 | `libs/core/wing/event/react.py`：`TextEvent.persist = True` | `scenarios/test_react_basics.py::test_text_turn_event_order_and_persistence`（teardown 不变量 `no_transient_records`） |
| rewind 跳过事件节点 | `libs/core/wing/context/manager.py::rewind` 中沿链回溯跳过事件节点的 `while` 循环 | `scenarios/test_rewind.py::test_rewind_skips_event_ancestors` |
| fork metadata 快照 | `libs/core/wing/session/manager.py::fork_session` 的 `save_metadata(..., forked_from=session_id)` | `scenarios/test_fork.py::test_fork_metadata_snapshot`（`assert_fork_of` 连带 `test_fork_chain_integrity_and_uuid_remap`） |

**变异绝不入库**：验证完必须还原，工作区只允许 probe 侧改动。
