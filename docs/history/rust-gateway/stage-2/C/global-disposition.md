> 来源 `T/C/global-disposition.md`，原件第 1–64 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# C 组全局审查处置

以 [全局正确性 S1、S6](../global/correctness-report.md) 和 [架构报告的存储线程观察](../global/architecture-report.md) 为范围。冻结 `44562e4b166291e3ea8d2415332e04e8a989cde8`。两支各自直接基于冻结版，无冲突双亲合并 **`33a3340870ec4e1e0f5632ae627df0403db27362`**。PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。本轮没有复审、客户端或依赖改动。提交链（`verify/global/identity.log`） · [台账](ledger.md)

## 正 S1 · 存储线程实际退场

已修，第一亲 `9d338ee836c9934f4d8b949470152c6c3e3a6fc6`。冻结版 `storage/executor.rs::Blocking::start` 把运行完的线程登记为空闲并永久等候。现在每个独立作业可启动原生线程。作业完成时 `drain` 在状态锁内取走已接受的异常 cleanup，若无工作则撤销接管资格并退出。计数仅用于判定是否仍有人能执行创建失败后的 cleanup，普通任务没有以此限流或排队。关停仍等 actor 和物理作业收尾。

若 cleanup 创建先失败而尚有可接管者，最后一个工作者处理该项后才退出。若退场决定先完成，即使 tracker 尚持有令牌也会立即返回实际创建错误。两种交错都以真实内核拒绝验证，并保留已接受作业的取消、等待者消失、panic、fork 丢弃、回迁及关停回归。[机制](join/global-s1/mechanism.md) · [确定性失败与命令](join/global-s1/verification.md) · 原生回归（`join/global-s1/runs/storage-nvme/stdout.log`）

| 相同真实冷读输入 | 释放前进展 | 释放后活网关取证 |
|---|---|---|
| PY | 主循环同步打开，首条被扣住时其他请求等待 | 观察到的是事件循环主线程，没有逐作业永久存储线程 |
| R0 | 前四个真实冷读入场，第五个在 owner 处 503 | 短观测期内四个 Tokio TID 存活，不能据此推断存储限额 |
| 冻结 | 五条冷读同时停在文件打开，第六个 SID 正常完成 | 六个受观测存储 TID 全部存活 |
| 交付合流 | 五条冷读仍被扣住时第六个 SID 与健康请求完成 | 六个受观测 TID 全部消失，网关仍健康。下一次无请求体 `/api/session/status` 在 `Store::canonical` 创建线程处实际 errno 11，HTTP 503 含原因，恢复测试进程软限后冷开 200 且正文一致 |

四端对照（`join/global-s1/public-summary.json`） · 合流原件（`verify/global/s1/public.log`） · 真实创建栈（`verify/global/s1/spawn-symbols.log`） · 独立复算（`verify/global/probe-readout.json`）

按本轮要求保留 Rust 独立入场，PY 同步冷读会占用主循环。普通作业每次创建线程有启动成本及真实 OS 失败风险。没有引入保留时长、工位限制或全局预算。架 B2 共享执行器与列表、FILE、Memory、健康 usage 由 D 协调。架 S4 通用 aux 由 Xdeep 处理。

## 正 S6 · 普通输入送达与保存确认

已修普通 `delivered` 顺位，第二亲 `9f1841587b42a8ba45a0fe5462bd7d081ce097df`。PY `session/manager.py:1718–1727,1772–1793` 在普通校验通过后先选取送达事件，`session/session.py:1484–1502` 随后保存标题及互动时间，失败时回滚。Rust `session/owner/mod.rs::post_message` 沿用同 SID gate 与 `InputClaim`，在预检、媒体校验和准备后复查代际、取消、关闭及替换状态。先发 `delivered`，保存成功才入箱并发布 `user_message_queued`。真实失败保留错误和原回滚，RID 至结算前保持认领。`delivered` 仅确认送达，不代表入箱、持久化或执行成功。未等待 socket 物理写入。

在目标 metadata 暂存文件的实际 `fsync` 注入一次 EIO，按 fd 与内容识别，未命中 history append 或 proof。以下为同一合法 SID、RID 与正文的结果。

| 版本 | 故障 delivered | HTTP | 故障时 Provider | 同 RID 重发及成功后重复 |
|---|---:|---|---:|---|
| PY | 1 | 500 | 0 | 200 一次，后续 400 |
| R0 | 0 | 503 | 0 | 200 一次，后续 400 |
| 冻结 | 0 | 503 | 0 | 200 一次，后续 400 |
| 交付合流 | 1 | 503，errno 5 | 0 | 200 一次，后续 400 |

四端故障时都没有入箱、提交、终态或新历史，旧标题与互动时间保持。PY 在保存前已放入 WS FIFO，客户端在闸门释放后实收。合流样本在 `fsync` 入闸前约 0.098 ms 实收。实际收包时间依赖调度，只保证发布顺位。另一次成功写入在持闸期间取消首个 HTTP 客户端并发送同 RID，重复 400，Provider、持久接受及正文各一份。空输入、缺失会话、重复和代际失效未误送。[四端实测](entry/global-s6/report.md) · 矩阵（`entry/global-s6/matrix.json`） · 合流时序（`verify/global/s6/results/merge/timeline.jsonl`） · Provider（`verify/global/s6/results/merge/provider.json`）

**本轮保留的差异**

- 普通 EIO 的 Rust HTTP 存储错误映射仍为 503，PY 为 500。授权范围为普通输入 ACK 顺序，未改公开错误映射。
- 定向 Ask 的 metadata EIO 在 PY 返回 500 并保留 waiter，原 RID 重答后完成。Rust 已交付答复并返回 200，保存错误记日志。答复均未进入普通队列。
- 内部 Wake 故障目标在 PY 收到 `delivered`，Rust 无该事件。实际均未执行，持久标记 `failed/0`。健康目标两边均执行一次、记为 `done/1`。Ask 和 Wake 沿用各自结算顺序，未把普通输入规则扩展到这两个入口。[分支对照](entry/global-disposition.md) · SQLite 与 API 复算（`verify/global/probe-readout.json`）

## 合流验收

普通（`verify/global/standard.log`） 和 LLVM 库（`verify/global/coverage/unit-lib.log`） 各 1202 过、0 败、5 忽略，入口各 4/4，doc 退出 0。另跑 Agent 五项（`verify/global/agent-heavy.log`） 和 冻结六项 HTTP/WS（`verify/global/six-audit.json`） 全过。原 1024/1025 steer、归档与重回放（`verify/global/gate-readout.json`） 保留原始测试字节（`verify/global/original-test-blobs.sha256`）。普通与 LLVM 的 steer 分别 71.84 / 67.00 秒，归档轮转约 20.02 / 27.85 秒，插桩归档距原 30 秒限时约 2.15 秒。首次超限、完整刷新、取消、恢复均过。锁定构建、fmt、双亲及冻结 diff、注释与严格 Clippy（`verify/global/clippy.log`） 通过，保留四个既有 manifest 提示。

生产行映射（`verify/global/coverage/report.json`） 61131/66405，92.06%，收集器（`verify/global/coverage.log`） 退出 0。入口测试映射有一处函数数据不匹配，原 profile 重导出可复现，具体函数未定位，库无此警告。S6 用原设施快速停机，正常关停由 S1 及 C-V05 独立验证。初始装夹问题及原件保留，原 S1 另以无 body 请求区分 HTTP worker 先报的 EAGAIN。隔离进程全部回收。[验收命令、设备及设施](verify/handoff-01.md) · 清理（`verify/global/process-cleanup.log`）

## 正式 R1 追加 · A3 正确性 B1 / 架构 B1 大转义样本

按 [A3 首批证据](../A/formal/accept/handoff.md) 与 [两次第二样本诊断](../A/formal/fix-accept/handoff.md) 退修。正式 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a` 的唯一新增提交 **`99e6e796039864ea364efabaca82f5f75926b0c1`**。修复测试夹具，保留全域准入原判。R0 及生产路径对照见[决策表](decisions.md)。

**受控复现。** 同盘独立重建，默认 `--test-threads 2` 配原广过滤 strace，LLVM 原缺省线程参数配 `--seccomp-bpf` 的 exec-only strace。原两件 ELF 各自命中第二轮 `aux_written` 10 秒 `Elapsed`，无 tracer 原样本可完成。修后原 tracer 下默认和 LLVM 定向退出 0，整包目标也均通过。后生线程控制中额外 32 次写让两种跟踪各增加 64 个 ptrace 停顿。原 LLVM 过滤器实际已加载。该结果能解释采集条件为何放大小写入成本，未推算 A 首批每个 syscall 的耗时。基线（`agent/formal-compact/baseline-status.tsv`） · 停顿计数（`agent/formal-compact/seccomp-stop-count.tsv`） · 修后默认（`agent/formal-compact/evidence/final-default-focus/stdout.log`） · 修后 LLVM（`agent/formal-compact/evidence/final-llvm-focus/stdout.log`）

| 模式与文件长度 B | 原 → 新 write | 编码至 fsync 入口 ms | 登记等待至通知 ms |
|---|---:|---:|---:|
| 默认 16,777,634 | 100 → 3 | 178.173 → 177.756 | 364.642 → 364.810 |
| 默认 37,749,153 | 6,291,555 → 4,610 | 3206.017 → 169.118 | 3452.963 → 405.481 |
| LLVM 16,777,634 | 100 → 3 | 178.475 → 177.821 | 569.475 → 569.752 |
| LLVM 37,749,153 | 6,291,555 → 4,610 | 3232.540 → 169.458 | 3591.137 → 528.847 |

表内次数为无 ptrace 的逐文件 libc 写计数，字节取实际返回值。阶段时间由独立稀疏 GDB 采样获得。两类测量均与原 tracer 判定分开。两候选的实际落盘长度、正文及源历史前缀已核，归一动态 UUID 与时间戳后的字节逐一一致。编码及 flush 成功才原序执行 `sync_all` 和 `persist`，两次回读、guard 删除后通知及原 apply 断言保留。原历史写仍会使开启 tracer 的端到端用例超过 60 秒。对账（`agent/formal-compact/readout.json`） · [测量方法](agent/formal-compact/commands.md) · [原始数据](agent/formal-compact/timings.tsv.md)

**待决。** 默认整包首次另有 Unix socket 路径过长，保留首份 1221/1/5。同 ELF 短路径对照 1222/0/5。LLVM 1221/1/5 唯一失败为 `tools::builtin::tests::bash_drain_retains_the_group_across_failed_cleanup` 错误详情断言，未改或重跑。两套 bin 各 4/4，doc 退出 0。覆盖原始 LCOV 保留，未将此单包实测代入全域评分。完整状态和上交事项见[门禁](agent/formal-compact/checks.tsv.md)和[交接](handoff.md)。
