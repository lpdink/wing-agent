> 来源 `T/D/round3/background/handoff.md`，原件第 1–23 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/background 第三轮交接

产品树 `〔本地路径〕`，本域提交 `414bf6927e90d385269cd6a00373afc38327d79c`，父提交 `561420da5f8169442d797e7aaa53b6e5924cf6f5`。独立验证设施 `988f57da0e2e798abecd0b427e7ead925e768eb7`。原 Rust R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。组合版 `4e652ec14ecc5ca234ae6071dea22de61830fe78` 归档于 `T/D/round3/background/merged/source`。

## 本域提交

- Memory 显式读和 Trace 游标、诊断、未知写回读走 C 的 `memory_reads`。schema、迁移以及单写者提交仍使用 `memory_db`。真实取消进入 SQLite progress handler，已进入的读在断连后被中断。真实写外锁下 PY 和新接线各 66/66，精确合并入场 0/66。40 笔不同 origin SID 均真正提交，重启核对 106 行及触发器回滚、断连。见 Memory 实测（`wired-wal-final.log`） 与 定向日志（`related-exact.log`）。
- Audit 独立 writer 和独立只读 witness，接线上仍验证与 Main 及 Usage 为同一 WAL 和预期访问模式。基线真实 Main 排队可与 SQLite 真锁区分，已提交回执丢失随后因 Usage 读阻塞。新端口在 Main 和 Usage 同时进入门后结算正常、丢确认和后继事实，实库按 FIFO 核对无重复。生产压力停住第一批，实际入队 4096、超量拒绝、独立 owner 并行且全部持久。见 基线两段证据（`audit-baseline.log`）、新接线和 BUSY（`related-exact.log`）、真实压力（`audit-pressure.log`）。
- 平台关停先排空 Audit，再关 Storage。Main 在 cutback 前等 Usage 和 witness 关闭。Audit writer 等 witness。两个可写连接只在 SQLite 关闭阶段按同库互斥，确保最后的 writer 可以完成 WAL checkpoint。首轮 cutback 真实 `wing.db-wal` 残留，修完原用例通过。见 首败（`full-first.log`）、关闭验证（`related-exact.log`）。

本域 246 项相关通过，入口 4/4。全包 1157 过、2 败、5 忽略。Aside `agent/aside/tests.rs:908` 仍要求旧 256 KiB 规则拒绝。Compaction `agent/compact/tests.rs:3719` 等待 `Retry` 消费发生超时，子进程失败传至 `:617`。两项均在精确入场复现。严格 Clippy 同精确入场显示 `provider/token_count.rs:99` 一项和 `session/http/budget.rs` 九项未用项。见 本域全包（`full-close-fixed.log`）、基线全包（`baseline-full.log`）、严格 Clippy（`clippy-final.log`）。

完整逐项和复验入口在 [decisions.md](decisions.md)、[ledger.md](ledger.md)、本域设施（`verification/round3.md`）。

## 组合版验收

- 248 项相关和 4 项入口通过。原 SQLite 写锁下 66/66 和跨 SID 40 笔、106 行重启读回、Trace 和 TCP 取消、Audit 两个旧共享端口同时在途时确认丢回执、4096 实库压力、SQLite BUSY 和 cutback 均通过。真 WS 六回合、Dream 和 Audit 重启读回通过。相关测试（`merged/logs/related.log`） · HTTP（`merged/logs/memory.log`） · WS（`merged/logs/ws.log`） · Audit 压力（`merged/logs/audit-pressure.log`）
- Wake 144 项逐面核对、两轮 73 项和 9,437,212 字节各通过。多源同目标先后次序正确，冷元数据仍扣住时异目标先完成。144（`merged/wake/strict_fanout/run.log`） · 73（`merged/wake/concentrated73/run.log`） · 大 Wake（`merged/wake/large-wake/summary.json`） · 同目标（`merged/wake/shared_target/run.log`） · 异目标（`merged/wake/cold_order/run.log`）
- 默认 2000+1、显式 1 和 23、null 100 的公开物理池通过。Fleet 跨批 Pong、17 碎片、普通分块扩展和合法 LF trailer 保持完整，非法及未完成 trailer 报实际断流。默认池（`merged/provider/physical-default/run.log`） · 显式 1（`merged/provider/physical-one/run.log`） · 显式 23（`merged/provider/physical-explicit23/run.log`） · null（`merged/provider/physical-null/run.log`） · Fleet（`merged/fleet/batch-watermark/run.log`） · 合法 trailer（`merged/fleet/trailers-lf/run.log`） · 失败 trailer（`merged/fleet/trailers-incomplete/run.log`）
- 组合全包 1162 过、3 败、5 忽略。Aside、Compaction 保留前述原缝。B `first_replay_above_pending_limit_acks_http_and_recycles_only_its_socket` 在 `session/http/tests/mod.rs:152` 的真实 `/api/session/subscribe` 超时，入场全包已有同失败。严格 Clippy 剩 B `session/http/budget.rs` 九项。锁定构建、fmt、diff、注释门通过。组合全包（`merged/logs/full.log`） · 严格 Clippy（`merged/logs/clippy.log`）
- 组合 D 生产行覆盖 29,763/32,082（92.77%），background 7,445/7,955（93.59%）。插桩全包保留 Aside 和 Compaction 两项失败。插桩的 HTTP/WS 三个场景及标准组合的公开 Trace 触发器故障、重启补齐和去重均通过。覆盖（`merged/coverage/summary.log`） · 插桩全包（`merged/coverage/tests.log`） · 公开 Trace（`merged/logs/trace.log`）

原分支证据根为 `T/D/round3/background`，组合证据根为 `T/D/round3/background/merged`。组合版通过归档验收，本域工作树停在所列产品提交且干净。组合全包与严格 Clippy 的余项见上述原失败归属。本域接线和停机用例全部通过，交付以上两个既有提交及组合验收证据。
