# 网关进程与 Go 运行时指标

用 `GET /metrics` 抓取单个网关的 Prometheus 0.0.4 文本。`gateway.metrics.enabled` 默认开启，正常运行时关闭后，已授权的请求返回 404。开启 `gateway.auth.enabled` 时使用管理员密钥，缺失或无效返回 401，`tool_runtime` 密钥返回 403。可通过 `Authorization: Bearer …` 请求头传入密钥。setup 模式仅在网关绑定回环且请求来自回环时允许访问。

下表中的 gauge 表示采样时的值，counter 从进程启动累计，重启后重新计数。计数以 float64 输出，超过 2^53 时可能无法分辨相邻整数。结合 `wing_process_start_time_seconds` 和 `wing_build_info` 排查重启、版本差异。下列读数覆盖整个网关，包含后台工作和抓取本身。回合、模型、工具等业务指标仍由各自的事件驱动，`/api/usage` 另有持久化用量账本。

## 进程内存与 Go 堆

先看当前 RSS 是否持续增长，再对照多次 GC 后的存活堆和分配速率。高分配速率可能来自大量短命对象。即使 Go 已回收对象，内存也可能留待复用，RSS 还包含代码、栈和堆外映射。

| 指标 | 类型和单位 | 读数含义 |
| --- | --- | --- |
| `wing_process_resident_memory_bytes` | gauge，字节 | 当前常驻内存。Linux 读取 `/proc/self/statm` 的 resident 页数乘系统页大小，macOS 通过 `PROC_PIDTASKINFO` 读取 `pti_resident_size` 字节值 |
| `wing_process_resident_memory_peak_bytes` | gauge，字节 | 操作系统记录的进程常驻内存峰值。`getrusage` 的 `ru_maxrss` 在 Linux 从 KiB 转字节，在 macOS 直接取字节 |
| `wing_go_heap_live_bytes` | gauge，字节 | 上次 GC 标记的存活堆，首次标记前可为零 |
| `wing_go_heap_objects_bytes` | gauge，字节 | 当前堆对象占用，包括尚未清扫的死对象 |
| `wing_go_heap_objects` | gauge，个 | 当前堆对象数量，同样包括未清扫对象 |
| `wing_go_heap_goal_bytes` | gauge，字节 | 本轮 GC 结束时的目标堆大小，不能据此推断进程内存上限。`GOGC=off` 且 `GOMEMLIMIT=off` 时目标值极大，不宜用于告警。设置有限的 `GOMEMLIMIT` 后，内存软限仍会影响目标。观察实际堆占用可用 `wing_go_heap_objects_bytes` |
| `wing_go_heap_released_bytes` | gauge，字节 | 当前已归还给操作系统且仍有地址映射的空闲堆空间，可随复用下降 |
| `wing_go_heap_allocated_bytes_total` | counter，字节 | 程序累计分配到堆的字节数 |
| `wing_go_heap_freed_bytes_total` | counter，字节 | GC 累计释放的堆对象字节数 |
| `wing_go_gc_cycles_total` | counter，次 | 已完成的 GC 周期，包括强制触发的周期 |
| `wing_go_goroutines` | gauge，个 | 当前存活的 goroutine 数量，含运行时的系统 goroutine |
| `wing_go_gomaxprocs` | gauge，个 | 当前 GOMAXPROCS，即可同时执行用户 Go 代码的操作系统线程上限 |

Linux 的 `statm` 为快速近似读数。当前值与峰值来自不同的系统调用，采样时点和内核统计口径有差异，不能要求每次抓取都满足当前值小于等于峰值。比较跨平台数据时还要考虑操作系统的记账差异。

## GC 暂停和调度等待

每组有一个总次数 counter 和一个按 `ge_seconds` 分组的 counter。后者统计单次时长**大于等于**相应阈值的次数，抓取不会清零。

| 总次数 | 达到阈值的次数 | Go `runtime/metrics` 来源与口径 |
| --- | --- | --- |
| `wing_go_gc_pauses_total` | `wing_go_gc_pauses_at_least_total` | `/sched/pauses/total/gc:seconds`，一次 GC 相关的全局暂停从决定暂停到恢复运行，包括等线程停下的时间。一个 GC 周期可有多次暂停 |
| `wing_go_sched_latency_samples_total` | `wing_go_sched_latency_samples_at_least_total` | `/sched/latencies:seconds`，goroutine 从可运行到实际运行的等待时间样本。运行时会抽样，不能从中推出请求数或请求延迟 |

固定的 `ge_seconds` 标签值以秒表示，依次为 `0.000016384`、`0.000131072`、`0.001048576`、`0.01048576`、`0.100663296`。它们是 Go 原生分桶的左边界。每个阈值的计数等于从该边界起所有不相交桶的计数之和，阈值越高计数越小或相等。同一次观察可命中多个阈值，不能把五条序列相加。这里没有 `le` 桶或精确时长和，不能用 `histogram_quantile` 求分位数，也不能据此计算平均时长。

## PromQL 示例

每个表达式按实例计算。窗口应覆盖多次抓取，跨实例汇总时先对各实例的 counter 求 `rate` 或 `increase`。`increase` 会外推到窗口边界，结果可能是小数。

网关重启后若复用相同的抓取标签，新进程的计数在首次抓取时可能已追上旧值。Prometheus 看不到计数下降，任何 counter 的 `rate` 或 `increase` 都可能在跨重启的窗口内失真。可用 `wing_process_start_time_seconds` 的变化识别这类窗口。

当前 RSS（MiB）和近五分钟平均分配速率（MiB/s）分别用以下查询。

```promql
wing_process_resident_memory_bytes / 1024 / 1024
```

```promql
rate(wing_go_heap_allocated_bytes_total[5m]) / 1024 / 1024
```

估算近五分钟内持续至少 1.048576 毫秒的 GC 暂停占比。选择一个精确阈值，除法只忽略 `ge_seconds` 标签。

```promql
(
  increase(wing_go_gc_pauses_at_least_total{ge_seconds="0.001048576"}[5m])
    / ignoring (ge_seconds) (increase(wing_go_gc_pauses_total[5m]) > 0)
)
and (changes(wing_process_start_time_seconds[5m]) == 0)
and (count_over_time(wing_process_start_time_seconds[5m]) == count_over_time(wing_go_gc_pauses_total[5m]))
```

窗口内启动时间有变化、没有启动时间样本，或启动时间与暂停总次数两条序列的样本数不一致时，该实例不返回结果。核对样本数可防止仅凭重启后的启动时间样本误判整个窗口。任一计数不足两个样本或暂停总次数未增加时也无结果。有暂停但都未达到阈值时，占比为零。

近五分钟内等待至少 10.48576 毫秒的调度样本数估计值。

```promql
increase(wing_go_sched_latency_samples_at_least_total{ge_seconds="0.01048576"}[5m])
```

## 缺值与开销

运行时读数或当前 RSS 采集失败时，网关省略受影响的样本，每次抓取按受影响的指标族各递增一次 `wing_metrics_collector_errors_total{collector="…"}`。分布损坏时，总次数和阈值计数都缺失。若分布完整但某个阈值无法精确对应原生桶边界，保留总次数，省略该分布的全部阈值序列。

遇到缺值，先确认目标可抓取，再检查版本、采集错误和操作系统权限，例如 Linux 的 `/proc/self/statm` 是否可读、macOS 是否允许查询进程信息。不要用零填补缺失数据。以下查询列出本进程启动后曾经报错的相关采集项，正常时可能没有序列。

```promql
wing_metrics_collector_errors_total{collector=~"wing_go_.*|wing_process_resident_memory_bytes"} > 0
```

每次抓取额外调用一次 `runtime/metrics.Read` 批量读取 12 项数据，计算阈值计数，并向操作系统查询一次当前 RSS。全部可用时多传输 23 条样本，其中两个分布各占 6 条。采集不启动常驻任务，不强制 GC，也不抓取全栈。渲染器另行改进了 HELP 和标签文本的转义，减少临时分配。评估开销时应把这部分节省与新增采集、渲染和传输的成本分开。

`wing_metrics_scrape_duration_seconds` 记录上一次完成的采集和文本渲染耗时，首次抓取时尚无样本。它包含读取业务状态的时间，排除网络传输。并发或频繁抓取会消耗 CPU 和内存，可结合该值和 Prometheus 的 `scrape_duration_seconds` 选择抓取间隔。

## 从旧面板迁移

- **仅退役 `wing_event_bus_subscriber_errors_total`**。Wing 0.10.0 的 Python EventBus 在订阅回调抛出异常时计数。Go 网关没有这个异常来源，之前仅输出 HELP 和 TYPE。删除依赖该声明的检查和旧告警。若要观察事件 WebSocket 发送失败，可单独关注 `wing_ws_clients_recycled_total{reason="send_failed"}`，两者统计不同事件，历史曲线不能拼接。
- **保留心跳和线程指标**。`wing_event_loop_lag_seconds` 记录 Go 定时心跳的最近延迟，`wing_event_loop_lag_max_seconds` 记录上次抓取以来的最大值，读取会重置该最大值。多个抓取方会分割观察窗口。`wing_event_loop_stall_dumps_total` 仍统计心跳延迟触发的转储。`wing_process_threads` 在 Linux 统计进程任务，在 macOS 取 Go 的线程创建记录数。沿用 Python 面板时应重新评估这些告警阈值。
- **升级期间按版本判断可用性**。保留峰值 RSS 曲线，另建当前 RSS 曲线。老版本没有新读数。按名称白名单采集时，加入上表中的指标并保留 `ge_seconds` 标签。`/metrics` 为独立文本端点，JSON API、WebSocket 消息和存量会话格式均不受影响。
