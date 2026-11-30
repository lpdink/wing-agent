---
name: wing-cli
description: wing 命令面速查与编排脚本手册。查某个子命令 / 旗标 / 默认值 / 退出码怎么写，拼一段 agent 编排脚本（派发 → 不阻塞等 → 醒来读结果、回答 ask、定时自唤醒、fork 交接），给子 agent 派活前把工具集 / workspace / 标签写对，或排查「wait 被杀 / `-r` 没生效 / notify 没登记 / `-p` 把旗标吃掉」这类坑时使用。也覆盖四种前端形态（TUI / stdio / ACP / 编排 CLI）与「不得把自己的任务外包」这条红线。
category: Workflow
tags: [cli, orchestration, reference, wake, headless]
---

# Wing CLI — 命令面与编排脚本

一句话：**派活用 `wing run`（默认就会叫醒你），`wing wait` 退化成「我就是要阻塞等」的显式选择，子会话提问用 `wing asks` 拿 `tool_call_id` 回答——本 skill 是这三件事的命令面。**

本 skill 只讲 `wing` 二进制怎么用。命令全集以 `wing --help` 为准（与本 skill 不一致时相信 `--help`，并欢迎回来改这里）；机制级细节不在这里重复：唤醒语义 → [`docs/dev/wake.md`](../../../docs/dev/wake.md)，HTTP / WS 协议 → [`docs/dev/http-api.md`](../../../docs/dev/http-api.md)，父子血缘与树序 → [`docs/dev/session-lineage.md`](../../../docs/dev/session-lineage.md)。

要「谁派谁、派几轮、怎么收口」的完整编排流程，看 [wing-scheduler](../wing-scheduler/SKILL.md)；只审一批已提交的小改动，看 [wing-review](../wing-review/SKILL.md)。

## 0. 何时用 / 何时不用

**用**：

- 拼 / 改一段带 `wing` 的脚本或编排流程（派发、等待、唤醒、回答 ask、回收会话）；
- 记不清某个子命令的旗标、默认值、输出形状或退出码；
- 给子 agent 写 prompt，要把工具集、workspace、`--tag` 写对；
- 排查「wait 被杀 / `-r` 没生效 / notify 没登记 / 旗标被静默吃掉」这类坑。

**不用**：

- 机制层面的为什么（触发器怎么算时间、信封逐字长什么样、媒体怎么投影）→ 对应 `docs/dev/` 文档；
- 多子 agent 的排期与交付 → [wing-scheduler](../wing-scheduler/SKILL.md)；单批改动的对抗审查 → [wing-review](../wing-review/SKILL.md)。

## 1. 四种形态

同一个 `wing` 二进制，按调用方式分成四种前端：

| 形态 | 怎么起 | 行为 | 典型用法 |
|---|---|---|---|
| **TUI** | `wing`（无子命令）/ `wing tui` | 交互式，human-in-the-loop；`--host` / `--port` 指网关，`--dump-config [--show-secrets]` 导出 TUI 配置 | 人坐在终端里干活 |
| **stdio** | `wing -p "<prompt>"` | **阻塞**到本轮结束；输出格式 `text` / `json` / `stream-json`（Claude Code 兼容 NDJSON，`wing` 可 alias 成 `claude`） | 外部编排器同步调用 |
| **ACP** | `wing acp` | stdio 上的 Agent Client Protocol v1 服务端，把每个 ACP session 桥到本机 wing session | Zed / omnigent 等 ACP 客户端 |
| **编排 CLI** | `wing run` / `wait` / `ps` / … | 一条命令一个动作、不进交互；全部支持 `--json` | agent 编排、脚本、CI |

全局旗标只有一个 `--json`（机器可读输出）。`-w/--watch`（每 2 秒刷新的显示模式）**只长在 `wing ps` / `wing usage` 上**——写在别的子命令上是 clap 的用法错误（退出码 2），不是静默 no-op，也**和 `wing watch` 子命令没有关系**。

**管道是正常用法**（unix）：下游随时可以走（`wing ps | head`、`| grep -q`、编排器把管道关掉）。下游一关，进程就安静地死于 SIGPIPE——shell 看到 **141**，stderr 不长 panic 回溯（和 `seq` / `yes` / `grep` 一致）。所以判断成败时永远配 `set -o pipefail`（否则 `$?` 是下游的），而 141 的意思是「消费者走了」，不是 wing 出错。

**模式判据与旗标过滤是两件事。** stdio 模式只看**顶层** `-p` / `--prompt`（或 `--input-format stream-json`）：有它就派发 stdio，**连子命令一起忽略**（`wing -p "..." ps` 不会跑 `ps`）。写在子命令上的 `-p` 属于那个子命令（`wing run -p …` / `wing watch -p …` 照常派发），不是 stdio。

而 `-p` / `--prompt`（或 `--input-format stream-json`）出现在 argv **任意位置**都会启用 stdio 的**参数过滤器**（`main.rs` 在 clap 之前按原始 argv 判定）：不认识的长短旗标被静默丢掉（`--permission-mode bypassPermissions` 连它的值一起没），不报错、也没生效。所以：外部 SDK 的旗标塞进来不会炸，但子命令自己的旗标必须跟在子命令之后——放错位置时，`--tag` / `--agent` / `--tool-call-id` / `--session-id` / `--include-partial-messages` 会被显式拒绝，`--resume-session-at` 在任何形态下都直接拒（本 CLI 不支持会话截断），其余（如 `--tools`）可能被静默忽略。

## 2. 红线：不要用 `wing` 把自己的任务外包出去

`wing run` / `wing -p` 会把活交给一个**全新的、什么都不知道的**会话。除非用户明确授权：

- **你自己的任务自己做**——不要为了省事把当前任务转手给子 agent 然后等它交作业；
- **你是执行者时**：可以（且应该）同一轮并发派**两个**独立 review（正确性 + 架构），reviewer 只读、各自只交自己的报告（契约见 [wing-scheduler](../wing-scheduler/SKILL.md) §8.3）；
- **你是 reviewer 时**：不允许再派发任何子 agent——审查不能外包，报告也不能外包。

命令给的功率很大（子会话一律 `yolo`，危险命令不询问）：工具集、工作区边界、能派谁，都要在 prompt 里写死，不要靠子 agent 自觉。

## 3. 命令表

### 3.1 网关生命周期

| 命令 | 说明 |
|---|---|
| `wing start [--host H] [--port P]` | 后台起网关守护进程 |
| `wing stop` | 停网关 |
| `wing restart [--host H] [--port P]` | stop + start；没在跑也不报错 |
| `wing status` | 守护进程状态 |

`wing run` / `wing run -r` 会自动确保网关在跑（`ensure_gateway`），脚本里通常不必显式 `start`。**一台机器只应有一个网关**（同一个 `$WING_HOME`）：定时唤醒没有「认领」语义，两个进程会重复投递。

### 3.2 派发与等待

| 命令 | 说明 |
|---|---|
| `wing run -p "<prompt>" [--json]` | **非阻塞**：建会话 + 发 prompt，立即返回 session id |
| `wing wait <sid...> [--timeout S] [--json]` | **阻塞**直到这些会话 idle / inactive（`--timeout` 上限，默认 600） |
| `wing watch <sid> [--times N] [--on done,ask] [-p TEXT] [--to SID]` | 登记「它静息 / 提问 → 唤醒我」 |
| `wing watch --list [--all]` / `wing watch --cancel <id>` | 列出 / 取消**全部**触发器（`KIND` 列区分 session / timer，不按 kind 过滤） |
| `wing wake (--in 30m \| --at "2026-03-01 09:00" \| --every 30m \| --daily 07:00) -p TEXT [--times N] [--to SID]` | 定时（心跳）唤醒 |
| `wing wake --list [--all]` / `wing wake --cancel <id>` | 同 `wing watch --list` / `--cancel`：**全部**触发器，两个子命令等价 |

**等子会话只有两条路：停下等唤醒（`wing run` 默认登记 notify，派完结束本轮即可），或 `wing wait`；禁止用 `sleep` 等会话**——`sleep 600; wing ps …` 把唤醒消息压在工具结果边界里，睡多久就白等多久。两条路也各有前提（notify 是否在武装 / 派发时要不要 `--no-notify`、`wing wait` 不放行提问中的会话）：见 [wing-scheduler §7.1](../wing-scheduler/SKILL.md)；timeout 怎么给见 §5 坑 1。

`wing watch` 的缺省语义是**叫一次就结束**：一条 `done` 信封送达后触发器终结（配额 1）；`ask` 唤醒**不消耗**配额，所以只盯提问时等于常驻订阅。要盯多次静息用 `--times N`。

`done` 的含义是**「这一层不会再自己动了」**，不是「这一轮说完了」：它派出去的会话还在跑、或它自己已经排上了下一轮（子会话的回报刚进它的 inbox）时，这次收口**押住不投**（不扣配额、保持武装），等第一次静息才叫醒你。所以「派完一波就结束本轮」的中间层不会提前把你叫醒，也不会把配额浪费在一次无意义的收口上（[`docs/dev/wake.md`](../../../docs/dev/wake.md) §1.2）；`ask` 完全不受影响，提问永远立刻送达。

同一 `(source, target, on_events)` 再登记一次是**刷新**那一条订阅（不新增、不产生第二条投递路径）：`--times` / `-p` 不给就保持原值——所以 `wing run -r` 的隐式登记既不会把 `--times 3` 剩下的配额降成 1，也不会清掉自定义正文（细节见 [`docs/dev/wake.md`](../../../docs/dev/wake.md) §1）。

`wing run` 的参数（都写在子命令之后）：

| 旗标 | 作用 |
|---|---|
| `-p/--prompt <TEXT>` | 必填：要执行的任务 |
| `-r/--resume <SID>` | 在既有会话上继续（保留上下文）。`-r` **忽略全部创建期旗标**：`--tools` / `-m` / `--agent` / `--effort` / `--system-prompt` / `--append-system-prompt` / `--max-turns` |
| `--tools "Bash,Read,Write,Edit,Grep,Glob"` | 覆盖工具集（创建期） |
| `--agent <NAME>` / `-m/--model <ID>` / `--effort <low\|medium\|high\|xhigh\|max>` | 覆盖模板 / 模型 / 推理强度（创建期） |
| `--system-prompt` / `--append-system-prompt` / `--max-turns` | 提示词与轮数上限（创建期） |
| `--tag <TAG>`（可重复 / 逗号分隔） | 创建即打标；`-r` 时为追加 |
| `--tool-call-id <ID>` | 定向回答一个在挂的 Ask（见 §4.3）；**这种调用不登记 notify、也不报告发送方** |
| `--no-notify` / `--notify-to <SID>` / `--notify-on done,ask` / `--notify-prompt <TEXT>` | 唤醒登记：默认**开**，目标 = `WING_SESSION_ID` |
| `--json` | 输出 `{session_id, parent_session_id, workspace, tags, attribution, notify…}` |

在 agent 的 shell 里（`WING_SESSION_ID` 有值）发出的 `wing run`，发送请求会带上
`origin_session_id`——**它只报告事实（谁发的），正文一个字都不改**。怎么表征归后端：网关把这条
消息的模型请求前缀一行 `[wing] comes from wing session: <sid>`（落盘正文、`wing tail`、TUI 转录里
都没有这一行；收件方的 TUI 在消息内容的第一行另画一条 dim 标注）。

**回答 ask（`--tool-call-id`）时不报**：答复正文会被原样交给工具（`ask_user` 按 `header: answer`
逐行还原，Bash 确认的答案可能就是一个 `y`）。回执里「到底声明了没有」可以直接断言：`--json` 的
`attribution` 字段（值 = 那个 sid，没声明时整键缺席），文本输出是 `prompt:` 之上的一行
`attributed:  from <sid>`。`prompt` 字段恒为你给的**原文**。

**这是提示，不是凭据**：任何客户端都能填任意合法形态的 session id，所以据它路由之前自己核对血缘
（`wing ps --parent <sid>` / `wing info <sid>`）。与 `parent_session_id`、唤醒一样是软机制。

唤醒登记是**软机制**，三种「没登记」的输出各自说明原因：

| 文本输出 | 含义 |
|---|---|
| `notify: off (no parent session)` | 不在 agent 的 shell 里（没有 `WING_SESSION_ID`），也没有 `--notify-to`：没人可叫，静默关闭 |
| `notify: off (answering an ask: the dispatch-time trigger is still armed)` | 这次是**回答 ask**（带 `--tool-call-id`）：派发时那条订阅仍在武装，本来就够 |
| `notify: off (--no-notify)` | 显式关掉 |

注册失败只 warn，`run` 不失败。`watch` / `wake` 的显式目标缺省同样是 `WING_SESSION_ID`，两边都没有 → exit 1 并给一句可行动的提示。

### 3.3 会话查询

| 命令 | 说明 |
|---|---|
| `wing ps [--all] [--tag T] [--parent SID] [--flat] [--tree] [-w] [--json]` | 会话列表。人类默认是**一层一个任务**：后代折进 `CREW` 列（`40 ?1 ●3` = 后代总数 / 其中在等你 / 其中在干活），行尾一行写明折了多少 + 两条展开出口；`--parent SID` 看某个任务的直接 crew，`--tree` 画整棵森林，`--flat` 是旧的全量平铺。默认过滤 inactive（被 `pin` 的除外，其上级同样保留）；`--tag` / `--parent` 隐含 `--all`；`-w` 每 2 秒重绘 |
| `wing info <sid> [--json]` | 运行时信息：状态 / workdir / 工具 / tokens / 模型 / 用量 |
| `wing cache [sid] [--limit N] [--why TS\|INDEX] [--json]` | KV 前缀缓存账本：理论 vs 实际命中率 + 分叉归因（省略 sid = 最近活跃的那个，header 里会打印它选中了谁） |
| `wing usage [--since WHEN] [--until WHEN] [--by DIM] [--metric M] [--session SID] [--tree] [--limit N] [--json] [-w]` | 我的使用史：默认仪表盘（活动热力图 + 今天 + `me`/`agents` + 模型），`--by day\|model\|session\|tool\|workspace\|agent\|origin` 出明细；`WHEN` = `all\|today\|yesterday\|<N>d\|<N>w\|<N>m\|<N>y\|YYYY-MM-DD`（缺省 `12w`；`--until` 不收 `all`）。所有数字读审计流水（token / 调用从 `wing.db` 建库起算，`--since all` 也补不出更早的读数） |

`wing ps` 的默认视图**不逐行枚举子会话**——一个 pin 住的调度者带 40 个执行者也只占 1 行，
后代折在 `CREW` 列里（`40` = 后代总数，含不在内存的；`?k` = 其中 k 个在等你回答；`●k` = 其中
k 个在干活）。展开走 `--parent <sid>`（它的直接子，逐层往下钻）或 `--tree`（整棵森林）；有
crew 被折起时行尾会多一行 `N tasks · M crew folded`（M 同样含不在内存的后代），写明这两条出口。
没有任何任务有后代时 `CREW` 列整列不出现。窄终端下这一列和其它列一样被表格引擎让位截断
（`?k` / `●k` 会先掉）——要读注意力标记就加宽终端或看 `--tree`。要老的全量平铺（脚本兼容面）
用 `--flat`，机器面仍然只认 `--json`。

三个筛选旗标各有各的行集口径：`--all` 只放宽**哪些任务**出现（行仍是折起来的）；`--tag` 是
**不折叠的标签子集**（命中一行列一行，任意深度——标签穿过血缘）；`--parent` 是**一层往下**
（直接子逐行；网关只回直接子，所以这一层没有孙辈可数，要看孙辈计数再下钻一层或 `--tree`）。
`--parent` 的「子」是记录里的**逐字父子边**（`parent_session_id` 相等），与 TUI 面板 `/ss` 里
`→` 走的**有效父链**不是一件事：**行集口径一致**（都是该层的全部直接子，与「会话在不在内存」
无关——血缘是长期事实），只有**边**在手改出来的环 / 幽灵父上才分叉。
行**顺序**另说：层视图（默认与 `--tag` / `--parent` 的子集分支）一律按森林全序给出
（pin → 子树注意力 → 子树活跃 → id）；要改动前那套「后端序 + pin 叠加」用 `--flat`。
`CREW` 列与行尾那行汇总只属于**整层**视图（默认与 `--all`）：`--tag` 的行是标签子集（父与子
可能同时成行，逐行 rollup 会把同一个后代数两遍），`--parent` 的行是子层（那些行是 crew 不是
任务，而且你已经在往下钻；网关只回直接子时更没有后代可数）——两者既没有 `CREW` 列，也不打
汇总。要看结构用 `--tree`。另外 pin 只对**根**开放置顶：被 pin 的子会话仍在父任务的 `CREW` 里，
不单独出行（`--flat` 照旧按 pin 置顶）。

### 3.4 消息

| 命令 | 说明 |
|---|---|
| `wing tail <sid> [-n N] [-t FILTER] [--json]` | 最后 N 条消息（默认 10） |
| `wing head <sid> [-n N] [-t FILTER] [--json]` | 最前 N 条消息 |

`-t/--filter` 取值：`all`（默认）/ `user` / `assistant` / `tool_call` / `tool_result` / `reasoning` / `content`，可重复 / 逗号分隔（并集）。注意 `-t user` 会带上**压缩节点**（链根那条 `[Compact] …` 摘要，它本身就是一条 user 消息；`-n` 是先过滤再切片，所以它可能被切掉）。被压进区间的其它 prompt 已不在活跃链上：要定位它们走 `wing branches`（完整链上的候选节点，uuid + 100 字预览；全文只在会话目录的 `history.jsonl` 里）。节点正文里的 `<last-user-message>` 块留着被压缩区间**最后一条**用户原话，所以 `-t user` 恰好能看到它。

### 3.5 会话控制

| 命令 | 说明 |
|---|---|
| `wing new [--workspace D] [--agent A] [--tag T]` | 建一个空会话并打印 id（草稿：**第一条消息之前不落盘**，网关重启 / 逐出后 id 作废） |
| `wing resume <sid>` | 把已逐出的会话读回网关内存（**不是**「带 prompt 续跑」——那是 `wing run -r`） |
| `wing release <sid...>` | 显式逐出内存态（忙碌 / 被订阅 / 非持久后端 → 409） |
| `wing archive <sid...>` / `--restore <sid...>` / `--list` | 归档（冷存储）/ 恢复 / 列归档区 |
| `wing fork <sid> --at <uuid\|current>` | 在消息节点分叉，新会话保留前缀；节点原文作为 `draft` 返回 |
| `wing rewind <sid> --to <uuid\|current>` | 回退到某节点之前；被切掉的消息作为 `draft` 返回 |
| `wing branches <sid>` | 列出可 fork / rewind 的节点（`fork` / `rewind` 要的 uuid 从这里来） |
| `wing asks <sid> [--wait N] [--json]` | 在挂的 Ask 及其 `tool_call_id`（在挂 Ask 不在链上，`tail` 看不到） |
| `wing interrupt <sid>`（别名 `wing int <sid>`） | 中断当前轮次（TUI 的 Esc）；半成品留在上下文里 |
| `wing compact <sid> [instruction]` | 手动压缩上下文，可给侧重指令。会话**不空闲**（在跑轮次 / 有排队输入 / 已有压缩在飞）时 409 拒绝——先 `wing interrupt <sid>`；压缩期间的投递会排队到压缩收口才处理 |
| `wing update <sid> [--model --agent --title --thinking --effort --yolo --tools --workspace]` | 只改你传的字段；`--agent` 会带上新模板的 thinking / effort / yolo |
| `wing tag <sid> [tags...] [--remove T] / wing tag --list` | 读写会话标签（幂等；`--list` 是全局清点） |

### 3.6 系统与配置

| 命令 | 说明 |
|---|---|
| `wing reload` | 热重载配置（config / hooks / commands / providers / skills & rules / 日志级别），逐项返回结果 |
| `wing models` / `wing tools` / `wing agents` | 列模型 / 工具 / 模板（排查「工具名写错」的第一站） |
| `wing config doctor\|list\|get\|set\|unset\|add\|remove\|move\|path` | 设置面读写（网关降级到 setup mode 时也能用；`path` 完全离线） |
| `wing acp [--agent A] [--model M]` | ACP 服务端（stdio） |
| `wing tui [--host H] [--port P] [--dump-config [--show-secrets]]` | TUI；`tui` 是默认子命令，可省略 |

## 4. 典型编排脚本

### 4.1 派发 → 不阻塞等 → 醒来读结果

```sh
cd /path/to/worktree                       # workspace = 进程 cwd，必须先 cd
SID=$(wing run --json \
        --tools "Bash,Read,Write,Edit,Grep,Glob" \
        --tag executor --tag task=my-task \
        -p "$(cat /tmp/executor_prompt.md)" | jq -r .session_id)

# ……干别的。子会话收口（或提问）时，我的会话收到一条普通用户消息：
#   [wing] session <SID> finished (subtype=success, turns=41, 3902.1s)
#   Last message: ……（最后一条 assistant 文本）
#   Inspect:   wing tail <SID>
#   Continue:  wing run -r <SID> -p "..."

wing tail "$SID" -n 20 -t content                  # 醒来先读最后回复
wing info "$SID" --json | jq '{status, model, tools}'
```

### 4.2 我就是要阻塞等

```sh
wing wait "$SID" --timeout 3600 --json \
  | jq '.results[] | {session_id, status, subtype, is_error}'
```

`--timeout` 只是上限（全部 idle 就立刻返回），且 wait 是幂等的——可以反复 wait、分批 wait。任一会话 `is_error` → 退出码 1（**放在管道里**时先 `set -o pipefail`，否则 `$?` 读到的是 `jq` 的）。

### 4.3 回答子会话的提问（Ask）

```sh
wing asks "$SID" --wait 600 --json        # 等到一个在挂的 Ask（窗口内没有 → 非零退出）
# → {"session_id":"…","status":"waiting",
#    "asks":[{"tool_call_id":"call_abc","questions":[
#       {"id":"dangerous_command","header":"Dangerous command","question":"…Proceed?","multiSelect":false,
#        "options":[{"label":"y","description":""},{"label":"n","description":""}]}]}]}

# 答复 = 每题一行 `<header>: <答案>`（多选以 ", " 连接 label 原文；header 见上面 questions[])
wing run -r "$SID" --tool-call-id call_abc -p "Dangerous command: y"
```

回答这一步**不会**再登记 notify（输出 `off (answering an ask: …)`）：派发时那条订阅还在，够了。
它同样不报告发送方——答复正文要逐字节干净地交给工具（见 §3.2）。

### 4.4 定时自唤醒（心跳）

```sh
wing wake --in 15m -p "回来看一眼 CI"                        # 一次性
wing wake --every 30m -p "轮询队列；没有新活就只回一行 idle"   # 周期，从 now 起算
wing wake --daily 07:00 --times 7 -p "morning triage"        # 每天本地 07:00，共 7 次
wing wake --list                                            # 还活着的
wing wake --cancel 7
```

`--times` 只对周期型（`--every` / `--daily`）合法；`--in` / `--at` 本来就是一次性。改时间 / 改 prompt = 取消旧的再建一条（没有「编辑」语义）。

### 4.5 用 fork 克隆自己（上下文交接）

```sh
CLONE=$(wing fork "$WING_SESSION_ID" --at current --json | jq -r .session_id)
wing run -r "$CLONE" -p "你是被 fork 出来的执行者：上下文里的背景就是全部前情，现在去做 X"
```

克隆继承**那一刻**的整条链（`--at current`；也可以 `wing branches` 挑节点），比写长篇 prompt 可靠；代价是上下文更大、token 更贵，且父会话后续的改动不会同步过去。

## 5. 常见坑

1. **Bash 工具的 30s 默认 timeout 会杀掉 `wing wait`**：会话不受影响，但你白等一轮。显式给 `--timeout`，并把 Bash 工具 timeout 设得比它大（如 `--timeout 3400` + 工具 3700）。更省的办法是别 wait：用 `wing run` 的 notify 或 `wing watch`。**但不要用 `sleep` 等会话**——唤醒被压在工具结果边界里，睡多久就白等多久。
2. **忘了 `cd`**：session 的 workspace 就是 `wing run` 进程的 cwd。派发前 `cd <目标目录>`，事后用 `wing info <sid> --json | jq .workdir` 兜底核对。
3. **`-r` 忽略创建期旗标**：`--tools` / `-m` / `--agent` / `--effort` / `--system-prompt` / `--append-system-prompt` / `--max-turns` 在 resume 路径上都不生效（工具集、模型、模板沿用原会话）。换模板要 `wing update <sid> --agent <name>`。
4. **`wing resume` ≠ `wing run -r`**：前者只是把逐出会话读回内存，不发消息；续跑用后者。
5. **`-w/--watch` 不是 `wing watch`**：前者是 `wing ps` / `wing usage` 上的「每 2 秒刷新」显示旗标（别的子命令不接受它），后者是唤醒订阅。
6. **`-p` 会打开参数过滤器（未知旗标被静默丢）**：`wing run --permission-mode bypassPermissions -p …` 照常派发 `run`，但 `--permission-mode` 连同它的值被当成外部 SDK 旗标丢掉——不报错、也不生效。子命令自己的旗标务必写在子命令之后。（顶层的 `-p` 是另一回事：那会走 stdio 并忽略子命令，见 §1。）**已知旗标写在错的地方则是用法错误**，不再静默接受：`wing -p … -w` 直接 exit 2。
7. **notify 没有目标是正常的**：root shell 里没有 `WING_SESSION_ID` → `off (no parent session)`，需要 `--notify-to <sid>` 或显式 `wing watch`。
8. **source == target 会被 400 拒**：不能登记「它静息时叫醒它自己」；也**不做防环**（A 订阅 B、B 订阅 A 会互相唤醒，这是使用者的事）。
9. **归档会取消触发器**：source 或 target 进归档区 → 相关触发器 `canceled`；长期订阅别挂在会被自动归档（默认 90 天）的会话上，给它们打 `pin` 标签可豁免自动归档。
10. **stdio（`wing -p`）没有 notify**：它是阻塞式前端，调用方本来就在等。
11. **`--list` 不按 kind 过滤**：`wing watch --list` 也会列出 timer 触发器（反之亦然），看 `KIND` 列区分；`--cancel` 同理只认 id。
12. **`wing wait` 不会因为「子会话提问」而返回**：它只认 `idle` / `inactive`，而提问中的会话状态是 `waiting`（优先级高于 `working`）——长 `--timeout` 会变成盲等，ask 唤醒在目标忙碌时也只进 inbox。超时后先 `wing asks [--wait]` 看有没有在挂的提问，答完再重 wait（wait 幂等）。
13. **`wing ps` 默认不再逐行列出子会话**：一行一个任务 + `CREW` 汇总列，三个筛选旗标（`--all` / `--tag` / `--parent`）的行集口径见 §3.3。要逐行看 crew 用 `--parent <sid>`（那一层没有 rollup，一行就是一份 crew）、要整棵树（带前缀，能看出后代落在谁下面）用 `--tree`、要旧的全量平铺用 `--flat`；解析人类表格的脚本改用 `--json`。
