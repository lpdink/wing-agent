---
name: wing-scheduler
description: 大型任务的无人值守交付编排（scheduler 模式）。拆步骤与波次，在独立 worktree 上并发派 headless 子 agent 执行，执行者交付前自派一轮双视角审查，全部收口后整体审查、集成、单一 PR。用户要求「实施/交付一个大型任务」「拆开并行做掉」「无人值守做完」或任务需要多波次多 worktree 时使用。
category: Workflow
tags: [orchestration, scheduler, multi-agent, delivery, headless]
---

# Wing Scheduler — 大型任务的全自动交付

你（scheduler）负责想清楚、拆、派、验收、集成、收口；子 agent 负责执行与自审。命令语义见 [wing-cli](../wing-cli/SKILL.md)，单批小改动审查见 [wing-review](../wing-review/SKILL.md)。

## 角色与边界

| 角色 | 工具集 | 边界 |
|---|---|---|
| scheduler（你） | Bash/Read/Write/Edit/Grep/Glob | 唯一与用户对话；唯一 push / 开 PR；任务文档、派发、验收、集成 |
| executor | Bash,Read,Write,Edit,Grep,Glob | 只改自己的 worktree；只 commit；交付前自派一轮双视角 review |
| reviewer ×2 | Bash,Read,Glob,Grep,Write,Edit | 只读被审 worktree；只写自己那份报告；不再派发 |

子 agent 一无所知：全部上下文 = 你写的 prompt + 你指给它的文件（一律绝对路径）。信息缺口是编排失败的第一大原因。`wing run` 的会话一律 yolo——工具集与工作区边界写进 prompt，不靠自觉。

## 核心纪律

- **一个 worktree 同一时刻一个 executor**；并行就开 worktree（用仓库的 `scripts/dev/new-worktree.sh` 一类的既有约定，克隆构建缓存）。
- 任务文档放 `$WING_HOME/tasks/<task>/`（worktree 之外，不污染 diff）；先记 base commit 再派发（review 范围 = `<base>..HEAD`）。
- 每个派发的 session 当场登记进 `scheduler_log.md` 并 `--tag`（角色 + `task=<name>`）；执行者自派的 reviewer 靠它的回执补记。别信记忆，信日志。
- 不设 `--max-turns`；不改模板默认模型。子 agent 没有 AskUserQuestion——契约写明「不确定就自行决策并记录假设」。
- 等子会话只有一条路，而且必须是长等：`wing wait <sid...> --timeout 1800`（Bash timeout 给 1900；`set -e` 脚本用 `|| true` 接住超时退出码）。`subtype=ask_pending` 按 `result` 里那行命令答一句再原样重 wait（wait 会放行提问中的会话）——ask 不是暂态，答不了就停下报上来，别拿它转圈（重 wait 只会毫秒级再返回同一个 `ask_pending`）；`status=timeout` 才是真的还没完，原样重等；不要几十秒一轮的短等。唤醒落在工具结果边界，长 sleep 会压住它。
- 自己的任务不外包；执行者除那一轮 review 外不再派发；reviewer 一次都不派发。

## 流程

1. **澄清与任务书**：目标/验收（可执行命令）/Out of Scope/交付终态/拆分概览，写 `proposal.md`，用户批准后开工。
2. **拆分**：一个 step = 一次可独立验证的交付（代码+测试+commit+总结）；按接口切不按文件切；依赖成 DAG，无依赖的并发。每步一份步骤任务书：做什么、怎么算完成、上游产物在哪——**不写实现细节**（那是执行者的 design.md）。
3. **派发**：`cd <worktree> && wing run --json --tools … --tag executor --tag task=<name> -p "<契约+步骤任务书>"`；核对 `wing info` 的 workdir/tools。
4. **验收**：task.md 全勾、commit 清晰、worktree 干净、两份自派 review 报告结论通过；抽查 B/S 修复是否真落地。不达标用 `-r` 原 session 退回补齐（保留实现上下文）。
5. **返修**：B/S 必修（不修给理由）；冲突优先级：用户既定决策 > 正确性 > 架构；**每个 step 只派一轮 review（两个角度），返修后不请复审**；修不动就判阻塞、不拖累无关步骤。
6. **集成与收口**：你亲自合并各 lane 到集成分支（简单冲突自己解），全量验收，再派一轮**整体**双视角 review（看跨 step 回归与一致性），修完 push、开**单一** PR，写 summary 汇报（结论先行：交付在哪、验证证据、没做的事、风险）。

## 执行者契约（派发时内联）

```
【角色】执行者，headless，无人在线：不提问，不确定就选最合理解释并记录假设。
【工作区】<worktree 绝对路径>；【任务根】<$WING_HOME/tasks/<task>/ 绝对路径>
【必读】总任务书 + 本步骤任务书（绝对路径）
【流程】先写 design.md（Context/Goals/Non-Goals/Decisions/Assumptions）→ task.md 勾选清单随做随勾
→ 实施并真实跑验证 → 精确 git add + commit（英文 type(scope)）→ 交付前自派一轮双视角 review：
写 review_request.md（范围 <base>..HEAD / 验收标准 / 你的总结），按两份审查者契约同一轮并发派
正确性 + 架构 reviewer，`wing wait <sid...> --timeout 1800` 后读报告修 B/S——只派这一轮，不请复审；最终消息逐条给出 B/S 闭环证据（文件:行 + 改法）。
【最终消息】做了什么 / 验证命令与真实结果 / 两个 reviewer 回执（视角/sid/结论/报告路径）/ 假设与风险 / commit sha。
【边界】只改本 worktree 与自己的任务文档；不 push / 不切分支 / 不 rebase；不弱化测试；不留后台进程。
```

## 审查者契约

骨架与七条架构清单见 [wing-review](../wing-review/SKILL.md)（清单只此一份）；正确性视角 = 读 commit 判对错、复现执行者的验证、独立设计额外实验。整体 review 用同一契约，范围换成集成分支全量 diff，重点看跨 step 接缝。

## 产物形状

- 任务书：Why / What Changes / Scope(In/Out) / Verification（可执行）/ Delivery / Plan。
- 审查报告：B/S/N 分级（每条 文件:行/问题/证据/建议）+ 结论（通过/需返修）+ 已验证清单 + 置信度。
- scheduler_log：session 台账（sid/角色/step/lane/状态）+ 时间线 + 决策记录。
- summary：结论 / 交付位置 / 变更清单 / 验证证据 / 未完成与风险。