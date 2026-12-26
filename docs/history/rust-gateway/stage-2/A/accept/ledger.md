> 来源 `T/A/accept/ledger.md`，原件第 1–23 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# A3 本轮台账

| 角色 | SID / 上级 | 工作区 / 模型 | 工具 / 通知 | 状态与时间 |
|---|---|---|---|---|
| 执行 | `〔会话标识〕` / `〔会话标识〕` | `rp-A-accept` / `codex/〔执行身份〕` | AskUserQuestion、Bash、Edit、Read、ReadImage、Write；本轮结束交给系统默认通知 | 准备开始 2026-12-25T03:34:24+08:00；归档 2026-12-25T04:01:03+08:00 |
| 正确性审查 | `〔会话标识〕` / `〔会话标识〕` | `rp-A-accept-review` / `codex/〔执行身份〕` | 同上，默认 `done,ask` 回执 ID 414 | 派发 2026-12-25T03:43:35+08:00；收口 03:49:47.228072 +08:00；`idle/success` |

R0 产品树始末 `a97bd697550c1f79ef5fb9ee933c834252755772` 且干净。送审设施 `47e466f12ea0e9acf4b2c283cd0174e0685f63e2`。修订设施 `50957cfbd63221d231405265a7dff9d0649961ce`，tree `3380178f81e37cc6bc93519d84d867dbdcaf6320`。派发与 `wing info --json` 匹配直接上级、工作区、模型和工具。`wing wait 〔会话标识〕 --timeout 1800 --json` 返回 0。自动 done 与长等指向同一派发且最新结论晚于派发，去重为一次。仅一次独立审查，已静息。 派发回执（`evidence/reviewer-dispatch.json`） · 起始 info（`evidence/reviewer-info.start.json`） · wait 回执（`evidence/reviewer-wait-01.json`） · 结束 info（`evidence/reviewer-info.done.json`） · 工作树终核（`evidence/worktrees-final.json`）

## 审查处置

| 条目 | 处置 | 补证 |
|---|---|---|
| B-01 | 同时保留原路径和规范化后的有效路径，空 sessions 按 PY 回落，校验 cwd、home 和会话根。 | Hook 原场景实证（`evidence/smoke-hook-01/audit-fixed.json`）；目录上溯与软链逃逸自检。 |
| B-02 | 显式检查 Git 退出、HEAD 和污染，原命令、源码复核、外层退出分开。 | 失败路径自检（`evidence/facility-selfcheck-final.log`） 覆盖干净、跟踪源码修改、未跟踪、Git 失败、原命令先失败。 |
| B-03 | 以 worker TID 关联其子进程和执行窗口，再核同进程线程组的 inode、监听、冲突和终态。退出 75 且原同根实例锁场景通过才归该拒绝。 | Hook 真实退出 75（`evidence/smoke-hook-01/audit-fixed.json`），真实 xdist（`evidence/smoke-xdist-03/audit.json`） 与同端口反序自检。 |
| S-01 | 同批 manifest 固定设施、R1 SHA/tree、冻结两树、每类独占目录，复算核 release、原退出和 coverage。 | 串批、候选错配、非零不一致和退出缺失反例自检通过。[R1 命令](facility/facility-notes.md) |
| S-02 | 只索引原版 call 失败且 Hook 完整通过的候选；新增同 ELF 和原参数的定向 Make 入口、FIFO 取证与逐项归因表。 | 参数实证（`evidence/focus-args-smoke.log`） 与原节点清单。候选 Rust FIFO 正式实证留 R1。 |
| S-03 | 恢复原 on-fail dump。追加 Hook 文件采集故障单列，阶段、业务结果保持可追溯。 | 归档失败注入小样验证 pytest 成功与归档失败分别可见。自检（`evidence/facility-selfcheck-final.log`） |
| S-04 | 新夹具验证生产独有分母、多 rlib、cfg 区域重合、独立复算和高覆盖单测失败拒绝。 | 低分母样本（`evidence/llvm-smoke-07/score/result.json`） 与 高覆盖失败样本（`evidence/llvm-smoke-failed-01/score/result.json`）。 |
| S-05 | R1 默认套件使用同 SHA 另收集清单，报告新增和原节点缺失，双树契约保持固定。 | 新增、缺失与 worker 收集漂移小样验证。自检（`evidence/facility-selfcheck-final.log`） |

风险和后续见 [交接](handoff.md)。上轮证据仅溯源。没有本轮容量、R1 正式全量、生产覆盖率成绩或产品资源政策新决定。
