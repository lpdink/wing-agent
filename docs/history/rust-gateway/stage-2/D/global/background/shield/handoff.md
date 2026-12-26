> 来源 `T/D/global/background/shield/handoff.md`，原件第 1–11 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# D/background 架 B2.2 追加交接

产品 `c02276f0d2311afbff9ef439bc51afbf70c17317`，保留父 `bb871c9a6be8d2fe5fbf10856c53ed923da22d3b`。独立设施 `77391cab4e3e4a7b90c0b00d03dcd07e656a510a`。两工作树均干净。

Memory 已接读由原业务 owner 持有 readiness、FIFO 共享工位等待、实际只读 SQLite 闭包和实体回执。deadline 或路由离开后已在队中的读仍执行。交接后已存在的活动 SQLite 取消通路仍生效，原真 `SQLITE_INTERRUPT` 和后续正常读测试通过。新 admission 在 caller token 先取消时拒绝。Trace 共享同一读入口与驱动关停结算。FILE、普通列表、Usage 的 Rust 队中路由撤销保留，活跃 FILE 与 Usage 维持实体完成后释放。锁定 Uvicorn 普通 TCP 断连与明确 `Task.cancel()` 的差异已分档记录。

真实 20 线程饱和时，三个独立场景分别测试真断连、504、关停。读队只有一个工位释放，PY 和修后确实完成被放弃观察的 SELECT，19 个其他业务工位还被占。原提交跳过该读。跑完另一场 active FILE 和 Memory 取消、真实 Fleet 11、同 SID 次序、跨 SID 真字节、WS 回合终态。普通版 WAL 66/40 和重启 106 行、独立 Audit 4096 FIFO、可见 EIO、Trace 确认前缀及重启去重通过。锁定构建、356 项相关、严格 Clippy、fmt、diff 与注释检查通过。

Maintenance 五条的 Python 行号和具体共享闭包见 [global-disposition.md](global-disposition.md)。rollup 的 Rust cursor 等待移到工位前，保持原短 SQL 事务、built 标记和独立审计。C 的归档候选扫描和终检/移动仍是混合接口，完整范围留给组合处理。上轮 Dream WS B/C 同冻结 1011 待决仍保留。全包和覆盖由组合版统一收口。

组合入口 GLOBAL-SHIELD.md（`facility/GLOBAL-SHIELD.md`）。独立归档 splice 在 `Memory::read_memory` 的真实 SQL 输出和 owner 收尾前架物理闸，实际 `Pending` 表示后继已排入共享池。按在线 CPU 公式填满，逐条确认不同实际线程，用 `release-member` 仅放一条，核对已接读在余者仍忙时的 SQL 和实体退出，随后保持原 `shared-cancel`、`shared-shutdown`。全量台账、保留的首败、独立验证和错误路径见 [ledger.md](ledger.md)。
