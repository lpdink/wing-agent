> 来源 `T/D/global/background/usage/handoff.md`，原件第 1–11 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# D/background 架 B2.2 Usage 合流增量交接

产品 `8654b941fb813bc3cf752a667cfbe2bc90ed53e6`，父 `577af613db231ad9c7f9c870487549c2d2e97de9`，独立设施 `baab38fef3321a7d2fb77548b02f389a52f1d5fc`。产品树与设施库干净。

Usage 在 HTTP 边界验证 `limit/tree` shape，进入一次共享工位后走现有 Audit accepted prefix，再判断语义和生成健康/降级报告。真实失确认窗口内，锁定 PY/修后语义和有效查询都是 503，直接冻结语义为 400。shape 在全部工位占满时仍 422。SQL 5 秒只从实际 SQL 交接计时，超时或活动断连可以先离开 HTTP，仍等待实体释放。成功报告在释放共享工位以后独立编码。真实降级、恢复、Python ASGI 取消、Rust TCP 取消按来源分档。

同一个 Maintenance 实例恢复 catalog、compress、reclaim、spill、rollup 的注册顺位。冻结版在目录回填的真实 SQL 尾仍被扣住时已实际删 spill。PY/修后只等已启动的目录，实例外公开 Memory 可用另一工位继续。释放后用原真实作业结算 gzip 字节、目录、spill 和用量。只有一个工位释放时，合法 WS token 的初始列表和五条真实回调走通，19 个其它物理工作仍在。

355 相关项、真实 WAL 66/40、Audit 4096 FIFO、Trace 失败/确认前缀与去重、HTTP EIO 和大 Usage、锁定构建、fmt、严格 Clippy、diff 与注释通过。保留既有 SQL deadline 和 cold fallback、周期 stop/rollup 通知。C 混合归档候选、独立 PTY/Trace/逐出 owner 的组合顺位不在五回调内部，组合全包和覆盖待统一执行。

[原编号逐项依据](global-disposition.md) · [台账、首败和对照](ledger.md) · 复验命令及真实工位/审计尾闸（`facility/GLOBAL-USAGE.md`）
