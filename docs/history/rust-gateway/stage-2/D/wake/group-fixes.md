> 来源 `T/D/wake/group-fixes.md`，原件第 1–27 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D-wake 整组双审返修

审查基线 `b601787adb3258bf5029fb66f7e43a089d69e12d`。唯一 Python 行为基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。返修产品提交 `d8aadbbdac6efa48b021971f7df7064fd26c0211`，唯一父提交为已审 SHA。验证设施 `bd78ee2e46a66a784484a17ae52be738ab524efc`。本轮沿用原实施会话，审查报告见 `../correctness/report.md`、`../arch/report.md`，叠加证据见 `../verify/handoff.md`。

## 正 B1 已修

- 旧路径 `dispatch.rs::run_signals` 从待处理队列取出 A，A 若因源读租约冲突延后，会被追加到 B 后。下游同目标尾链按准备结果排队，因此可保序地送出错误的顺序。基准 `wake/service.py:451–539` 在同环按发布顺序 `create_task`。`runtime.py:244–258`、`session/manager.py:1724–1727,1772–1789` 到 `agent/inbox.py:234–270` 的热目标入箱保留单事件循环的无挂起路径，依据是任务原有顺序与实际同步入箱和记账。
- `dispatch.rs::defer_signal` 按已有序号恢复队列位置。`take_preparation` 区分源租约或归档准备导致的延后，以及 Done 等待静息。取消源栅栏前或扫描读到旧 revision 时，同源后继等待；异源继续，静息中的 Done 可以被 Ask 越过。目标尾链与每触发器认领继续保护对应收据和记账。
- 原交错的 SQLite 回执屏障可单步推进。在 H 的订阅查询已执行而回执被扣住时，取得登记用的源及端点排他租约，按序入队 A、B。释放 H 的查询回执，确认 A 因该租约延后，再立即释放租约。原规则在确认三次记账后得到 H/B/A，命令退出 101。修后得到 H/A/B，三个正文、来源、目标、剩余次数与 `fire_count=3` 全验。原规则的可重建夹具在 `verification/group-before.patch`，原件 `group-b1-before.log`。
- 第二个组件用例卡住源租约，核对异源真实投递和 SQLite 记账，释放后用旧 revision 模拟一次在途扫描，确认 B 无法超车。独立旧的父级静息用例补验同源 Ask 在下游 claim 屏障前被接收和记账，保留根早期 Done 未发、后续正确 Done 恰好一次。原归档、取消、关闭和真实写失败用例继续执行。
- 真实 HTTP/WS 探针核对单轮的三个 Ask。确认来源 WS 顺序与目标的三个独立入箱 ACK、接收正文、原始请求 ID、历史及 `active/3` 一致。用户消息允许按实际入箱批次合并，夹具对账每条持久 accepted 事件以及完整合并正文。公开探针以来源已发布事件为基准，模型工具批次顺位由正 B2 的归属处理。`concentrated` 在 24 个源 Provider 响应均阻塞时确认无目标投递，解除后检查 24 个去重触发器各一次落盘，随后 24 个源再次完成也保持目标各一次。`disjoint` 对照 Python、R0 和候选版的真实异目标进展。

## 正 B10、架 B5/B6/B7 跨域交接

- 本域二进制 144 个真实目标得到 64 `done/1`、43 `active/0`、37 `failed/0`，实际 WS 和持久历史只确认 64 次。SQLite 队列拒绝出现在触发器读取前，文件存储队列拒绝出现在目标投递，证据 `group-wire-r1/fanout144.log` 及同路径下 `probe/gateway.log`。Python 和 R0 在同规模均完成 144。
- 只读复跑验证方的 `5eca2f590511662bdf6613a476cdd0d49b238323` 叠加二进制。`group-wire-overlay/binary.sha256` 与 `../verify/logs/overlay-wake.log` 的 `7da46eb293522f491f7c2ceb0787ba552256c024ce2f0a8eb398319084ccfeb7` 一致。144 条逐一确认且 SQLite 均为 `done/1`，控制入口 72 条仍未发送 body 时独立请求 200，释放后 73 个 ACK 有 73 个登记。该二进制的 B、C-history、C-storage 和 C-agent 来源见验证方交接。C-entry 六处冲突及全包门禁失败仍是整合树待决项。
- C 整合时处理 `storage/database/worker.rs` 的每端口 64 个 `try_send` 和人工一秒队龄，以及 `storage/executor.rs` 中可拒绝目标入箱和历史写的共享接纳工位。SQLite owner、真实 IO、会话写入顺序、归档与关闭回执都有独立正确性依据。另核 `session/owner/mod.rs:703` 与 `live.rs:1419` 的每 SID 32 项 Wake handoff 和 Ask 发布前拒绝，保持 Ask epoch 及 Done intent 的转移、确认和排空。B 的总连接及 HTTP shared data 工位另按 `platform/http.rs` 接线。合入实际候选后原样执行 `fanout144`、`controls` 及单 SID handoff 屏障，核对最终 ACK、历史和关机状态。

完整复验命令见 `verification/group-repro.md`。`group-wire-{py,r0,r1,overlay}` 保留三版及叠加原件。`group-stock.log` 为候选真实网关的 30 项回归，包含归档、重启恢复和错误路径。

锁定 Python 依赖实读为 CPython 3.12.13、Uvicorn 0.55.0、uvloop 0.23.0、FastAPI 0.165.0、Starlette 1.10.0。热入箱源码和依赖读取原件在 `group-python-admission.log`。

## 最终门禁

- `cargo build --locked --bin wing-gateway`、`cargo test --locked -p wing-gateway --lib services::wake::`、`cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` 均退出 0。78 项 Wake 组件用例全部通过，另一次默认并行运行也全部通过。格式、差异与注释检查通过。日志见 `group-release-{build,tests,clippy,fmt,diff,comment}.log`。
- 最终生产行覆盖 3774/4144（91.07%），区域覆盖 3935/4626（85.06%）。78 项插桩用例全部通过，原始报表 `group-release-coverage-report.log`。
- `group-release-stock.log` 的 30 项真网关场景通过。最终二进制的 `group-release-wire` 中，集中完成、三个 Ask、异目标先行、34 目标扇出、大 Done、坏历史行和 72 个控制请求共七项通过。144 项保持严格失败，分布同上。测试和验证设施工作树均干净，已确认本域没有残留网关或构建进程。
