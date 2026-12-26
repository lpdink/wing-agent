> 来源 `T/D/global/background/usage/ledger.md`，原件第 1–21 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# 架 B2.2 Usage 增量证据台账

产品 `8654b941fb813bc3cf752a667cfbe2bc90ed53e6`，直接冻结 `577af613db231ad9c7f9c870487549c2d2e97de9`，外部设施 `baab38fef3321a7d2fb77548b02f389a52f1d5fc`。所有命令和可移植观察点在 GLOBAL-USAGE.md（`facility/GLOBAL-USAGE.md`）。`logs/delivery-elf.sha256` 绑定普通返修、两档独立观测、最初冻结与 R0。观察档从源码独立归档，产品对照为 `git archive 577af613...`，修后为同父归档加与 `8654b941...` 一致的增量，再加本设施 splice。`original-44562` 来自 tools `final/legacy/runtime/frozen`，准确哈希 `logs/original-44562.sha256`。

| 验收 | 路径和退出 | 对账 |
|---|---|---|
| 源证据 | `../../tools/final/{global-disposition.md,pu,eu,pp,ep3}` | `pu/eu` 原始 400 时点差异，`pp/ep3` 原实际共享工位与周期事实。设施从 `116da813…` 独立复制。 |
| 真健康与降级形状/语义 | `p-{phase,degraded}/`、`f-{phase,degraded}/`、`c-{phase,degraded}/`，全 0 | 真实默认执行器满载，422 提前，返修和 PY 在一位释放后 400，冻结 400 提前。健康 3 条 user message，降级真实空报告，排队取消无工作启动，返修两种报告一请求一工位。 |
| 原冻结和 R0 | `original-phase/`、`r0-matrix/`、`r0-services/`，全 0 | 44562 满载中健康 200、语义 400、shape 422 提前发送。R0 原 mixed 和 services 含真实 WS/files、Memory/Usage 与持锁。 |
| 真 Audit 超时优先级 | `p-audit/`、`f-audit/`、`c-audit/`，全 0 | 已提交实际行在另一 DB 连接可见，但 writer 尚未结算前缀，实际五秒等候。PY/修后非法语义均 503，直接冻结为 400。放闸后均 400 与有效 200。 |
| 活动取消、编码、排队计时 | `p/f-active-final/`、`c-active/`、`p/f-queue-time-final/`、`c-queue-time/`，全 0 | 真实 SQLite/worker 尾留工位，503 deadline / TCP 路由离开 / ASGI 主动取消独立标记。编码后出口闸内第二请求 200，恢复后两响应字节相同。排队期间先等真正 Memory 10 秒 504，Usage 仍待放行，证明已有五秒 SQL deadline 未从排队开始。 |
| 同时到期错误并发 | `p-periodic/`、`f-periodic/`、`c-periodic/`，全 0 | 同批实际五回调，冻结目录 SQL 尾被扣时其它周期工位已 grant、spill 已删除。PY/修后目录完成前其它共享回调不入队，公开用户请求独立前进。待目录后按注册顺序执行，过期文件、压缩原字节、重建 catalog、built 和四条真消息对账。 |
| 一工位与初始列表 | `p/c-periodic-single/`，全 0 | 有效 WS token，三活动 SID 与 generation 1，其余 19 工位仍占用，五回调真实事实完成。 |
| 普通产物 | `logs/stock-{wal,background,http}.log`，全 0 | 真外部 SQLite WAL 66 GET/40 POST、106 行重启、触发器中止/断连。Trace 公开错误、确认前缀和重启去重。metrics EIO、Memory 和 Usage 读写以及尾部并发。 |
| 工程门禁 | `logs/{build-product,related-final,audit-pressure,clippy,fmt,comments,diff}.log`，全 0 | jobs 2 locked，355 项相关库测试，Audit 4096 真 FIFO/独立读取，fmt/严格 Clippy/注释/提交 diff。Cargo manifest 四条既有未用依赖提示留原件。 |

## 首败及观察限制

`logs/related-first.log` 保留编译 `E0521`，周期指标要求 `&'static str` job 名，已改使用原契约。`o-phase/` 和 `logs/o-phase.*` 保留原冻结输入选错 ELF 的真首败。初始副本来自 tools `runtime/frozen`，实际为 pre-shield `bb871c9…`，健康 Usage 排队与 44562 的 oracle 不符而超时。按 tools 台账改拿 `legacy/runtime/frozen` 后 `original-phase` 通过。两个产物均保留在 `runtime` 并附 SHA256。原 `p-active`/`f-active` 通过原验证，`*-active-final` 增加了物理 SQL TCP 和已生成字节的出口闸，留两轮原件。

周期触发点对同批次 deadlines 施加控制，Python 仍由原实例运行 `_run_due_jobs`，Rust 仍由自身调度器 await 实体 callbacks。没有长期周期、公平性或跨代际数量主张。本轮 reclaim 在普通小库验证了真实调用完成。占满/尾闸仅在独立 archive 和真实 raw jobs 生效。全包和覆盖不在本增量执行。
