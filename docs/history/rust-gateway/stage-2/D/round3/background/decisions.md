> 来源 `T/D/round3/background/decisions.md`，原件第 1–19 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/background 第三轮决策

原始 Rust R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一 Python 行为基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。本轮入场 `561420da5f8169442d797e7aaa53b6e5924cf6f5`，本域产品 `414bf6927e90d385269cd6a00373afc38327d79c`，独立设施 `988f57da0e2e798abecd0b427e7ead925e768eb7`，组合验收 `4e652ec14ecc5ca234ae6071dea22de61830fe78`。

| 原编号 | 接线与保留的同步 | 运行依据 |
| --- | --- | --- |
| D-background-2/3/6，正 B9，架 B6，C 架 B4/B7 | `open_service_storage` 同时注入 `memory_db` 和 `memory_reads`，`MemoryHandle::matches` 验证两个端口。显式 GET、browse、search 用真实 read-only WAL snapshot，并传入请求取消。第一次 schema 验证、迁移及重建仍在单写者完成。保留写入接纳后确认、SQLite 真 BUSY、10/30 秒业务期限。 | PY `memory/sqlite.py` 的 `_read_uri`、`_read`、`_writer` 和 `memory/service.py` 的业务期限。相同 HTTP 工具实测 PY 66/66、合并入场 0/66、本域 66/66，均以外部 SQLite `BEGIN IMMEDIATE` 和未提交更新为门。40 个不同 origin SID 在锁中等待，释放后逐条回执，断连和真实回滚后共 106 行重启读回。 |
| D-background-12/13，C 架 B4/B7 | Trace `load`、`ids`、`diagnostics`、`confirm` 用 deferred read-only snapshot。segment、FTS、pending cursor 与确认前后的写仍由同一写 owner 结算。SQLite progress handler 由读 owner 观察请求与停止。 | 真锁挡住 Memory writer，四种 Trace 读仍看到同一已提交游标，停止重启可查正文和游标。套件另核对实际中途 SQL 故障、分段前缀、丢回执读回和重启幂等。HTTP 关闭已进入真实 SQLite 的只读查询得到 `SQLITE_INTERRUPT`，下一条 GET 正常。 |
| D-background-6/11，正 B9，架 B6 | `database::open` 在 Main 迁移后开启专用 Audit writer 和 read-only witness。生产 `platform/gateway.rs` 传入四口，由 `Ops` 检查独立端口和同库 WAL/身份/访问模式。Catalog 与 Rollup 使用 Main，Usage 报表使用 Usage reader。Audit writer 用真实 SQLite busy 5 秒和 PY 的 `synchronous=NORMAL`。 | `audit-baseline.log` 中 Main 无事务作业使 Audit 排队，外部连接此时可拿写锁。释放 Main 后事实提交而回执丢失，Usage 保持 snapshot 使见证继续等。新端口试验中 Main 与 Usage 同时在途，正常回执、已提交丢回执及后继事实都在解除两道闸前结算，实库检查只有三条且 FIFO。CPython 自带 SQLite 3.53.1 在外锁下实测 5.007 秒 `SQLITE_BUSY`。 |
| D-background-8/9/11，正 S4 | 保留含在途 4096 事实、128 或 50ms 批、回落 2048 后可重新告警、FIFO、事实与 rollup 原事务及真回滚、未知结果见证。Usage 五秒前缀 flush 与报表语义继续独立于 Audit SQL 写。 | 真实正向压力将第一批停在生产 Audit owner，4096 条接受、第 4097 条拒绝，Main/Usage/witness 在放闸前读到已提交快照。全部 4096 个 SID 和实库 ID 按顺序结算。原有相关测试覆盖两轮饱和、两次半载恢复、坏行拆分、五秒读屏障以及见证不可用的可见错误。 |
| 架 B6，关闭 | 平台先排空 Audit 再关闭 Storage。Main 关闭前等 Usage 和 witness，Audit writer 关闭前等 witness。两个写连接只在 `Connection::close` 阶段共享互斥，SQLite 最后一个 writer 能独占完成 WAL checkpoint。运行期间 SQL 继续分属各自 owner。 | 首轮真实 cutback 因残留 `wing.db-wal` 失败。两个 writer 同时关闭可能都无法成为有独占锁的最后连接。加关闭互斥后原断言通过，关停后的 cutback 无需修改。Usage 原降级错误文案经同轮真实断言恢复。 |

生产接口和证据指针见 [handoff.md](handoff.md)。完整原始命令和首次失败在 [ledger.md](ledger.md)。

## 组合后结论

`4e652ec14ecc5ca234ae6071dea22de61830fe78` 的独立归档复验中，Memory/Trace/Audit 的定向场景、真实 66/40、4096 审计压力与 cutback 均通过。既有 Wake、Provider 和 Fleet 的冻结设施在组合二进制上通过 [组合台账](ledger.md) 所列重点路径。Aside、Compaction 和 B 首次超量 replay 的完整套件失败沿原归属，B 的九项死代码仍使严格 Clippy 返回非零。组合归档与产品树保持所列 SHA。

组合 D 按既有生产二进制行口径覆盖 92.77%，其中 background 93.59%。分母和命中来自独立归档的插桩产物。覆盖测试本身的两个既有失败留在原日志，覆盖率单独结算。见 原始行覆盖（`merged/coverage/summary.log`） 和 插桩测试（`merged/coverage/tests.log`）。
