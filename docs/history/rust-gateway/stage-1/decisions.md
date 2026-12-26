> 来源 `S/decisions.md`，原件第 1–5 行。历史材料仅供参考。 · [总览](../README.md) · [来源清单](../SOURCES.md)

# 00:27 跨域裁决
T 为 〔本地路径〕。起始集成 ccbeff1a03f665e8b05375de19ff35a1755b1000，一切以 BASE 行为为准。各组读 T/S0 至 S8 的相应 handoff.md 和 T/S1/skeleton/coverage-guide.md。S0 独占公共边界和总装，其余保持域独占。S0 的接线 Executor 在接线提交中可做跨组调用点必要的最小签名适配，涉及会与并行工作冲突的非必要改动放下一批，保留每组成果，合并冲突重做由集成 Executor 独占。其余组保持已有入口可用。
1. S2 立即先交数据库独立有界只读 usage_reads（同一 WAL，独立连接，启动关停明确）、Memory 库校验成功后才能切 WAL。S8 负责校验时机、schema 及既有库零副作用，联测时 S0 传注。S2 接着补 fork 不可见暂存/原子发布与清理、未知写权威核验、归档时间索引。S3 冷恢复遵守 BASE 不保留 recent 去重，不产生常规 owner_inbox.json，已确认成功和明确回滚严格区分，未知结果按代次、事务和 UUID 核对权威事实，不能证实就隔离相应写口，不能静默重投。兼容 BASE 文件，非必要不可增加磁盘键。S2 和 S3 需要的公共端口在本组 handoff 写清，由 S0 汇合。
2. S3 实现 S4/handoff 的 error_event、草稿重订和提交次序，S0 把初始订阅/列表水位、反馈机器码能力接出，S3 按能力接入。S3/S4 的 Ask 先认领、delivered 再结算，重试有序重置，权限更新由 S3 拥有，S4 传 S6，补全命令/资源和模型恢复。S5 退避分类通知须经 S0 公共端口进 S4，按 BASE notice，指标给 S8。S5 负责池热更预构建失败保旧及 inflight。S6 负责 /api/tools、受管终端和 Memory 工具。
3. S8 提供审计、指标、日志、索引、Dream、spill 清扫与数据库回收、Wake 记账及停机，S0 组合根真注入，S3 负责交事件。S0 启动锁要到存储等收口后才释放。按实际 S8/join/handoff.md 明确组装顺序。单独测试验证导入原 Python 数据及原版工具兼容，不修改真实数据。
