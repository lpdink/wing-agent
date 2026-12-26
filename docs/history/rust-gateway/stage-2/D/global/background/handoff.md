> 来源 `T/D/global/background/handoff.md`，原件第 1–10 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D/background 全局架 B2 第二条交接

产品 `bb871c9a6be8d2fe5fbf10856c53ed923da22d3b`，父提交 `44562e4b166291e3ea8d2415332e04e8a989cde8`。外部独立设施 `3ed3e75bd68b173b807a9e6baf036291d7f0fc7f`。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，唯一 PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。工作树 `〔本地路径〕`。

- `platform/default_executor.rs` 依据 CPython 3.12 在线 CPU 公式按事件循环取得共享实例。生产 gateway 把它注册为进程 owner，跨连接、配置代际存续，停止收件并等待实体作业结算。同步闭包在原生 worker，SQLite、文件、发现等沿现有 owner 确认。队列撤销不启动，活动作业结束才归还；同 SID 缓存写顺序原锁先于共享借用。逐项见 [global-disposition.md](global-disposition.md)。
- 真实 SQL 尾闸持满的同输入实验中，冻结版列表、FILE 最终写、Memory/Usage、Glob 排序、账本和 Fleet 先行，PY 和修后均等待。修后释放一项时其余 19 个仍在，全部共享后继走通。同 SID 文件名冲突有序、两个 SID 持久字节、失败、排队取消、运行取消及关停均实际对账。独立 Memory POST、Read、Metrics、workspace 和无 usage 的 Provider 回合在闸内前进。PY（`python-shared-atomic/wire.jsonl`） · 冻结（`frozen-shared/wire.jsonl`） · 修后（`product-shared-cancel/wire.jsonl`） · 关停（`product-shared-shutdown/wire.jsonl`）
- 原真 SQLite 66 GET/40 POST、106 行重启、Trace 部分失败与幂等、真实 Busy、4096 审计事实、独立 witness 丢回执及双 writer WAL cutback 继续通过。真 WAL（`logs/product-wal.log`） · 实库压力（`logs/audit-pressure-exact.log`） · 相关（`logs/related-product-exact.log`）
- 锁定构建、355 项相关、fmt、严格 Clippy、diff、注释通过。正常六回合 Dream 公共 WS 在冻结与修后同现 1011，独立诊断得到 `live publication admission stopped`。位置 `session/owner/stream.rs:570`，由 `platform/ws/connection.rs:1080` 对外关闭，保留原件给 B/C 联合处理。C 独占的归档候选扫描切点和物理 close receipt 差异列在逐项表。组合版全包、生产覆盖及同输入 WS 尚待最终统一验收。WS 诊断（`logs/ws-diagnostic-gateway.log`） · [台账和首败](ledger.md)

组合后重新归档产品，用 `facility/members/members-overlay.py` 仅接观察。向 `control.sock` `arm-members`，公开发满按公式计算的实际 Memory GET，等待每个真实 SQLite 闭包的 `MEMBER tail`，再发后继。`release-member` 可只释放其中一条，观察其余持有者仍未返回时共享工作逐个结算。`shared-cancel` 和 `shared-shutdown` 同时核对真实盘写和物理退出。组合命令见 GLOBAL-B2.md（`facility/GLOBAL-B2.md`），本轮绝对证据根 `T/D/global/background`。
