> 来源 `T/D/global/background/catalog/handoff.md`，原件第 1–9 行。历史材料仅供参考。 · [总览](../../../../../README.md) · [来源清单](../../../../../SOURCES.md)

# D/background · 架 B2.2 目录末次交接

产品 `386e614a20fb82297e03fea187a5ef388fb2bfeb`，直接父 `8654b941fb813bc3cf752a667cfbe2bc90ed53e6`，独立设施 `aa1c86c86ad6a78d2e10b9dbf7b915a4a403f07c`。两个工作树均干净。末次增量仅 `services/ops/maintenance.rs` 与同域 `tests.rs`。

目录回填保持首个 tick 和正常日周期。真实 SQLite 故障后的两次跨轮修复均由同一 scheduler 路径执行。原冻结及前次合流第二轮排 1 秒快速重投，直接父因计数跨成功保留排 2 秒。修后及锁定 PY 都在正常周期落回两行并保持初始字段，幂等续跑成立。下层真实读写、确认和失败指标保留。目录读物理尾闸中 ACK 先应答，放闸后退出并确认无后继迟写。五档复算（`logs/catalog-readout.json`） · [原编号处置](global-disposition.md)

普通库 1209 过、5 忽略，入口 4/4。LLVM 库 1208 过、5 忽略，冻结口径单配设置断连 1/1，入口 4/4。D 生产覆盖 30,519/33,022（92.42%），整体 61,515/66,817（92.06%）。标准、LLVM、物理矩阵按阶段串行，均是准确提交的首次验收。上轮 90 秒 steer 与 30 秒归档读移的两项首败原件保留，本轮两套都通过，没有调整两项断言。[台账](ledger.md)

组合实证可复用 `catalog-clock` 只注入 scheduler 采样，目录事务故障由真实 SQLite trigger 引发。`usage-periodic-single` 保持其余 19 个 Memory 真工位，验证五回调的挂起顺序和 WS 初始列表。`catalog-shutdown` 为实际目录 SELECT 尾闸，核 HTTP 关停应答与物理结算。26 条构建/物理命令的完整退出以 `physical.tsv` 为准，其中 18 个公开场景经复算全通过。C 混合归档候选、旧 Dream WS 1011 和其它原协议接缝独立沿既有材料。命令与注入点（`facility/FINAL-CATALOG.md`）
