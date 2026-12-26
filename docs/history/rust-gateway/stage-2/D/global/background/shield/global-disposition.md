> 来源 `T/D/global/background/shield/global-disposition.md`，原件第 1–39 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# 架 B2.2 追加处置

产品 `c02276f0d2311afbff9ef439bc51afbf70c17317`，原提交和本次 Rust 冻结对照 `bb871c9a6be8d2fe5fbf10856c53ed923da22d3b`，最初冻结父 `44562e4b166291e3ea8d2415332e04e8a989cde8`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。

外部独立设施 `77391cab4e3e4a7b90c0b00d03dcd07e656a510a`。

## 架 B2.2 已接 Memory 和 Trace SQLite 读

锁定 `libs/core/wing/memory/sqlite.py:675–737` 的 `_read_cursor`、`_submit`、`_execute`。`_submit` 登记 task 后 shield，连 writer readiness 等待一并由已接 task 持有。读到默认 loop executor，写走独立 writer。`memory/service.py:275–287,303–307,326–333,413–418,472–477` 创建并维护 kernel 调用，真正的 10 秒 deadline 返回 504，同时取消外层 kernel 等待。`sqlite.py:704–707,777–785` 与 `runtime.py:340–343` 在正常关停排空已接 task 后关闭 writer。同步 writer join 的 Python `to_thread` 对应 Rust 已有异步 owner receipt。

Rust `services/memory/mod.rs:341–361,423–488,584–594` 在 Memory admission 之后由原 Memory task tracker 持有 readiness、共享队列、读 owner 和实体确认。Trace 游标读沿同一接线，Trace driver 负责 join。调用前已取消仍拒绝。工位交接时若原观察者已取消，独立 token 运行已接读；若观察者还在，向现有读端传子 token，保留在途 `SQLITE_INTERRUPT`、回滚和连接释放。活动取消不提早还工位。路由权限、写回执、公共错误和 SQL 事实沿原端口。

| 取消来源 | 锁定 PY | 原提交 | 返修 |
|---|---|---|---|
| TCP 真断连 | Uvicorn 标记 transport 丢失，普通 handler 没有读 `http.disconnect`，Memory、list、FILE、Usage 仍可执行。 | Memory、list、FILE、Usage 的路由 future 离开，排队作业跳过。 | Memory 读从实际共享队列继续，list、FILE、Usage 保留 Rust 路由撤销，FILE 无迟写。 |
| Memory 业务 deadline | 真 504，取消外核等待，已接读取保持排队。 | 真 504 后已接读取跳过。 | 真 504 后仍执行一次 SQLite，其他已占工位仍保持。 |
| 调用者任务撤销 | 原设施 `cancel-http` 调用 ASGI `Task.cancel()`。Memory shield，FILE 未开始的 future 真取消。 | Rust 已接 Memory 仍会因独立调用 token 取消而跳过。 | 真实读测试对 Memory admission 显式取消 token，拒绝新读，已接快照完成并排空。 |
| 活跃路由取消 | 普通 TCP 断连不取消 handler。主动 Task.cancel 能结束外层等待，运行的同步 worker 仍持有线程。 | Rust 可中断 SQLite，并等物理 owner 确认。 | 保留 `OperationInterrupted` 测试，不削弱对错误码与后继读的断言。FILE 确认盘写后仍持有到尾闸释放，Usage 真实读中断后 reader 可复用。 |
| 关停 | `/api/shutdown` 200 后仍等活跃与已接读。 | 真关闭等活跃读，但断连 Memory 队列已被丢弃。 | 公开 200 后，释放一个工位即执行已断连的实体读，排空后才退出。 |

锁定 Uvicorn `protocols/http/httptools_impl.py:115–130,465–466,570–576` 和 `h11_impl.py:108–123,531–532` 标记和投递断连，Memory GET `gateway/routes/memory.py:126–134` 不等待 ASGI receive。实际两端 TCP 撤销在 `*-shield-cross/{wire.jsonl,gateway.log}` 分别观测 transport-lost 和路由 future 离开。`*-shield-timeout` 区分业务 504，`*-shield-shutdown` 区分进程 ACK 和物理退出。R0 路径见 `r0-matrix` 和 `r0-services`。

## 架 B2.2 Maintenance 周期逐项

路径均以唯一 PY 提交的 `libs/core/wing/` 为根。作业 timer、周期重算、请求 notifier 和结果健康指标均在共享调用前后。

| 周期 | 真实 Python 闭包 | Rust 持有范围 |
|---|---|---|
| `spill-retention` | `background/spill_retention.py:222–238` 在循环取 wing-home，233 只送 `sweep_spills`，完成后处理失败计数 | `maintenance.rs:120–140` 仅 `Storage::sweep_spills` 实际文件作业到回执，结果日志在工位外。 |
| `db-reclaim` | `background/db_reclaim.py:19–32` 在线程取库并 `reclaim_free_pages`。`db/database.py:531–582,602–628` 包括探测、锁、VACUUM 和尾部 checkpoint | `maintenance.rs:143–161` 从主数据库端口排队和实际 SQL/文件统计直到回执，错误指标在工位外。真库 busy/cutback 断言保留。 |
| `session-catalog` | `background/session_catalog.py:29` → `runtime.py:553–559` → `session/manager.py:500–508` → `metrics/catalog.py:100–136`。查已知键、目录及 history 首行读取、写事务都是一个闭包，调度重算在外 | `maintenance.rs:182–200` 持有对应 DB/文件通路和一次写事务。Rust confirmed fork 枚举是同一候选来源核实，不进入 C metadata 或归档移动。 |
| `archive-compress` | `background/archive_compress.py:39` → `runtime.py:561–567` → `session/manager.py:510–526`。一个 worker 扫归档、压缩、校验，能力不符后端跳过 | `maintenance.rs:248–257` 到现有 session 后台 owner 的真实压缩回执。保留原鉴别、文件预算、停机和实体写。gzip 历史响应另有自己的执行器。 |
| `usage-rollup` | `background/usage_rollup.py:41` → `runtime.py:569–581` → `metrics/usage_rollup.py:166–204`。built 检查至建卷结果同一 worker | `ops/rollup.rs:128–164` 先取得 Rust 专用 cursor 顺序，再持工位覆盖 built 检查和实际 SQL 页至回执。cursor 等待、运转计时、失败指标在外。保留原 Rust 短事务、interrupt 与 cold fallback。 |

`session/reaper.py:59–67` 在循环执行逐出。`session/manager.py:1375–1408` 只有归档候选扫描入池，终检、归档 move 和批量通知回到循环。Rust C 的 `archive_stale` 是混合入口，未把整体包进共享工位，候选扫描精准切点仍属 C 接缝。terminal reap、metrics/heartbeat、关停 `flush_session_usage` 保持各自路径。此次未获得进一步 C 写权限。

## 架 B2.2 列表、FILE、Usage 交界

`gateway/routes/session.py:423–461,575–599,617–639` 和 `gateway/session_list.py:100–124` 表明普通列表扫描、初始快照、FILE 最终落盘才属于 default executor。读请求体、列表绑定与增量以及 FILE 协议校验在其外。`gateway/routes/usage.py:66–75,78–108` 健康和降级均在同一入口，实际 read/aggregate 占工位。Rust 保留审计前缀确认和 SQL 真实 5 秒业务 deadline，错误回执可以先返回，工位等实际 SQL 退出。该 SQLite deadline 区别于 Memory 10 秒和用户关闭 transport。真实可见错误有 Memory 正 ID 404、负 ID 400、已部署 reader 中断、Fleet OS errno 11 和恢复、普通网关 metrics EIO、Usage 持锁/聚合错误以及 FILE writer 持久确认。详情见 `ledger.md`。
