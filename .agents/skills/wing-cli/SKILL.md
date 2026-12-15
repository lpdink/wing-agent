---
name: wing-cli
description: wing 命令面的非显然语义速查。拼编排脚本（派发/等待/唤醒/回答 ask/fork 交接）、排查「wait 不返回 / -r 旗标没生效 / 旗标被静默吃掉」这类坑时使用。命令全集以 wing --help 为准。
category: Workflow
tags: [cli, orchestration, reference, wake, headless]
---

# Wing CLI — 非显然语义

命令面、旗标、默认值、退出码以 `wing --help` 为准。本文只记读 help 读不出来的行为。

## 四种形态

同一个二进制：`wing`（TUI，默认）· `wing -p`（stdio，阻塞到本轮结束，Claude 兼容 NDJSON）· `wing acp`（ACP 服务端）· `wing run/wait/ps/…`（编排 CLI，一条命令一个动作，均支持 `--json`）。

## 派发与续跑

- **stdio 判定只看顶层 `-p`**：有它就走 stdio，子命令被忽略（`wing -p "…" ps` 不会跑 ps）。而 `-p` 出现在 argv 任意位置都会启用**未知旗标过滤器**：不认识的外部旗标被静默丢掉（不报错也不生效）；已知子命令旗标写错位置则显式拒绝。子命令的旗标写在子命令之后。
- **`-r` 忽略全部创建期旗标**（`--tools` / `-m` / `--agent` / `--effort` / …），沿用原会话；换模板用 `wing update <sid> --agent`。
- `wing resume` 只是把逐出会话读回内存；带 prompt 续跑是 `wing run -r`。
- `wing run` 创建的会话一律 yolo（危险命令不询问）——工具集与工作区边界在 prompt 里写清。

## 唤醒与等待

- `wing run` 默认登记「子会话 done/ask → 唤醒我」，目标 = `$WING_SESSION_ID`（Bash 工具注入）；不在 agent shell 里则静默关闭（`--notify-to` 指定）。收口一律长等：`wing wait <sid...> --timeout 1800`（Bash timeout 1900；`set -e` 脚本用 `|| true` 接住超时退出码再解析 JSON）。`status=timeout` 原样重等（wait 幂等；`result` 里那句 `(last poll: status=working)` / `(last poll error: …)` 是超时前最后一次探测看到的东西——它说「还在动」还是「网关答不上来」），别的失败先看 `result`/`subtype`——`subtype=not_found`（`status=gone`，轮询撞上 404）**不用原样重等**：网关手里已经没有这个会话了，下一步照 `result` 里那句走（`wing ps --all` 看清单 / `wing resume <sid>` 把盘上的读回来 / 归档就 `wing archive --restore <sid>`）；起步就 404 的那条落在 `subtype=error`（还没轮到轮询，同一个 404 两副面孔）；`subtype=ask_pending` **不是可重试的暂态**：按 `result` 里那行命令答一句，再原样重 wait 一轮；答不了就停下来问，别用 `|| true` 转圈（它毫秒级就返回，循环只是在同一秒里反复建订阅）。wait 返回只说明这一轮结束（WS 的 TurnResult，或状态已 `idle`/`inactive`，或 `waiting` = 有 ask 在挂），不代表它下面已静息；done 信封才是整支静息的判据，所以通知保持默认开——信封随后到就按它判读，不是重复。
- **两条出口报同一套 `subtype` + `is_error`**：WS 的 `TurnResult` 与状态已 `idle`/`inactive` 的快照读同一份收口结论（后者取 `/api/session/info` 的 `last_turn_subtype`）——error 收口的会话在 idle 出口同样是 `is_error:true` + **退出码 1**。
- **`--json` 的 `last_turn_end` 是那一次收口的时间戳**（本地 naive ISO，只有 idle 出口有）：`wing wait` 不跟踪 turn 身份，取的是**最后一次收口**轮次。拿它和你**派发 prompt 的时刻**比——不晚于那个时刻，说明你这一轮没落 `turn_result`（中断收场），读到的是上一轮的旧账。起手就已 `idle` 的会话照常采纳（那可能就是它正常的结论）。
- 从未收口过的会话没有这两个字段，`subtype` 回落到 `success`。
- **done = 整支静息**，不是「本轮说完」：它派出的会话还在跑时这次收口押住不投，等真静息才叫你。ask 永远立即送达。
- **指向自己的 notify 带防环**：子会话用 `wing run -r <父> -p "汇报"` 给父传消息时，notify 想反向订阅父的收口，会与派发时的订阅成环——网关拒绝这条登记（回执 `notify: off (wake cycle: ...)`），**消息照发**。判据是边的形状：`--notify-to $WING_SESSION_ID` 同样防环；`--notify-to <别的会话>` / `wing wake` / `wing watch` 不做防环。
- 同一 `(source, target, on_events)` 重复登记 = 刷新那一条订阅，不产生第二条投递路径。
- **`wing wait` 会放行提问中的会话**：停在 `waiting`（有在挂的 ask）的会话不会自己回到 idle（在 `--timeout` 的尺度内——ask 要几分钟才过期，那是调用方的时钟不是 wait 的），所以 wait 一看到提问就返回 `status=waiting` / `subtype=ask_pending`（退出码仍是 1——没静息），`pending_asks[0].tool_call_id` 与能照抄的答复命令都在 `result` 里（多问的 ask 是每题一行，`result` 会点名每一问）。照它答一句，然后原样重 wait（wait 幂等）——**同一个 ask 还挂着时重 wait 只会立刻再返回一次**，所以答不了就到此为止。`result` 里没带提问原文（快照没取到）时它会指路 `wing asks <sid>`；`subtype=ask_settled` 是探到 `waiting` 之后提问已经不在了（已答/取消/过期），这条原样重 wait 即可。
- 唤醒落在工具结果边界上：长 sleep 会把唤醒压到睡醒才送达。等会话用长 wait，不用 sleep。

## 回答 ask

```sh
wing asks <sid> --json          # 拿在挂 ask 的 tool_call_id（在挂 ask 不在消息链上，tail 看不到）
wing run -r <sid> --tool-call-id <id> -p "<header>: <answer>"   # 每题一行；多选以 ", " 连接 label
```

## 读输出

- `wing ps` 默认一行一个任务 + **一行一个活跃的 sub**（`working`/`waiting`，任意深度，带 `↳`）；其余后代不单独成行。`SUB` 是**全部**后代（`?k` 在等你 / `●k` 在干活）——活跃的那些既成行也计入，别把它读成「还藏着几个」。桶序：自己 > 自己子树里的活跃 > 其他活跃 > PIN > idle（`pin` 只在 `--json` 里置顶；人类视图里它排在所有活跃行之后）。`--parent` 看直接子、`--tree` 看整片森林（含 idle 后代）。脚本解析用 `--json`（行集是过滤后的平铺列表，顺序仍是 pin 在前）。
- **在会话的 shell 里（`WING_SESSION_ID` 在场）所有表格都不画框线**（`wing ps` / `wing watch --list` / `wing usage` …）：表头 + 对齐的列。`wing ps` 还会把「你自己」那一行标成 `->you`（默认视图里它是第一行）。人类 shell 仍是框线表格。
- 管道下游关闭 → 进程死于 SIGPIPE（shell 见 141），这是正常 unix 行为不是故障；判成败配 `set -o pipefail`。
- 一台机器同一个 `$WING_HOME` 只跑一个网关（定时唤醒没有认领语义，多网关会重复投递）。

## 编排的最小形状

```sh
cd <worktree>   # workspace = 派发进程的 cwd
SID=$(wing run --json --tools "Bash,Read,Write,Edit,Grep,Glob" --tag task=<name> -p "$(cat prompt.md)" | jq -r .session_id)
# 派完长等收口：wing wait "$SID" --timeout 1800（Bash timeout 1900）；被唤醒时用 wing tail / wing info 判读
```

任务归属：自己的任务自己做，不转手子 agent 抄结果；执行者交付前可派一轮独立 review；reviewer 不再派发。多 agent 排期见 [wing-scheduler](../wing-scheduler/SKILL.md)，单批审查见 [wing-review](../wing-review/SKILL.md)。