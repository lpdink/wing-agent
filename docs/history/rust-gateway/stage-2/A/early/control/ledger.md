> 来源 `T/A/early/control/ledger.md`，原件第 1–8 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A2 早期 R1 续派台账

- 原会话 `〔会话标识〕`，直接上级 `〔会话标识〕`，模型 `〔执行身份〕`。原执行会话工具为 `AskUserQuestion,Bash,Edit,Read,ReadImage,Write`，本轮使用 Bash、Read。沿用原 `done,ask` 登记 398。本轮 2026-12-25 08:52:24 +08:00 接收续派，材料冻结时刻见 `finalized-at.txt`。
- 早期产品候选为 `561420da5f8169442d797e7aaa53b6e5924cf6f5`，工作区 `〔本地路径〕`。PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` 在新独占 `rp-A-control-early-py`，R0 首轮对照 `a97bd697550c1f79ef5fb9ee933c834252755772`。设施 `7d86b00984f066282794ac4807a7eb4855c2722c` 已在首轮审查整改后冻结，本轮原样调用。未产生新 Git 提交。
- 2026-12-25 08:53:12 构建开始，08:57:42 结束。`cargo build --release --locked --bin wing-gateway -j 2`，退出 0。锁文件与工具链来源、原始编译告警、ELF 标识均留存。R1 实际映像 SHA-256 `216995d94cd3b527bacb0b01c5ab62b5bf17c93d5d679eb6ddb498723ea40330`，Build ID `20d7c24546b69f38514e5912adfd1b4bd13f1d0e`。fmt、Git diff check 退出 0。编译器报告 10 条未使用函数、方法、结构或常量警告。
- 08:57:46 启动原样受控和原样 Probe，分别用独立回环与网络、PID、挂载、用户命名空间，独立 HOME、WING_HOME 和会话根，从环境中清除真实编排身份。08:58:12 两组收口。旁路 `/proc` 核对实际 ELF 的 12 和 22 个进程与启动日志各自一致，全部退出，旁路监控退出 0。pytest 的 `*current` 目录是同一现场的符号链接，在启动对账中已去重。
- 受控退出 0，10/10，原件 `r1-control/summary.json`。独立 Probe 退出 1，19/20，原件 `r1-probes/junit.xml`。首错是慢端在回收后读到断开但无 Close 帧，R1 相对 PY/R0 原版通过的差异。没有通过重试刷新首错。旁路复核 20 个原版场景产物、回收前时序、源码路径及同 SID 次序，校验 206 个原件通过。
- 本轮没有派子任务或续派，也没有审查回执或额外通知。首轮审查回执 `A/control/review.md` 保留，未重新审查。具体待决和最小复现见 `decisions.md`、`handoff.md`。早期 R1 的资源边界观察已完成，正式验收仍有慢端关闭回归待修。
