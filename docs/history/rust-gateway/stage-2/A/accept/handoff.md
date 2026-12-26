> 来源 `T/A/accept/handoff.md`，原件第 1–18 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# A3 准备期验收交接

设施已冻结在专属验证库 `T/A/accept/facility` 的 `50957cfbd63221d231405265a7dff9d0649961ce`，tree `3380178f81e37cc6bc93519d84d867dbdcaf6320`。正式准入待 R1，继续时使用原会话和新独占树。

## 重跑与原件

- R1 命令、同批 manifest、五类树、双树原判据、Hook 定向入口、LLVM 评分及隔离见 [设施说明](facility/facility-notes.md)。
- 两套基线实际 `make -n test-probe` 和收集各 1067 个同序节点。原始目录为 原版（`evidence/collect-base-02/`） 和 仅 Hook（`evidence/collect-hook-02/`）。该入口记录 24 worker、loadfile 和 120 秒原时限。首次收集原件也保留。
- Python 单点（`evidence/smoke-python-01/audit.json`） 验证原 SIGUSR1 刷盘场景。修订后 仅 Hook 两例（`evidence/smoke-hook-01/audit-fixed.json`） 验证空会话路径回落、具名故障同进程恢复及同根第二实例退出 75。 xdist 两例（`evidence/smoke-xdist-03/audit.json`） 验证每 worker、监听、终态及固定 Python Fleet 来源。
- R0 静态源码范围（`evidence/r0-scope-only-01/launcher.log`） 记录 201 个生产文件、76 个测试专属文件和一个 include 路径；该运行不包含 LLVM profile。
- LLVM 多成员迷你夹具（`evidence/llvm-smoke-07/score/result.json`） 两个 harness 成功，生产映射 12/22，四行生产独有映射留在分母，三份有覆盖段 rlib 对象完成合并。两行跨区域测试字段按本版证明排除。 独立复算（`evidence/llvm-replay-01/replay/result.json`） 与采集评分一致。 失败 harness 夹具（`evidence/llvm-smoke-failed-01/score/result.json`） 映射 6/6 但 lib 退出 101，门禁拒绝。
- 失败路径自检（`evidence/facility-selfcheck-final.log`） 包含同端口交错、路径逃逸、源码污染、Git 调用失败、跨批、错误候选、退出缺失、R1 新节点、worker 收集偏差和归档独立失败。 证据索引（`evidence.sha256`） 保留原始实证摘要，工具版本和缓存来源见 工具摘要（`evidence/tool-seed.sha256`）。

## 后续判定

正式 R1 需要从新源树构建候选 ELF，完整重跑默认门禁、两套固定树和后端生产单测覆盖率。保留原退出及四项 Python 专属原判据，逐项复核仅 Hook 候选。默认 R1 新增节点用同 SHA 收集比对，冻结双树节点仍要求各 1067 同序。R1 的实际原生监听、候选 CLI 构建、Hook 的真实 Rust FIFO 触发和至少 90% 覆盖均待执行。审计器在不可识别的 R1 cfg、执行来源或证据结构上会给出失败，须依据本次 R1 原件核读。strace 对原时限的可能影响只通过正式原结果与原阈值定向复跑区分。

早期 LLVM 对象提取、断言范围和早期 Hook 进程解析失败保留在各自运行目录，新证据单列。没有容量数字、产品修改或待推进的评审会话。 [审查报告](review.md) · [台账](ledger.md) · [决策记录](decisions.md)
