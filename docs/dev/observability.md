# 可观测性：Prometheus 指标暴露（/metrics）

网关暴露一个 Prometheus 风格的文本指标端点 `GET /metrics`（text exposition format
0.0.4）。**只暴露接口**：不引入 Prometheus server / Grafana，也不引入
`prometheus_client`——registry 与渲染全部纯标准库（`wing/telemetry/`）。
抓取方自带 Prometheus / VictoriaMetrics / 任何兼容 scraper。

## 1. 设计判据

- **平台口径：macOS 与 Linux，不考虑 Windows**。平台差异只收敛在
  `telemetry/process.py` 一个文件里（fd：`/proc/self/fd` vs `/dev/fd`；
  RSS 单位：KiB vs bytes；主机内存/swap：`/proc/meminfo` vs `sysctlbyname` FFI）。
  读取一律 best-effort：读不到 = 该序列缺席（不输出假 0）。

- **惠而不费**：采集是内存加法（带 label 的 counter 自增 ≈ 0.08 µs），挂在
  **事实 / 终结事件**上（EventBus 订阅）或**已存在的错误分支**里；gauge 在
  scrape 时现读内存，满配（千会话 + 千连接）一次 scrape ≈ 1 ms。
  **热路径例外只有两处**（都是明确拍板要的容量读数，成本如实标注）：
  ① `EventBus.emit` 单一 choke point 的事件计数 + 扇出计时（≈150 ns/事件，
  20k 事件/s ≈ 0.3% 单核）；② WS 出网的帧/字节计数 + 投递计时
  （≈220 ns/帧·客户端，典型每会话 1~2 个订阅者）。
  `MetricsRecorder` 订阅侧仍然**绝不挂流式 delta**（text / reasoning /
  tool_call_stream）——choke point 计数与订阅分派是两件事。
- **基数红线**：label 取值必须有界——只允许「代码字面量 / 协议枚举 / 配置声明」
  三类来源。session_id / client_id / 路径 / 用户输入 / 异常原文一律不做 label。
  registry 内置护栏：每 family 512 series 上限，超限丢弃新序列并计
  `wing_metrics_series_dropped_total{family}`（加错 label 的代价是丢序列 + 显眼
  日志，不是内存爆）。
- **scrape 路径三禁**：不读 SQLite（`get_database()` 会懒打开，最坏在事件循环
  线程冻 2 s+）、不扫盘（`list_summaries` / `du` 随历史线性恶化）、不 await。
  历史用量走 `GET /api/usage`（audit 账本），这里只有**进程内、自本次启动**的计数。
- **降级可见**：setup mode 下 `/metrics` 仍 200（在 `SETUP_ALLOWED_PATHS` 里），
  只输出不依赖 runtime 的家族 + `wing_gateway_setup_mode 1`。硬不变量：
  **端点与 gauge 回调不得触碰 `server.runtime`**（setup 替身对一切公开属性抛
  `SetupModeError`）——读 runtime 的回调先查 `in_setup_mode`，是则返回 `None`
  （该序列缺席）。单个 collector 抛异常只丢该序列 +
  `wing_metrics_collector_errors_total{collector}`，绝不 500。

## 2. 端点行为

| 条件 | 状态码 | 说明 |
|---|---|---|
| 正常 | 200 | `content-type: text/plain; version=0.0.4; charset=utf-8` |
| `gateway.metrics.enabled=false` | 404 | 与未知路由同形（`ErrorResponse{error:"not_found"}`）；**只管暴露不管采集**（采集恒开，关掉省不到东西） |
| auth 开启、无/错 key | 401 | 跟随既有 `gateway.auth`，不豁免；scraper 用 `Authorization: Bearer`（不支持 `?api_key=`——query 白名单只给字节直出子资源） |
| auth 开启、`tool_runtime` key | 403 | allowlist 默认关闭 |
| setup mode | 200 | 见 §1 降级可见；loopback-only 门禁仍由 auth 中间件把住 |

热重载：`enabled` 每请求现读 `get_config()`，`apply=hot`，无需重启。

## 3. 包结构与分层

```
wing/telemetry/            L2 · registry/exposition/process/errors 只依赖标准库
├── registry.py            Counter / Gauge / Histogram / Registry + 进程单例 registry
├── exposition.py          render(registry) -> str（text 0.0.4 的唯一实现）
├── events.py              MetricsRecorder（EventBus 单订阅者）+ install/uninstall
├── errors.py              wing_errors_total{component,kind} 的封闭词表 + record_error()
└── process.py             进程与主机读取器（CPU / 峰值 RSS / fd / 线程 /
                           loadavg / 内存 / swap / 磁盘；平台差异收敛于此）
wing/gateway/metrics.py    L4 · 网关/进程 gauge 声明 + install(server) 绑定
                           + 纯 ASGI HTTP 计时中间件 + event loop lag 采样器
wing/gateway/routes/metrics.py   GET /metrics
```

- `wing/metrics/`（L3）是**用量统计的业务查询层**（读 `audit_*`，服务
  `/api/usage`），与本体系无关——两个包互指 docstring，别走错门。
- `telemetry → event / event_bus` 是同层只读边（先例：`event_bus → event`）。
  `registry / exposition / process / errors` 不 import 任何 wing 模块（httpx 除外，
  错误分类需要 `httpx.TransportError`）。
- `telemetry/__init__.py` 不 import `events`（避免「拿一个 counter 就拉进整个
  事件模型图」）；组合根显式 `from wing.telemetry.events import install`。

## 4. 三种接入方式（加指标 = 声明 + 一行，不改中心文件）

| 方式 | 形态 | 成本 | 例 |
|---|---|---|---|
| A · 事件订阅 | `telemetry/events.py` 的 `MetricsRecorder` 加一个 type 分支 | 每事件 ≈ 0.08 µs（白名单外 ≈ 30 ns 早退） | turns / llm / tool / ask / compact |
| B · 状态读取 | `registry.gauge(..., read=回调)`，scrape 时求值 | 每 scrape 一次，热路径 0 | 会话数 / WS 连接 / fd / uptime |
| C · 罕见路径埋点 | 所属包模块级声明 + 错误分支一行 `inc()` / `record_error()` | 只在失败/罕见路径执行 | 逐出 / 降级 / 回收 / 重试 |

声明即注册（模块级或构造期），**没有中心指标表**。`MetricsRecorder(registry=...)`
可注入独立 registry（单测用）；进程单例 `registry` 不提供全局 reset——模块级
instrument 持有引用，换掉单例会让旧引用写进黑洞。单测断言绝对值用注入的
`Registry()`，断言共享单例用差量。

### 错误分类（`wing_errors_total`）

封闭词表在 `telemetry/errors.py`（component × kind，全部代码字面量）；
`record_error(component, kind)` 查表校验，表外组合丢弃 + 一次性 WARN。
它只回答「怎么坏的」，**不承载成功率**——比率用专用族
（`wing_tool_calls_total{outcome}` / `wing_turns_total{subtype}`），两者不可相加。

LLM 失败单独成族（`wing_llm_errors_total{class}` / `wing_llm_retries_total{stage}`）：
失败的调用**不发** `llm_call_metrics` 事件，没有这两条，「LLM 全挂」会被误读成
「没人用」。分类在**抛出点**钉死：具名异常带类属性 `error_class`，三处裸
`TimeoutError`（响应头 / 总时长 / 流停滞）在 raise 处打实例标记；
`common/with_retry.py` 经可注入 observer（`set_retry_observer`，L0 不 import
telemetry）报告「退避前失败」与「最终失败」，由 `telemetry/events.py` 装配。

## 5. 指标清单（v1）

命名：`wing_` 前缀；counter 以 `_total` 结尾；单位后缀 `_seconds` / `_bytes`。
完整 HELP 文本以代码为准，这里给口径与坑。

### 业务（事件订阅，零埋点）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_turns_total` | counter `subtype`(3) | 回合收口；中断不发 turn_result，独立计 `wing_interrupts_total` |
| `wing_turn_duration_seconds` | histogram | 输入批**提交后**到 done，不含 inbox 排队 |
| `wing_llm_rounds_per_turn` | histogram | 回合内 ReAct 轮数（`num_turns`；代码里 turn 一词两义，指标名拆开） |
| `wing_user_messages_total` | counter | 被接受的输入条数（含唤醒信封），与 `audit_user_message` 同源 |
| `wing_llm_calls_total` | counter `provider,model` | **含 usage 帧的尝试数**：传输重试可能重放事件（账偏多）；压缩调用不发此事件（不在其中） |
| `wing_llm_tokens_total` | counter `provider,model,kind`(prompt/completion/cached) | prompt 是每次调用重发的整窗；cached ⊂ prompt，**跨 kind 求和无意义** |
| `wing_llm_duration_seconds` | histogram `provider,model` | 含 provider 内部重试与退避（尾部样本 = 重试过的调用） |
| `wing_llm_first_chunk_seconds` | histogram `provider,model` | TTFB（首增量；空流退化为响应头 RT） |
| `wing_llm_stop_reasons_total` | counter `reason`(白名单+other) | `length`/`max_tokens` 比例 = 回答被砍的信号 |
| `wing_cache_verdicts_total` | counter `verdict`(6+空串跳过) | 与缓存账本同源同刻（`llm_call_metrics` 直播字段），不查 SQL |
| `wing_llm_cache_expected_tokens_total` | counter | 理论可命中 watermark（事件 `cache_expected_tokens`，None 跳过）；与 `cached` token 计数相除 = **理论 vs 实际命中率**，分叉归因走 verdicts |
| `wing_tool_calls_total` | counter `tool`(内置9+other),`outcome`(ok/error/not_executed) | 远程工具名宿主自选、未知工具名是模型幻觉 → 白名单外一律 `other`；`not_executed` = duration_ms 为 None（短路/中断合成），与 audit 不写行同口径 |
| `wing_tool_duration_seconds` | histogram `tool` | 只采真实执行；并行工具各自记（会重叠） |
| `wing_asks_settled_total` | counter `state`(4) | `expired` = 无人值守信号（feedback 超时 6000 s） |
| `wing_asks_open` | gauge | 在挂 ask 总数（内存遍历） |
| `wing_compactions_total` | counter `mode`(auto/manual),`outcome`(applied/failed/discarded) | **自动压缩今天零事件**，outcome 由 context 包埋点补齐；discarded = pending 结果因链被改而作废 |
| `wing_compaction_duration_seconds` | histogram `mode` | 压缩调用耗时 |
| `wing_compaction_tokens_total` | counter `mode,kind`(prompt/completion) | **压缩调用自身**的 token 成本（不进 audit_llm_call 的盲区）；`compact_done` 事件的 original/compressed_tokens 实为此义，不是窗口大小 |

### LLM 失败面（抛出点标记 + with_retry observer）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_llm_errors_total` | counter `class`(12) | 重试耗尽 / 不可重试的最终失败；class ∈ http_429/http_5xx/http_4xx/header_timeout/total_timeout/stream_idle/stream_error/connect/invalid_generation/closed/timeout/other |
| `wing_llm_retries_total` | counter `stage`(transport/generation) | 每次退避前的失败（含最终自愈的）；与 errors 合算尝试数 |

`stream_error` 只覆盖 Anthropic（OpenAI 兼容路径的流内错误表现为空响应 →
`invalid_generation`）。

### 网关与网络

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_http_requests_total` | counter `method,route,status` | 纯 ASGI 中间件（**不是** BaseHTTPMiddleware，后者 +186 µs/req）；route = 路由模板（`scope["route"].path`），未匹配 = `unmatched`，绝不透传原始 path；未捕获异常计 500；`/metrics` 自身不计 |
| `wing_http_request_duration_seconds` | histogram `route` | `/api/health` 不进直方图（CLI 轮询噪声） |
| `wing_auth_rejections_total` | counter `reason`(5) | missing_key/invalid_key/role_forbidden/setup_non_loopback/setup_non_loopback_bind |
| `wing_gateway_ws_clients` | gauge | 事件 WS 连接数 |
| `wing_ws_send_backlog_bytes` / `_max_bytes` | gauge | 慢客户端积压总量 / 单连接最大（128 MiB 回收阈值的先行信号）。**per-client 不出 label**（client_id 客户端自选、基数红线）——sum + max 两条就是「有没有慢客户端 / 有多慢」的答案 |
| `wing_ws_clients_recycled_total` | counter `reason`(3) | **统一归因**：backlog_exceeded（积压到顶）/ write_timeout（send 超时）/ send_failed（send 异常）；枚举在调用点钉死，异常原文不进 label |
| `wing_ws_outbound_bytes_total` / `wing_ws_outbound_frames_total` | counter | 出网吞吐（`_send_text` 成功路径，每帧每客户端一次累加）；`rate()` = 字节/帧每秒 |
| `wing_ws_events_chunked_total` | counter | 超 8 MiB 软上限被 `_chunk` 切分的大事件数（`build_frames` 产出 >1 帧的两处调用点）；与 `frame_oversized`（16 MiB 硬上限丢弃，切分 bug 的安全网）是两件事 |
| `wing_ws_delivery_seconds` | histogram | 投递时延：`_schedule_send` 调度点 → `_send_event` 写完（含排队 +  sender 锁等待 + 写），抓「事件产生了但迟迟送不出去」 |
| `wing_remote_tool_hosts` | gauge | 在线远程工具宿主数 |
| `wing_errors_total{component="ws"}` | counter | invalid_frame / frame_oversized（后者非零 = 切分逻辑 bug） |

出网三件（字节/帧计数 + 投递计时）是热路径例外②：≈220 ns/帧·客户端，
典型每会话 1~2 个订阅者；最坏量级（20k 事件/s × 2 客户端）≈ 0.9% 单核。

### EventBus（ choke point 单点埋点）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_event_bus_events_total` | counter `type`(EVENT_TYPES 31 + other) | `rate()` = 每秒事件数（capacity 的核心读数）；在 `EventBus.emit` 入口计，**含流式 delta**——这是 choke point 计数，不是订阅分派 |
| `wing_event_bus_fanout_seconds` | histogram | emit 内订阅者循环的总耗时（含网关 `wire_dump` + `json.dumps` 序列化）；桶 0.1ms~1s；「扇出变慢」= 某订阅者或序列化变贵 |
| `wing_event_bus_subscribers` | gauge | 订阅者数量（`subscriber_count()` 现成） |
| `wing_event_bus_subscriber_errors_total` | counter | 订阅回调抛异常被吞的次数（今天只有一行 log.error）；非零 = 有投影在静默丢事实 |

实现：instrument 声明在 `event_bus.py` 模块级（owning package），
`event_bus → telemetry.registry` 是同层只读边（registry 不 import event_bus，
无环）。成本 = 热路径例外①：inc + observe + 2×monotonic ≈ 150 ns/事件，
20k 事件/s ≈ 0.3% 单核；换取的是「事件率 / 扇出耗时 / 订阅健康」三个今天全盲的容量信号。

### 会话生命周期（罕见路径埋点 + 内存读）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_sessions_live` | gauge `status`(idle/working/waiting) | 已水合会话按状态分裂。**inactive 不出 gauge**：不在内存的会话要数只能扫盘（`list_summaries` ms 级/会话，scrape 三禁）；「磁盘上有多少」将来可加后台 job 刷新的 gauge，不进 scrape |
| `wing_sessions_evicted_total` | counter `reason`(idle/released/archived/other) | 与 hydrations 同量级 = TTL 与前端拉锯 |
| `wing_sessions_archived_total` | counter `trigger`(manual/auto) | 归档数（手动端点 + 自动 sweep 返回值天然可数） |
| `wing_session_hydrations_total` / `wing_session_hydration_seconds` | counter / histogram | resume 真实水合（早退不算）；**即「会话 sync / 重放速度」**——metadata + history 全量加载 + CM 构造的端到端时长，大会话「打开要等」的直接证据 |
| `wing_wake_deliveries_total` | counter `kind`(session/timer),`outcome`(delivered/failed) | 唤醒投递 |
| `wing_wake_held_total` | counter `kind` | done 押住（「为什么没叫醒我」第一现场） |

### 错误与降级状态位

`wing_errors_total{component,kind}` 封闭词表（首批 6 component）：
tool（error/exception/invalid_args/unknown_tool/remote_unavailable/remote_send_failed/remote_timeout）、
worker（undead/died/turn_crash）、store（write_uncertain/sealed_drop/aux_corrupt）、
db（degraded/busy/write_failed）、wake（write_lost/dispatch_failed）、ws（见上）。

**状态位必须与错误族同批看**：DB 降级 / setup mode 之后 counter 会安静得像没事——
`wing_gateway_setup_mode`、`wing_db_ready`（读模块变量，**不触发懒打开**）回答
「现在还是不是坏的」。

### 进程与运行时（scrape 现采，纯标准库）

| 指标 | 口径 |
|---|---|
| `wing_build_info{version,commit}` | 恒 1，join 版本用 |
| `wing_gateway_uptime_seconds` / `wing_process_start_time_seconds` | 运行时长 / 启动时刻（counter 重置识别） |
| `wing_process_cpu_seconds_total` | `getrusage` 累计 CPU，`rate()` 出核数（单核墙） |
| `wing_process_resident_memory_peak_bytes` | **峰值** RSS（`ru_maxrss`；Linux KiB / macOS bytes 已归一）。macOS 无便宜的当前 RSS 读法，峰值恰好匹配「过载后不回落」的形状 |
| `wing_process_open_fds` / `wing_process_max_fds` | `/proc/self/fd`（Linux）/ `/dev/fd`（macOS）listdir − 1；软限。fd 墙 |
| `wing_process_threads` | `threading.active_count()` |
| `wing_event_loop_lag_seconds` / `_max_seconds` | 1 Hz 心跳漂移（唯一常驻采样，≈1 µs/s）；max 自上次 scrape，读走重置。**噪声地板 ≈ 2 ms**（macOS sleep 唤醒粒度），告警阈值 ≥ 100 ms |
| `wing_provider_inflight{provider}` | 在飞 LLM 调用数（含重试退避期）；连接池墙的直接度量 |
| `wing_background_job_failures_total{job}` / `wing_background_job_duration_seconds{job}` / `wing_background_job_last_success_timestamp_seconds{job}` | 周期任务健康（job 挂了今天只有一行日志）；`time() - last_success` 持续增长 = 挂了 |
| `wing_db_size_bytes` | wing.db + -wal（os.stat；audit 只追加永不裁，这是会真的涨的量） |
| `wing_terminals` | 在册终端数（上限 8） |
| `wing_metrics_scrape_duration_seconds` / `wing_metrics_series_dropped_total{family}` / `wing_metrics_collector_errors_total{collector}` | 自监控 |

### 主机与磁盘（scrape 现采，macOS + Linux 双平台实测）

| 指标 | 口径 |
|---|---|
| `wing_host_loadavg{period="1m"/"5m"/"15m"}` | `os.getloadavg()`（两平台同一 syscall，实测 0.5 µs）；主机整体负载，与进程 CPU 对照区分「我们忙」vs「机器忙」 |
| `wing_host_memory_total_bytes` / `wing_host_memory_available_bytes` | Linux：`/proc/meminfo`（MemTotal / MemAvailable）；macOS：`sysctlbyname("hw.memsize")`（ctypes FFI，1.3 µs，无子进程）；**macOS 的 available 无便宜读法 → 该序列缺席**（best-effort，不输出假 0） |
| `wing_host_swap_total_bytes` / `wing_host_swap_used_bytes` | Linux：`/proc/meminfo`（SwapTotal / SwapFree 换算）；macOS：`sysctlbyname("vm.swapusage")`（struct xsw_usage，实测 1.9 µs，无子进程）。swap 抬头 = 内存压力先行信号 |
| `wing_home_disk_total_bytes` / `wing_home_disk_free_bytes` | `os.statvfs(WING_HOME)`（实测 2.1 µs）：`f_frsize × f_blocks` / `f_frsize × f_bavail`。**磁盘打满是最容易出事故的资源墙**（history 追加 / audit 写 / 媒体落盘全在这块盘上），free/total 低位告警；与 `wing_db_size_bytes`（db 自身增长）配合看 |

WING_HOME **目录自身的字节规模**不出指标（`du` 实测 225 ms、两级 scandir 31 ms，
scrape 三禁）；「盘会不会满」由 statvfs 回答，「db 会不会涨」由 db_size 回答。
FFI 只此一处（macOS sysctlbyname），全 try/except 包裹，读失败 = 序列缺席 +
collector_errors 计数。

### 持久化与媒体（文件后端写路径埋点）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_store_append_seconds` | histogram | 文件后端 `FileMessageLog.append` 一批记录的序列化 + 落盘耗时；频率 = 提交批（**不是每 delta**，persist=false 永不落盘），盘写本身 ms 级 → 埋点相对零成本。「盘慢 / 盘满」的第一现场 |
| `wing_store_written_bytes_total` | counter | 同上路径的批 UTF-8 字节数；`rate()` = 持久化写吞吐 |
| `wing_media_uploads_total` / `wing_media_upload_bytes_total` | counter | 媒体（图片）上传次数与字节数（`upload_session_media` 成功路径，`len(data)`）；媒体池**磁盘占用**不出指标（目录扫描贵） |

## 6. 与 `/api/usage` 的口径边界

`/metrics` 是**进程账**（重启归零，配 `wing_process_start_time_seconds` 识别重置）；
`/api/usage` 是**全库持久账**（audit 表，跨进程、按本地日历日）。两者天然不等：
进程重启丢计数；DB 降级时 audit 静默丢行而 counter 不受影响；自动压缩与压缩调用
token 不进 audit；工具短路 / 中断合成不写 audit_tool_call。**不要互相对账**。

## 7. 测试面

- 单测：`test_telemetry_registry.py`（名字/label 闸门、并发自增、基数护栏）、
  `test_telemetry_exposition.py`（golden 文本：转义 / +Inf 累积 / 溢出桶 / 声明序）、
  `test_telemetry_events.py`（注入 registry 的 recorder 分支）、
  `test_gateway_metrics_route.py`（200/404/401/403/setup mode）。
- probe：`scenarios/test_metrics.py` 经真网关 + 假 Provider 驱动后刮 `/metrics`；
  `wing_probe/metrics_text.py` 是**独立的** text 0.0.4 解析器（probe 禁 import
  wing），反验渲染器格式。

## 8. 边界与将来

- **单进程**：uvicorn 无 workers；counter 不带进程维度，将来多 worker 聚合是
  外部的事（每 worker 一个 target，`sum by (...)`）。真要多进程聚合时替换面 =
  `registry.py` + `exposition.py` 两个文件，埋点零改动。
- **增量加指标**：按 §4 三选一，声明在所属包；新 component/kind = errors.py
  表里加一行 + 错误分支加一行。label 白名单只有「配置枚举 / 代码字面量 /
  协议注册表成员」三类，review 时拦。
- 不做：OpenMetrics 协商、gzip、`_created` 序列、per-session / per-client 维度、
  WING_HOME 目录字节规模（扫盘贵；盘满由 statvfs 回答）、磁盘会话总数 gauge
  （将来可加后台 job 刷新，不进 scrape）。