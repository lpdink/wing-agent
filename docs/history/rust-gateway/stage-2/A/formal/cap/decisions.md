> 来源 `T/A/formal/cap/decisions.md`，原件第 1–22 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A1 正式容量决策表

行为基线 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。正式 R1 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。Go `f6547f9b11836f45be5dc587d3f43f0ee3a5abcf` 的结果用于性能参照。以下位置以各自源码提交为准。

| ID | Rust 位置和执行链 | 对象、单位、作用域与生命周期 | R0 满载行为 | PY 依据及不变量 | 处置和理由 | 正式验证、风险 |
|---|---|---|---|---|---|---|
| A1-CFG | R0 `config/mod.rs:52,282,389`，正式 R1 `config/mod.rs` 中 `load_resources` 与 `work` | R0 每配置服务四个资源 I/O 工位，覆盖持 permit 的阻塞任务 | 正式纯流式 50 档创建 46/50，首次错误族为 `configuration I/O capacity exhausted` | PY `gateway/routes/session.py:111` → `runtime.py:391` → `session/manager.py:317` 和 `context/manager.py:306` 同步资源与会话初始化。配置快照、同 SID 初始化和发布仍需保持一致 | 删除四工位资源准入，保留状态一致性和取消。此批容量观察无法覆盖所有阻塞执行器极端交错 | 正式 R1 pure/mixed 各阶梯均建齐。冻结客户端的创建并发 32 保持原样。查看主测 `overview.tsv`。 |
| A1-LIVE | R0 `agent/history_budget.rs:11`、`agent/history.rs:1000`，R1 `agent/history.rs` 的 `hydrate` | R0 进程级 256 个活历史窗口，周期跨窗口存活期 | R0 正式 pure/mixed 的 300/500 档均建成 256 个，历史活窗口拒绝保留在原包 | PY `session/manager.py:317,985` 以会话归属、存储、逐出资格管理，创建及恢复路径没有同阈值的准入。保留同 SID 单活、确认后可见和归档后封写 | 删除活窗口计数职责，保留同 SID 正确性约束 | 正式 R1 高档建成、订阅、进入业务均用不同层证据核对。自然载荷不能代替受控挂起交错。 |
| A1-STORE | R0 `storage/executor.rs:72,149–154`、`session/owner/mod.rs:527,1361`，R1 `storage/executor.rs` | R0 多组存储贡献同一 503，工位、准入及内存字节为不同维度 | 上轮冷恢复 100 有 36 个 `storage queue is full`。本轮 R0 冷恢复 100 先被配置拒绝卡在 99 个创建，未重现后段错误 | PY `runtime.py:707–733` 与 `session/manager.py:985–997` 在无挂起段完成读取、会话查载并挂订阅。保留存储确认、错误和取消 | 去掉无 PY 依据的资源拒绝，保持真实 OS 错误回传并区分关闭边界 | 正式 R1 冷与长历史 500 原驱动分别记录 500 个业务终帧。按同流和磁盘另核。R0 36 条同文案错误的具体调用点仍待证。 |
| A1-HOPEN | R0 `session/owner/mod.rs:214,571–575`，R1 同文件 `load_locked`、`open` | R0 四个历史打开槽，覆盖恢复或 staged fork 打开期 | 上轮冷恢复 100 另有 60 个 `too many histories are being opened`。本轮 R0 创建不足阻塞阶段 | PY `runtime.py:729–733`、`session/manager.py:985–997` 的同步段保护查载、恢复、事件路由。两个请求同见缺席时须防两对象分别发布 | 删除人为打开槽。加锁后二次查询、generation、取消和归属为正确性所需 | 正式 R1 冷恢复容量观察支持独立 SID 推进。同 SID 冲突、归档和 fork 仍需受控交错。 |
| A1-PROJ | R0 `session/owner/projection.rs:751–792`，R1 `session/owner/mod.rs` 中 `subscribe_session` 和 `projection.rs` | R0 两个初始投影工作槽覆盖阻塞计算 | 原参补抓 R0 50/200 档曾建齐后遇 `session read projection is busy` | PY `runtime.py:729–733,1231–1249` 保持快照切点、订阅挂接、初始化和继续投递。`gateway/server.py:650–706` 单连接顺序与每连接待发字节不是这两个槽 | 删除无 PY 依据的全域工作槽。保留单连接传输顺序和初始/实时接续 | 正式 R1 关联快照、ACK、发送顺序和实际历史对账，见各 `request-audit.jsonl`。相关压力不能用作新增限制依据。 |
| A1-UPSTREAM | `provider/transport.rs` 重试与 `provider/transport/http_client.rs` 的物理池，对照 Go `gateway/internal/provider/transport.go:202–229` | Provider 上游连接配置保留原默认；物理借用、已建立 socket 与监听背压分别观察 | R0 高档大多停在创建阶段，不能作为高档 Provider 性能样本 | PY `config/models.py:250–276`、`provider/transport.py:40` 及 HTTPcore 的原空闲语义。Go 可有独立排空复用行为 | 保留首尝试的真实中断、后继结果及可见边界。Go 复用次数无权改变 PY 行为 | 主测及交错按 TCP 流核对监听计数、首次/重复 SYN、请求与同 SID/RID 日志。具体 accept 内核状态与内部 pool permit 获取未直接观察。 |
| A1-CPU | 冻结 `scripts/capacity/verdict.py`、独立 perf/syscall 旁路 | 原 0.9 核经验线按原样展示。多核占用、每事件耗时、系统调用等待另算 | R0 设置失败时缺原采样窗 | 保留所有 Python 资源及正确性判据，CPU、锁样本和 I/O 的测量局限不能作为资源策略 | 原 verdict 对通过与失败档一律保留。性能差用同档相邻反序测试及独立诊断，实际 futex 等待和完整锁持有期区分 | 正式、反序交错和额外诊断分别见结果索引。不能由符号叶占比反推具体锁的持有期。 |

[首轮决策](../../cap/decisions.md) · [早期 R1 对照](../../early/cap/decisions.md) · [正式逐档](overview.tsv.md) · [复现与边界](handoff.md)

## 正式实证补记

- A1-CFG 与 A1-LIVE 的正式拒绝分别由 R0 纯流式 50 档第 5233 包及 300/500 档 256 个创建证实。R1 18 个主测档的创建和公开订阅响应到达设计档数。冻结负载范围内为删除上述资源准入提供实证，R0 的完整失败仍保留。 [首错](first-errors.tsv.md) · [逐档](overview.tsv.md)
- A1-STORE、A1-HOPEN 与 A1-PROJ 的 R1 500 冷恢复和长历史各取得 500 个同连接、同 SID/RID 的成功结果和相同正文摘要。两个采样窗各同时观察到 500 个 started 尚无终帧，滚动一秒各完成 500。归档历史说明读取到了保存内容，对 fsync 顺序及同 SID 竞争仍缺独立时点证据。 冷恢复（`runs/primary/all-r1-hydration/extra-evidence.json`） · 长历史（`runs/primary/all-r1-hydration-long/extra-evidence.json`）
- A1-UPSTREAM 记录 158 个首次 POST 无响应 RST 与 158 个现有重试后的同 RID 200，确有用户可感知的等待风险。监听压力、重复 SYN 和 TCP 计数支持向假 Provider 监听侧继续定位。当前采样不能拆到逐 socket accept 时点和内部池锁。Go mixed 两轮 1,739/1,681 次复用提供连接成本参照。 上游原包索引（`provider-resets.jsonl`） · [500 档对照](high-500.tsv.md)
- A1-CPU 主测 R1 mixed 500 实测 1.176 进程核并触发原 `capped`，仍有约 13.43 宿主空闲逻辑核。R1/Go 四组交错事件率相近，Go 每事件 CPU 较少，R1 投递 p99 较低。独立诊断观察到运行时、WS、JSON、真实 futex 等待和文件同步，各成本尚无法拆到特定锁与完整持有期。上述证据不批准任何额外资源策略。 交错（`go-r1-pairs.json`） · [诊断边界](handoff.md)
