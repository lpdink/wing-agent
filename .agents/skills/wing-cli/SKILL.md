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
- `wing run -r` 忽略创建期旗标（`--tools` / `-m` / `--agent` / `--effort` 等），沿用原会话的 YOLO。换模板用 `wing update <sid> --agent`。stdio 的 `wing -p … -r` 可覆盖模型、effort 与工具集。
- `wing resume` 只是把逐出会话读回内存；带 prompt 续跑是 `wing run -r`。
- `wing run` 和 `wing -p` **新建会话强制 YOLO**，内置 Bash 直接执行。派发前限制工具集并核对工作区。未启用 YOLO 的会话每次非空 Bash 都要批准，旧 `safe_command_patterns` 和 `hooks` 已失效。

## 网关启动

`wing status` 和 `wing stop` 不自启。`wing start` 与自动启动先复用健康服务，升级后用 `wing status` 核对运行中版本。

冷启动（含 `wing restart` 的启动阶段）依次查 `WING_GATEWAY_CMD`、`$WING_HOME/bin/wing-gateway`、`PATH` 中的 `wing-gateway`。显式指定时只接受一个可执行文件路径，空值或无效路径直接报错，不再回退。测试用本树产物及隔离端口，参见[网关说明](../../../gateway/README.md#用-wing-管理网关)。

## 父子会话与通知

1. 在直属派发者的 agent shell 中进入目标工作树，保留自动注入的 `WING_SESSION_ID`。新建会话的 `parent_session_id` 记录血缘，`wing run` 另行默认登记子级 `done,ask` 到调用者。`-r` 续派沿用原血缘，只有原直属上级负责续派。
2. 读 `wing run --json` 的 `session_id`、`started_at`、`workspace`、`tools`、`parent_session_id` 和 `notify`。检查 `notify.target_session_id` 与 `notify.on_events`。`notify_off` 说明本次未登记新通知。外部 shell 无父会话或显式 `--no-notify` 时没有新回调，回答 ask 沿用派发时的登记。防环拒绝或登记请求失败时，任务提示词仍会发送。普通派发缺失通知必须记录并核实，不能因此重复开工。
3. 团队内保持默认通知，不用 `--no-notify`、`--notify-to` 或自定义事件覆盖。子级只提交产物和最终答复。禁止向上级、祖先或同级主动发送消息、执行 `wing run -r` 回报、用 `wing wake` 或 `wing watch` 登记唤醒、另建订阅或走其他旁路。防环可能只拒绝通知登记，消息仍会发出。
4. `ask` 即时入队。`done` 沿有效的 done 订阅判断静息，未登记成功的后代不在这条通知链上。对同一来源、目标和事件重复登记会刷新订阅。按 SID、轮次时间和交付物核对迟到或重复回执，不能据此重复开工。

## 长等与收口

派发完且没有其他独立决策时，立即 `wing wait <直属 SID...> --timeout 1800 --json`，Bash 工具超时至少 1900 秒。不要 sleep 或短轮询。退出码 1 也可能有有效结果，保留退出码，逐条读 `results[]`，没有有效 JSON 先排查 CLI 与网关。

在 `set -e` 的 Bash 中，给已有的直属 SID 数组 `sids` 保存返回值再判读，避免非零退出中断收口。

```bash
rc=0
out=$(wing wait "${sids[@]}" --timeout 1800 --json) || rc=$?
printf 'wait exit=%s\n%s\n' "$rc" "$out"
```

批量 `wait` 等所有 SID 返回或超时才输出。Ask 入队后，派发者要等当前工具返回才能处理。无人值守且不提问的步骤可批量长等。有时效要求的 Ask 则单独长等该 SID，其他工作继续后台运行。多个需要及时回答的步骤分波派发，避免被同一批工具调用挡住。

| 返回 | 动作 |
|---|---|
| `status=timeout` | 看 `result` 中最后探测状态。仍在工作就只对未完成 SID 原样长等。持续探测失败要显式报告并排查 |
| `subtype=ask_pending` | 用 `pending_asks` 或 `wing asks` 取得问题和工具调用 ID，按授权回答后再等。同一个 ask 未结算时重等会立即返回并反复建订阅。答不了就交回决策，停止重等 |
| `subtype=ask_settled` | 提问已经结算，重新长等 |
| `status=gone` 或 `subtype=not_found` | 核对 `wing ps --all --json`、会话存档和实际错误。首次探测 404 也可能是 `subtype=error`。按需 `wing resume`，归档恢复须在授权范围内 |
| 其他结果 | 核对 `is_error`、`subtype`、`result` 和实际交付物。`idle` 或 `inactive` 也可能是执行失败 |

`wait` 可由本轮 WS 的 TurnResult 或状态快照返回，不能证明后代全部结束。快照中的 `last_turn_end` 是本地时间，若早于本次派发或时间无法区分，核对 `wing tail` 与交付物。被中断可能只剩上轮结果，从未收口时甚至可能返回默认 success。结合默认 done、直属后代状态和本轮证据确认完成，检查遗留后台进程。已有收口却缺少预期通知时，用 `wing watch --list --all --json` 按通知 ID 只读核查投递，结合 `wing ps --all --json` 的血缘与台账核实后代。登记或投递失败必须报告，证据不足标记阻塞，不对 idle 反复 wait 或补发唤醒。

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

先用 `wing tools` 核对角色所需的工具。在已设置 `WORKTREE`、`TASK`、`PROMPT`（任务书绝对路径）的直属派发者 shell 执行，保留完整回执。核对回执后再用其中的 SID 长等。

```sh
cd "$WORKTREE" && prompt=$(cat "$PROMPT") && test -n "$prompt" &&
  wing run --json --tools "Bash,Read,Glob,Grep,Write,Edit" --tag "task=$TASK" --tag executor -p "$prompt"
```

跨组用 [wing-manager](../wing-manager/SKILL.md)，单组多步骤用 [wing-scheduler](../wing-scheduler/SKILL.md)，独立双审用 [wing-review](../wing-review/SKILL.md)。
