> 来源 `T/D/global/background/usage/global-disposition.md`，原件第 1–15 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# 架 B2.2 合流后消费阶段处置

产品 `8654b941fb813bc3cf752a667cfbe2bc90ed53e6`，直接父及本轮冻结 `577af613db231ad9c7f9c870487549c2d2e97de9`，独立设施 `baab38fef3321a7d2fb77548b02f389a52f1d5fc`。最初冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`，唯一 Python `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。

| 原编号 | 已验证事实与处置 | 直接证据 |
|---|---|---|
| 架 B2.2 Usage shape | 锁定 PY `gateway/routes/usage.py:42–75` 的 FastAPI `tree` 与 `Query(ge=1, le=MAX_LIMIT)` 在工作闭包前做参数形状校验。`usage.rs:50–80` 保持 422 和既有错误消息形状，即使同请求的 `group_by` 也非法，仍不借工位。 | `p/f/c-phase`、`p/f/c-degraded`、`original-phase`。 |
| 架 B2.2 Usage 语义 | `gateway/routes/usage.py:66–75,78–108` 发送 `_usage_response`，`runtime.py:525–551` 内先 `audit_recorder.flush()`，`metrics/report.py:74–96,121–158` 才把 group/scope/window 作为语义校验。返修 `routes.rs:195–243` 用一次真实共享执行覆盖 Audit 前缀、语义、健康 SQL/聚合或降级空报告。排队顺位由一个 Memory 工位释放后实际授予。请求配置在现有 request context 取快照，快照错误在工作体内、审计和语义后使用。 | tools `pu/eu` 与本轮 `p/f/c-phase`，最初冻结 `original-phase` 健康报告也提前。`p/f/c-degraded` 的 `wing.db` 路径实际为目录，空报告为零。 |
| 架 B2.2 Audit 真实失败优先 | PY `audit/recorder.py:89–96`、`audit/writer.py:83–96` 的前缀五秒超时，在语义 400 之前转公开 503。真实提交之后仍持 Audit writer 尾，另 SQLite 连接确认事实可见。锁定 PY 和返修健康有效/无效都是 503，直接冻结无效仍 400。三档 shape 都 422。释放后语义 400，正常报告 200/四条 user message。独立 Audit writer 及 witness 原端口保留。 | `p/f/c-audit`、`logs/audit-pressure.log`。 |
| 架 B2.2 取消、时间、编码 | 排队取消、返修活动 TCP 断连、Python 显式 ASGI task 取消分档。已计算 SQL 的物理尾未退出时，返修业务 503 或断连先离开，仍占工位，后继等释放；成功路径经 executor receipt 归还工位后才调既有本地 JSON 编码。PY `_usage_response` 中构造 schema，真实 ASGI JSON 字节出口随后可暂停，后续 Usage 继续。排队超过 5 秒后，释放能正常返回 200，Rust SQL 计时仍从实际提交开始。保留现有 SQL `OperationInterrupted`、progress handler 清理及真实查询超时。 | `p/f/c-active*`、`p/f/c-queue-time*`、`logs/related-final.log`。 |
| 架 B2.2 五周期回调 | PY `gateway/server.py:245,517–535` 的实际实例按 `background/__init__.py:49–61,64–75` 注册，`background/scheduler.py:96–115,168–203` 快照同批到期并顺序 await。冻结版五条同时出现真实 semaphore Pending，目录回填持实体 SQL 时 spill 提前被删除。PY 与返修在目录回填等回执时，其余四条尚未提交且 spill 仍在，独立公开 Memory 读可以前进。返修 `maintenance.rs:248–311` 单实例按 `catalog → compress → reclaim → spills → rollup` 结束一条再启动下一条。保留原阶段的各自工位接线、目录重试、rollup 通知、周期指标及独立请求路径。 | `p/f/c-periodic`。`p/c-periodic-single` 只释放 1 位，实体 gzip、过期 spill、实际 catalog、rollup built/用量、WS token 初始列表全通过，其余 19 个读保留物理占用。 |

五条默认执行闭包出处分别是 `runtime.py:553–559,561–567`，`background/db_reclaim.py:19–32`，`background/spill_retention.py:222–238`，以及 `runtime.py:569–581`。同一 Python 实例还注册逐出、自动归档、PTY、Trace。此次串行顺位限于五条已接线同域闭包，保留其它 Rust owner 调度。自动归档候选只有一段入池，明确接缝在 `session/manager.py:1375–1408`。Python scheduler 的停止在完成当前 due pass 后被观察，Rust 仍采用已有 stop token 终止后续周期回调并等待当前实体结果。返修保留现有 Rust 冷 rollup 通知以及 Python 对比中不存在的 Rust 五秒业务 SQL deadline，本轮校准其起点和回执边界。

全包与覆盖留给组合版。正常 WS provider 回合、真实审计、独立读、列表绑定、关停均在本轮公开场景对账。上轮 Dream WS 的 1011 原件独立保留，本轮组合没有用该路径作新的通过或失败归因。
