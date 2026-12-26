> 来源 `T/C/history/ledger.md`，原件第 1–23 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C history 台账

| 节点 | 时间及工位 | 身份、范围与执据 | 产物与后续 |
|---|---|---|---|
| 任务接收 | `2026-12-25T03:34:11+08:00`，`〔本地路径〕` | SID `〔会话标识〕`，直接上级 `〔会话标识〕`，`codex/〔执行身份〕`，工具 `AskUserQuestion,Bash,Edit,Read,ReadImage,Write`。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95` | 原任务 `r1.md`，接收回执 `r1.json`、运行信息 `info.json`，本轮只写 history 产品范围、必要接线和本目录。 |
| 同输入校准 | 03:34–04:02，独立工作树和 `r0-src` | 只读 Python Git 对照，C-H01–C-H08。R0 测试附加确定性闸门，产品实现仍为基线 | `r0-*.log`。真实 HTTP 的并发拒绝、owner 本层投影/列表拒绝、失败与边界见 `decisions.md`。 |
| 初次提交 | `2026-12-25T04:02:13+08:00`，执行树 | `309ca2c3228ebd34c20f8c462f3bf2ff50ec7694`，`refactor(session): remove owner history and projection quotas` | `review-worktree.log` 创建独立审查树，之后保持干净。 |
| 独立正确性审查派发 | `2026-12-25T04:03:00+08:00`，`〔本地路径〕` | SID `〔会话标识〕`，上级 `〔会话标识〕`，`codex/〔执行身份〕`，工具 `AskUserQuestion,Bash,Edit,Read,ReadImage,Write`。任务 tag `task=〔阶段代号〕`、`reviewer-C-history`，默认 `done,ask`，订阅号 420。 | `review-task.md` 的字节前缀通过 `cmp -n`。`review-receipt.json`、`review-info.json` 双证据，范围为 R0 到 `309ca2c3`。 |
| 审查自动收口 | 约 `2026-12-25T04:12:25+08:00`，派发后 564.8 秒 | `wing wait ... --timeout 1800 --json` 退出 0，审查整支 done 自动信封同 SID，`subtype=success`。无 Ask 或续派。 | `review-wait-1.json`、`review.md`。3 B、4 S 逐条在 `handoff.md` 处置，无第二位审查员。 |
| 审查修订 | 工作树 `rp-C-history`，`b0c86c1212d391f742bad0ccdf90171caf6c3343` | `fix(session): preserve ordered rewind cuts and confirmed fork history`。B1、B2 与 S1–S4 补测；B3 B 文件单行交接。 | 真实 fsync 写回滚、原子 staged fork、四次更新后的 current 及双刷新订阅均定向通过。 |
| 追加 branch 实证与交付 | `74564586d716e49aca8d6611b11260298dbf6608` | `test(session): cover large branch target projections`。执行 SID、模型、树同上，未续派。 | `final-branches.log`、`r0-branches.log`、`final-owner.log`、`coverage-final/result.json`、`handoff.md`。下一步由集成者合流 B/entry/storage/agent 接线并在组合产物复跑真实 HTTP/WS。 |

最终自检 `final-owner.log` 143/143，`final-bin.log` 4/4，工作树和只读审查树状态均干净，PID 证据清单无活动进程。严格 Clippy 待 B 删除孤立声明，storage 的 R0 同样超时，常规全量的 Fleet 和 PTY 两项在两版本各自定向通过。

## 整组架构 S1 返修台账

| 节点 | 校验及身份 | 证据与后续 |
|---|---|---|
| 返修接收与快进 | 原 SID `〔会话标识〕`、模型 `codex/〔执行身份〕`，历史独占树 `〔本地路径〕`。初始干净 `74564586d716e49aca8d6611b11260298dbf6608`，`git merge --ff-only` 至 `4d9534c2b315c00529343730eea2c127db4f4007` | 整组架构报告 `../arch/review.md`，负责 history S1，S2 登记 B 交接，未再派审。 |
| 门闩与负/正对照 | 私有 `s1-baseline` 取自受审 SHA，未写受审工作树。独占测试任务 jobs 2 | `s1-baseline-even.log` 及 `s1-delivery-owner.log`。B/D 严格 Clippy 孤立声明及同步 EventSink 仍按原归属。 |
| 追加交付提交 | `866bd0a3269b8f93c5dd8f84ce02dd8cd648f38f`，`fix(session): isolate history projection and fork conversion` | `s1-delivery-*`、本目录 `handoff.md`、`decisions.md`。没有新通知登记或下级任务。 |

`2026-12-25T07:01:52+08:00` 追加提交 `866bd0a3269b8f93c5dd8f84ce02dd8cd648f38f`。最终 owner 155/155、入口 4/4，build/fmt/diff/comment 均过。严格 Clippy 其余四项按 B/D 交接，原始输出 `s1-delivery-clippy.log`。状态与 PID 核对无未提交文件或活动测试进程。
