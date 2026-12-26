> 来源 `T/D/round4/background/handoff.md`，原件第 1–13 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/background 第四轮交接

产品 `cb0480b472e4264026a542f1bd1a51e129302abb`，父提交 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。工作树 `〔本地路径〕`。
独立验证设施 `c5acc5d4a80e8ce86000f27f2809a09f9b49922a`。

- Memory HTTP body、Metrics 采集、Usage 响应编码、Dream 已接收回复与 notes 解析、Trace 已投影分段准备，复用现有可取消 native worker。保留 Trace 实际 projection 和 Usage 降级报表构建的共享工作，并沿用原 SQLite owner、独立 Audit witness、写确认和停机协调。范围和依据见 [决策](decisions.md)。
- 同一 C 物理饱和输入，候选 Memory GET/POST、Usage 和 Metrics 全在放闸前完成。同 SID 两个审计事实在 Provider 未接到该回合时已通过真实 Usage 查到。默认池解闸后 Provider 与 Audit 终态完整。Trace 已投影段在真实池仍满时持久。逐阶段实库证据包括 body 断连按预期无迟写、真实线程创建 EAGAIN 的 HTTP 503/500、恢复，以及真实 SQLite COMMIT 闸内的 shutdown 等待和持久退出。[C 四端与原件](ledger.md) · Audit 前缀（`final-audit-prefix/wire.jsonl`） · 分层闸（`final-stages/wire.jsonl`） · Trace（`final-trace/wire.jsonl`）
- 真锁 66/40 入场和候选各过，重启各核对 106 行。已有 Trace 部分失败与重启、Audit 丢回执和 4096 压力、独立见证、BUSY 和 WAL 关闭回归通过。真实六回合 WS、Dream 与审计重启读回通过。真锁（`logs/final-wire-wal.log`） · 相关测试（`logs/related-product.log`） · 实库 Audit 压力（`logs/final-audit-pressure.log`）
- 锁定构建、250 项相关测试、fmt、diff 和注释预算通过。严格 Clippy 出口仍是 B `session/http/budget.rs` 九项未用定义。下一组合保留原 C 工具顺位和 Xhttp r4，并统一执行全包、真实组合及生产覆盖。严格 Clippy（`logs/strict-product.log`）

待决接缝是 Python 真实 Memory/Trace 读和 Usage 查询仍共享默认执行器，而本树这些健康 SQLite 工作由 C 的真实独立端口接手。Rust 饱和时前进的差异在四端矩阵中可见。共享成员接线涉及 `storage/database/worker.rs` 的实体调度与观察，须由对应归属评估。公开回合的末端等待落在 Provider 域前置，本轮定向 Dream 使用已经送达的实际回复作独立隔离。材料与原件根为 `T/D/round4/background`。

锁定 PY 停机实测单列。默认池饱和时，Memory 专用 writer 的 join 工作已提交并等待。解闸后，Audit stop 在默认执行器进入并完成。Rust 的物理事务关停实证独立于这一等待差异。PY 停机（`python-stop-held/wire.jsonl`） · [首败与复验命令](ledger.md)
