> 来源 `T/A/formal/accept/ledger.md`，原件第 1–16 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A3 正式独占批台账

执行 SID `〔会话标识〕`，直接上级 `〔会话标识〕`，模型 `codex/〔执行身份〕`。本轮沿原会话，工具 AskUserQuestion/Bash/Edit/Read/ReadImage/Write。读取原第一轮与 A2 早期报告。正式专属时段从 2026-12-26 08:08:40 +08 至 2026-12-26T08:54:09+08:00。本轮未派发子会话，收口使用原系统通知。

| 制品 | 版本/实体 |
|---|---|
| R1 | `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`，tree `e6e4be4b27c30a24dd5c622443bae3754d4ee199` |
| 冻结设施 | `50957cfbd63221d231405265a7dff9d0649961ce` |
| 正式设施副本 | `0d7514ad6bd3fbf7f2aba5b35dfb6ab345646e15`，只补指定树路径绑定，副本与准备库均在各自材料，源 Git 不变 |
| 补证与离线复算 | `730ef0bbede05e26fbd687ee2e0f8b6c50b5de33`，制品历史（`evidence/supplement-revisions.log`） |
| 固定发布 ELF | `9bd66b8446e705fdd0918a5c360142fa4929106af37385aad4d2da87c0a00cce`，摘要（`evidence/r1-formal-release/elf.sha256`） |
| 运行树 | `rp-A-accept-final-release` 与 `-default`、`-base`、`-hook`、`-coverage`、`-ignored`、`-native`，各自核 HEAD/tree/清洁 |

Formal manifest（`evidence/r1-formal.json`） · 原串行退出（`evidence/series.log`） · 批次原审计（`evidence/r1-formal-audit/summary.json`） · 后续串行退出（`evidence/supplement-series.log`） · 隔离回收结果（`evidence/process-cleanup.log`）。

保留初次准备设施 1 位 Reviewer 的既有结论及闭环。此次明确不复审。原版与仅 Hook 独占 1067 项均按冻结判据完成。第一批 PID 审计和 LLVM AST 评分缺陷已用本批原件旁路修正，原审计退出保留。SSH 工位环境修复和收尾修复各有独立原件。默认门禁、原四冲突和插桩 lib 仍失败。下一步与证据边界见 [交接](handoff.md) 和 [决策表](decisions.md)。
