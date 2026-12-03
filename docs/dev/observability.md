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

- **采集成本**：计数挂在事实或终结事件、已有错误分支及低频生命周期路径上。
  状态读数在 scrape 时获取。已有序列的微基准中，持锁字典自增约 67 ns，公开单标签
  自增约 193 ns。热路径采集例外限于下列两处：
  ① `EventBus.emit` 的带标签计数 + 扇出计时约 372 ns/事件，20k 事件/s 约占单核 0.74%。
  ② WS 出网的帧/字节计数 + 投递计时约 424 ns/帧·客户端，40k 帧·客户端/s 约占单核 1.7%。
  微基准使用 macOS arm64 / CPython 3.12，预建序列，每项 40 万次 × 7 取中位数，
  两个组合均含两次时钟读取。数字衡量指标原语开销，完整路径还包含路由、序列化与投递。
  `MetricsRecorder` 只处理终结及已接受输入等事实，流式 delta 只由 EventBus 入口计数。
- **基数红线**：label 取值必须有界——只允许「代码字面量 / 协议枚举 / 配置声明」
  三类来源。session_id / client_id / 路径 / 用户输入 / 异常原文一律不做 label。
  registry 内置护栏：每 family 512 series 上限，超限丢弃新序列并计
  `wing_metrics_series_dropped_total{family}`（加错 label 的代价是丢序列 + 显眼
  日志，不是内存爆）。
- **scrape 路径三禁**：不读 SQLite（`get_database()` 会懒打开，最坏在事件循环
  线程冻 2 s+）、不扫盘（`list_summaries` / `du` 随历史线性恶化）、不 await。
  历史用量走 `GET /api/usage`（audit 账本），这里只有**进程内、自本次启动**的计数。
  `stat` 和 `statvfs` 在事件循环上同步执行，在本地文件系统上通常为微秒级。与 store 的同步 I/O
  假设一致，部署时应将 `WING_HOME` 放在本地盘。挂死的网络挂载会阻塞抓取。
- **降级可见**：setup mode 下的抓取入口和采集回调均不得访问 `server.runtime`。
  依赖 runtime 的回调先查 `in_setup_mode`。回调返回 `None` 时，对应样本缺席，错误计数保持原值。
  采集回调调用、迭代或样本校验失败时，该回调本次全部序列缺席。
  `wing_metrics_collector_errors_total{collector}` 在同一次抓取计一次，其他家族继续输出。

## 2. 端点行为

响应格式、暴露开关、鉴权与抓取配置见 [HTTP API 的 Metrics 端点](http-api.md#metrics)。

## 3. 包结构与分层

```
wing/telemetry/            L2 · registry/exposition/process/errors 只依赖标准库
├── registry.py            Counter / Gauge / Histogram / Registry + 进程单例 registry
├── exposition.py          render(registry) -> str（text 0.0.4 的唯一实现）
├── events.py              MetricsRecorder（EventBus 单订阅者）+ install/uninstall
├── errors.py              wing_errors_total{component,kind} 的封闭词表 + record_error()
├── usage.py               Provider token 增量值域校验
└── process.py             进程与主机读取器（CPU / 峰值 RSS / fd / 线程 /
                           loadavg / 内存 / swap / 磁盘；平台差异收敛于此）
wing/gateway/metrics.py    L4 · 网关/进程 gauge 声明 + 抓取请求绑定状态源
                           + 纯 ASGI HTTP 计时中间件 + event loop lag 采样器
wing/gateway/routes/metrics.py   GET /metrics
```

- `wing/metrics/`（L3）是**用量统计的业务查询层**（读 `audit_*`，服务
  `/api/usage`），与本体系无关——两个包互指 docstring，别走错门。
- `telemetry.events` 订阅同层 `event_bus`、读取 `event`，并使用下层 `schema` 与
  `common.with_retry`。LLM 分类在此使用 `httpx.TransportError`。
  `registry / exposition / process / errors` 的依赖限于标准库与包内模块。
- `telemetry/__init__.py` 保持轻量。`WingRuntime` 显式装配事件记录器和重试观测。

## 4. 指标接入方式

| 方式 | 形态 | 成本 | 例 |
|---|---|---|---|
| A · 事件订阅 | 在 `telemetry/events.py` 的 `MetricsRecorder` 登记事件白名单与分派 | 白名单外早退，命中后执行对应记录逻辑 | turns / llm / tool / ask |
| B · 状态读取 | `registry.gauge(..., read=回调)` 或 `registry.counter(..., read=回调)`。带标签的多行 gauge 用 `collect=` | 每 scrape 求值，采集侧零开销 | 会话数 / WS 连接 / fd / uptime |
| C · 低频路径埋点 | 在所属包声明指标，在实际发生处调用 `inc()` / `observe()` / `record_error()` | 只在对应路径执行 | 逐出 / 降级 / 回收 / 压缩 |

指标在模块级或构造期声明即注册。绝对值断言用独立的 `Registry()`，可经
`MetricsRecorder(identity=..., registry=...)` 注入。`Registry.reset()` 原位清空已存样本，保留指标声明与回调。
共享单例的测试用差量断言。模块级指标持有已注册的对象引用，故共享实例须保持稳定。

推送型标量（Counter / Gauge）的整数更新在进程内精确累加；累计超出 float64
转换范围时，抓取按符号投影为 `+Inf` / `-Inf`（内部累计保留精确值，后续更新
仍基于它），整页抓取不受影响。

### 错误分类（`wing_errors_total`）

封闭词表在 `telemetry/errors.py`（component × kind，全部代码字面量）；
`record_error(component, kind)` 查表校验，表外组合丢弃 + 一次性 WARN。
它只回答「怎么坏的」，**不承载成功率**——比率用专用族
（`wing_tool_calls_total{outcome}` / `wing_turns_total{subtype}`），两者不可相加。

LLM 失败单独成族（`wing_llm_errors_total{class}` / `wing_llm_retries_total{stage}`）：
未收到非零 usage 就失败的调用可以只见于重试和最终错误指标。分类优先使用抛出点的
`error_class`，随后按 HTTP 状态码或异常类型分类。具名异常带类属性，三处裸
`TimeoutError`（响应头 / 总时长 / 流停滞）在 raise 处打实例标记；
`common/with_retry.py` 经可注入 observer（`set_retry_observer`，L0 不 import
telemetry）报告「退避前失败」与「最终失败」，由 `telemetry/events.py` 装配。
传输层负责记录其最终错误，生成重试层只记录最终的 `invalid_generation`，避免两层重复计数。

## 5. 指标清单（v1）

命名：`wing_` 前缀；counter 以 `_total` 结尾；单位后缀 `_seconds` / `_bytes`。
完整 HELP 文本以代码为准，这里给口径与坑。

### 业务（事件订阅，零埋点）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_turns_total` | counter `subtype`(success/error_during_execution/error_max_turns) | 按携带回合结果的 `done` 事件计收口 |
| `wing_interrupts_total` | counter | 单独计 `interrupted` 事件 |
| `wing_turn_duration_seconds` | histogram | 已提交输入批的回合耗时，从提交到 `done` 发布前，不含 inbox 排队。缺少提交时间时无样本 |
| `wing_llm_rounds_per_turn` | histogram | 回合内 ReAct 轮数（`num_turns`；代码里 turn 一词两义，指标名拆开） |
| `wing_user_messages_total` | counter | 被接受的输入条数（含唤醒信封），与 `audit_user_message` 同源 |
| `wing_llm_calls_total` | counter `provider,model` | ReAct 的非零 usage 帧数（prompt 或 completion 非零）。上游重复报告或传输重试重放时可多计。压缩另行统计 |
| `wing_llm_tokens_total` | counter `provider,model,kind`(prompt/completion/cached) | prompt 是每次调用重发的整窗；cached ⊂ prompt，**跨 kind 求和无意义** |
| `wing_llm_duration_seconds` | histogram `provider,model` | 从该次 ReAct LLM 调用开始到发出 usage 事件，包含此前的传输重试与退避，时长为正才采样 |
| `wing_llm_first_chunk_seconds` | histogram `provider,model` | 取非零 usage 帧所带时延。流式取截至该帧识别到的首个生成内容（含 OpenAI 首个工具片段、Anthropic 工具或 redacted thinking 块起点），当时尚未识别到生成内容则取响应头时延。非流式取请求耗时 |
| `wing_llm_stop_reasons_total` | counter `reason`(白名单+other) | 取已完成且报告非零 usage 的最终传输尝试的终止原因。`length` / `max_tokens` 的占比反映截断 |
| `wing_cache_verdicts_total` | counter `verdict`(6+空串跳过) | 与缓存账本同源同刻（`llm_call_metrics` 直播字段），不查 SQL |
| `wing_llm_cache_expected_tokens_total` | counter | 累加事件中的理论可命中 token 数（`cache_expected_tokens`，缺席时跳过，无 provider/model 维度）。分叉归因见 `wing_cache_verdicts_total`，命中率与分叉明细见缓存账本 |
| `wing_tool_calls_total` | counter `tool`(内置9+other),`outcome`(ok/error/not_executed) | 远程工具名宿主自选、未知工具名是模型幻觉 → 白名单外一律 `other`；`not_executed` = duration_ms 为 None（短路/中断合成），与 audit 不写行同口径 |
| `wing_tool_duration_seconds` | histogram `tool` | 只采真实执行；并行工具各自记（会重叠） |
| `wing_asks_settled_total` | counter `state`(4) | `expired` = 无人值守信号（feedback 超时 6000 s） |
| `wing_asks_open` | gauge | 在挂 ask 总数（内存遍历） |

带 `provider,model` 的四个 LLM 指标族共用一套身份投影。provider 取当前配置已声明的名称，
model 取该 provider 已声明的 id 或调用名。未声明的维度归入 `other`。
判定在记录事件时读取当前声明。已累计序列及其占用的配额跨热重载保留到进程结束。

成功轮次中，每次调用正常完成且只报告一帧有效 usage 时，`TurnResultEvent.usage` 与
`wing_llm_tokens_total` 在进程内累计相同的用量，前提是指标序列有配额。抓取差值的精度受 float64 投影约束。
如果某次尝试在 usage 帧之后传输失败，`wing_llm_tokens_total` 仍接收该帧的有效增量，
`TurnResultEvent.usage` 只累计返回给回合的用量。

### 上下文压缩

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_compactions_total` | counter `mode`(auto/manual),`outcome`(applied/failed/discarded) | `applied` 是压缩结果已换入。自动任务异常、手动端点超时或未处理异常记 `failed`。自动压缩已生成的 pending 结果被清除时记 `discarded` |
| `wing_compaction_duration_seconds` | histogram `mode` | 压缩调用耗时，包括异常和取消路径 |
| `wing_compaction_tokens_total` | counter `mode,kind`(prompt/completion) | 压缩调用自身报告的 token 成本。手动 `compact_done` 事件的 `original_tokens` / `compressed_tokens` 同样取调用的 prompt / completion 用量 |

`wing_llm_tokens_total` 和 `wing_compaction_tokens_total` 的单帧增量限于 `(0, 2**53]` 内的整数，
这是 float64 能连续精确表示正整数的范围。零用量跳过，超出值域的非零用量跳过并记 WARN。
两个指标在进程内以整数精确累加。抓取时将累计值投影为 float64，无法精确表示的样本按线格式
精度舍入，内部累计保留精确值。

### LLM 失败面（抛出点标记 + with_retry observer）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_llm_errors_total` | counter `class`(12) | 重试耗尽 / 不可重试的最终失败；class ∈ http_429/http_5xx/http_4xx/header_timeout/total_timeout/stream_idle/stream_error/connect/invalid_generation/closed/timeout/other |
| `wing_llm_retries_total` | counter `stage`(transport/generation) | 每次触发退避的失败，含后续自愈的调用 |

`timeout` 覆盖未标记的 `TimeoutError` 与 httpx 层超时，包括连接池耗尽时等待连接的超时。
`stream_error` 记录 Anthropic 显式的 SSE 错误。OpenAI 兼容路径忽略流内 `error` 帧，
继续按已累计内容做生成校验。生成校验最终失败时计 `invalid_generation`。

### 网关与网络

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_http_requests_total` | counter `method,route,status` | 纯 ASGI 中间件。`method` 取标准方法或 `other`，`route` 取路由模板，未解析时为 `unmatched`（含路由前的短路响应）。未捕获异常计 500，跳过 `/metrics` 请求 |
| `wing_http_request_duration_seconds` | histogram `route` | `/api/health` 不进直方图（CLI 轮询噪声） |
| `wing_auth_rejections_total` | counter `reason`(5) | missing_key/invalid_key/role_forbidden/setup_non_loopback/setup_non_loopback_bind |
| `wing_gateway_ws_clients` | gauge | 已登记的 `/ws` 连接数，含只执行工具的 `tool_runtime` 连接 |
| `wing_ws_send_backlog_bytes` / `wing_ws_send_backlog_max_bytes` | gauge | 慢客户端积压总量 / 单连接最大（128 MiB 回收阈值的先行信号）。**per-client 不出 label**（client_id 客户端自选、基数红线）——sum + max 两条就是「有没有慢客户端 / 有多慢」的答案 |
| `wing_ws_clients_recycled_total` | counter `reason`(3) | **统一归因**：backlog_exceeded（积压到顶）/ write_timeout（send 超时）/ send_failed（send 异常）；枚举在调用点钉死，异常原文不进 label |
| `wing_ws_outbound_bytes_total` / `wing_ws_outbound_frames_total` | counter | 经 `_send_text` 成功写出的事件和会话列表推送帧与 UTF-8 字节数，按客户端累加。直发握手、错误、远程工具请求和 `/ws/term` 流量均在此口径之外 |
| `wing_ws_events_chunked_total` | counter | 超 8 MiB 软上限被 `_chunk` 切分的大事件数（`build_frames` 产出 >1 帧的两处调用点）；与 `frame_oversized`（16 MiB 硬上限丢弃，切分 bug 的安全网）是两件事 |
| `wing_ws_delivery_seconds` | histogram | 每事件、每客户端的成功投递时延，从 `_schedule_send` 调度到 `_send_event` 写完全部帧，包含排队、sender 锁等待与写入 |
| `wing_remote_tool_hosts` | gauge | 在线远程工具宿主数 |

帧/字节计数与投递计时共用 §1 的热路径预算。分片事件写出多帧，整次成功投递只记录一个时延样本。

### EventBus

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_event_bus_events_total` | counter `type`（`EVENT_TYPES` 成员及 `other`） | `rate()` = 每秒事件数（capacity 的核心读数）；在 `EventBus.emit` 入口计，**含流式 delta**——这是 choke point 计数，不是订阅分派 |
| `wing_event_bus_fanout_seconds` | histogram | emit 内订阅者循环的总耗时（含网关 `wire_dump` + `json.dumps` 序列化）；桶 0.1ms~1s；「扇出变慢」= 某订阅者或序列化变贵 |
| `wing_event_bus_subscribers` | gauge | 全局 EventBus 的订阅回调数 |
| `wing_event_bus_subscriber_errors_total` | counter | 订阅回调抛出且由 EventBus 捕获的异常次数 |

指标归 `event_bus.py` 声明。采集开销见 §1。

### 会话生命周期（罕见路径埋点 + 内存读）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_sessions_live` | gauge `status`(idle/working/waiting) | 已水合会话按状态分裂。**inactive 不出 gauge**：不在内存的会话要数只能扫盘（`list_summaries` ms 级/会话，scrape 三禁）；「磁盘上有多少」将来可加后台 job 刷新的 gauge，不进 scrape |
| `wing_sessions_evicted_total` | counter `reason`(idle/released/archived/other) | 与 hydrations 同量级 = TTL 与前端拉锯 |
| `wing_sessions_archived_total` | counter `trigger`(manual/auto) | 成功移入归档的会话数，按手动与自动触发区分 |
| `wing_session_hydrations_total` / `wing_session_hydration_seconds` | counter / histogram | resume 真实水合（早退不算）；时长从加载 metadata 到会话注册，含 history 加载与 ContextManager 构造。WS 快照传输走独立投递指标 |
| `wing_wake_deliveries_total` | counter `kind`(session/timer),`outcome`(delivered/failed) | 唤醒投递 |
| `wing_wake_held_total` | counter | 一次 `done` 被静息判据押住时计一次 |

### 错误与降级状态位

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_errors_total` | counter `component,kind` | 封闭词表中记录的错误次数 |
| `wing_gateway_setup_mode` | gauge | `1` 表示网关在 setup mode，正常时为 `0` |
| `wing_db_ready` | gauge | `1` 表示进程 DB 已就绪。读取模块状态，无懒打开 |

`wing_errors_total` 的 `component` 与 `kind` 组合如下：
tool（error/exception/invalid_args/unknown_tool/remote_unavailable/remote_send_failed/remote_timeout）、
worker（undead/died/turn_crash）、store（write_uncertain/sealed_drop/aux_corrupt）、
db（degraded/busy/write_failed）、wake（write_lost/dispatch_failed）、ws（invalid_frame/frame_oversized）。

状态位与错误 counter 一起看，分别回答当前状态和累计故障。

### 进程与运行时（scrape 现采，纯标准库）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_build_info` | gauge `version,commit` | 恒 1，join 版本用 |
| `wing_gateway_uptime_seconds` / `wing_process_start_time_seconds` | gauge | 网关运行时长 / 网关启动的 Unix 时间（识别计数重置） |
| `wing_process_cpu_seconds_total` | counter | `getrusage` 累计用户态加内核态 CPU 时间，`rate()` 出核数 |
| `wing_process_resident_memory_peak_bytes` | gauge | 峰值 RSS（`ru_maxrss`，Linux KiB / macOS bytes 统一换算为 bytes） |
| `wing_process_open_fds` / `wing_process_max_fds` | gauge | `/proc/self/fd`（Linux）或 `/dev/fd`（macOS）条目数减去枚举用 fd / 软上限（无限制时缺席） |
| `wing_process_threads` | gauge | `threading.active_count()`，活跃 Python 线程数 |
| `wing_event_loop_lag_seconds` / `wing_event_loop_lag_max_seconds` | gauge | 1 Hz 心跳的最近漂移 / 自上次抓取以来的最大漂移（读取后清零） |
| `wing_provider_inflight` | gauge `provider` | 池中 provider 的在飞 LLM 调用数，含退避期与热重载后仍在退场的实例 |
| `wing_background_job_failures_total` | counter `job` | 周期任务回调异常次数 |
| `wing_background_job_duration_seconds` | gauge `job` | 最近一次运行耗时，涵盖成功和失败 |
| `wing_background_job_last_success_timestamp_seconds` | gauge `job` | 最近一次成功的 Unix 时间。首次成功前无样本 |
| `wing_db_size_bytes` | gauge | `wing.db` 与 WAL 中普通文件的字节数（`stat`）。主文件缺席时省略样本 |
| `wing_terminals` | gauge | 在册终端数（含已退出但尚未关闭的终端，上限 8） |
| `wing_metrics_scrape_duration_seconds` | gauge | 上一次抓取的渲染耗时，首次抓取时无样本 |
| `wing_metrics_series_dropped_total` | counter `family` | 指标家族达到序列上限后的丢弃次数 |
| `wing_metrics_collector_errors_total` | counter `collector` | 采集回调失败次数。每次失败计一次，该回调本次全部序列缺席 |

周期任务的 `job` 取 `session-eviction` / `session-archive` / `session-catalog`。

### 主机与磁盘（scrape 现采，macOS 与 Linux）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_host_loadavg` | gauge `period`(1m/5m/15m) | `os.getloadavg()`，与进程 CPU 对照看整机负载 |
| `wing_host_memory_total_bytes` / `wing_host_memory_available_bytes` | gauge | Linux 读 `/proc/meminfo` 的 MemTotal / MemAvailable。macOS 用 `sysctlbyname("hw.memsize")` 读取总量，可用量样本缺席 |
| `wing_host_swap_total_bytes` / `wing_host_swap_used_bytes` | gauge | Linux 用 `/proc/meminfo` 的 SwapTotal / SwapFree 换算。macOS 用 `sysctlbyname("vm.swapusage")`（`xsw_usage`） |
| `wing_home_disk_total_bytes` / `wing_home_disk_free_bytes` | gauge | `os.statvfs(WING_HOME)` 的 `f_frsize × f_blocks` / `f_frsize × f_bavail`，用于观察网关所在文件系统的剩余空间 |

macOS 的 `sysctlbyname` 经 ctypes 调用，无子进程。内存或 swap reader 返回 `None` 时，
整组样本缺席。reader 抛出异常时，共享本次读结果的每个指标家族各记一次 collector 错误。
文件系统余量由 `statvfs` 提供，数据库文件增长看 `wing_db_size_bytes`。

### 持久化与媒体（文件后端写路径埋点）

| 指标 | 类型 / labels | 口径 |
|---|---|---|
| `wing_store_append_seconds` | histogram | 文件后端 `FileMessageLog.append` 成功提交一批记录的耗时，含序列化与 `fsync`。`persist=false` 的流式 delta 不落盘 |
| `wing_store_written_bytes_total` | counter | 成功提交的 history 批次的 UTF-8 字节数（含换行）；`rate()` = 持久化写吞吐 |
| `wing_media_uploads_total` / `wing_media_upload_bytes_total` | counter | 媒体（图片）上传次数与字节数（`upload_session_media` 成功路径，`len(data)`）；媒体池**磁盘占用**不出指标（目录扫描贵） |

## 6. 与 `/api/usage` 的口径边界

`/metrics` 是**进程账**（重启归零，配 `wing_process_start_time_seconds` 识别重置）；
`/api/usage` 是**全库持久账**（audit 表，跨进程、按本地日历日）。两者天然不等：
进程重启会重置计数，DB 降级会影响审计写入。`/api/usage` 的模型 token 排除自动和手动压缩，
详见[用量度量](usage.md#3-10-个度量与可归因性)。`wing_compaction_tokens_total` 记录两种压缩的进程内调用成本，
有会话归属的手动压缩完成事件另写 `audit_compaction`。工具短路与中断合成计入 Prometheus 的
`not_executed`，审计只记录有执行时长的工具结果。

## 7. 测试面

- 单测：`test_telemetry_registry.py`（名字/label 闸门、并发自增、基数护栏）、
  `test_telemetry_exposition.py`（golden 文本：转义 / +Inf 累积 / 溢出桶 / 声明序）、
  `test_telemetry_events.py`（注入 registry 的 recorder 分支）、
  `test_telemetry_process.py`（进程和主机读数）、
  `test_gateway_metrics_route.py`（200/404/401/403/setup mode）、
  `test_metrics_instrumentation.py`（各域采集点）。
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

## 9. Grafana 仪表盘

[`observability-dashboard.json`](observability-dashboard.json) 是 Grafana Classic JSON。
单页按 Overview、LLM、Turns · Tools · Ask、Gateway · WebSocket、EventBus、Sessions、
Process · Host、Persistence · Media、Self-monitoring 九个展开的 `row` 分区组织。
Wing App 的 `observe.html` 使用同一个仪表盘的仓内副本，副本说明记录主仓路径与提交。

1. 在 Prometheus 中配置网关 `/metrics` 抓取。建议间隔 15 秒，以便短窗口的 `rate()` 有多个样本。保留 `honor_labels: false`（Prometheus 默认值），后台任务自己的 `job` 在查询中对应 `exported_job`。
2. 在 Grafana 的 **Connections → Data sources** 配置该 Prometheus，并设为默认数据源。
3. 打开 **Dashboards → New → Import**，上传 JSON 并确认导入。默认范围为最近 15 分钟。

共用子集使用 schemaVersion 41、浏览器时区、共享十字线和 24 列布局。`row` 在顶层展开，
`stat` 用 instant，`timeseries` 用 range，图例表显示 Last 与 Max。图例模板仅插值 `{{label}}`。
使用绝对阈值，可为时序配置虚线与区域。数据源由 Grafana 的默认配置或 Wing App 页内连接栏指定。
子集省略变量、transformations、overrides 和 links。

计数器用 `rate(…[$__rate_interval])`，可按标签聚合，或用固定字面量选择标签。
直方图从 `_bucket` 经 `histogram_quantile(0.95, …)` 求 p95。Gauge 可直读或用 `sum`、`sum by`
聚合，后台任务用 `time() - gauge` 显示距上次成功的时间。比率只在分母大于零时显示，
并在分子缺席时用零补齐。`rate()` 分别外推分子和分母，新序列出现时估算值可能短暂超过 100%。
会话逐出任务的默认间隔为 300 秒，面板以此为参考线。归档和目录任务的默认周期是一天。
Grafana 按数据源抓取间隔展开 `$__rate_interval`，Wing App 按
`max(4 × 查询步长, 60 秒)` 展开。

Wing App 页头使用 `wing_build_info`、`wing_gateway_uptime_seconds` 和
`wing_process_start_time_seconds` 显示版本、提交、运行时长和启动时间。
其余指标均出现在面板中，网关运行时长同时保留时序图。macOS 不暴露主机可用内存样本，
其他按事件写入的指标在没有观测到对应事件时也可能显示空白。
