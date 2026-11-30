# 会话唤醒（wake）：订阅收口 / 提问、定时心跳与内置信封

> 本页是这条特性的**产品语义参照点**：什么情况会叫醒谁、时间怎么算、信封长什么样、
> 边界在哪。实现落点：后端 `libs/core/wing/wake/`（L3）+ `gateway/routes/wake.py` +
> `wake_trigger` 表（`wing/db` migration v2）；前端 `crates/wing/src/cmd/{watch,wake}.rs`
> 与 `wing run --notify*`。

## 1. 产品语义

`wing run` 派出去的子会话做完就没人知道了：要么 `wing wait` 阻塞（只认 `idle` / `inactive`），要么人工盯着 `wing ps` / `wing asks`。唤醒是
**第三种姿势**——「登记一次，然后干别的」：某件事发生时，把一条**普通用户消息**投进我关心
的那个会话（开着 TUI 的会话会把它渲染成用户消息，因为投递带 `request_id`）。

一件事 = 一条**触发器**（`wake_trigger` 行），两种 `kind`：

| kind | 由什么驱动 | 订阅/排期字段 |
|---|---|---|
| `session` | 事件：source 会话收口（`TurnResultEvent`）/ 提问（`AskEvent`） | `source_session_id` + `on_events` |
| `timer` | 时间：`spec` 算出的 `next_fire_at_ms` | `spec` + `next_fire_at_ms` |

| 情形 | 行为 |
|---|---|
| source 收口（`TurnResultEvent`，任意 subtype） | 唤醒 target；done 配额 −1；信封带 subtype / 轮数 / 耗时 / 最后回复 |
| source 收口，但**这一层还会自己再动**（§1.2） | **押住**：不投递、不扣配额、保持武装；它下一次收口时重新判 |
| source 提问（`AskEvent`，`state=pending`） | 唤醒 target；**不消耗** done 配额；信封带 `tool_call_id` + 问题与选项。ask 的**结算记录**（`answered`/`cancelled`/`expired`/`interrupted`，见 [ask.md](ask.md)）不是一次新的提问，**不触发** |
| source 被 interrupt | **不触发**（中断不发射 `turn_result`，既有口径） |
| done 信封送达且配额归零 | 整条触发器立刻终结（`state=done`），不再留 ask 空转 |
| target 忙碌（working / waiting） | 消息进 inbox（drain-and-merge），不打断、不丢 |
| target 已逐出 | 投递自带水合（`ensure_loaded`），无需特殊处理 |
| target 已归档 / 不存在 | `state=failed` + 一行 warn；不重试、不影响 source |
| source 或 target 被归档 | 该会话相关的触发器一并 `canceled`（显式归档与自动归档都算） |
| 创建期校验 | source / target 都必须可解析（不水合）；登记即**持久性承诺**：草稿（第一条用户消息之前）就地物化，否则重启后投递必然失败；`target == source` → 400；一次性 spec 带 `times` → 400 |
| 防环 | **不做**（用户明确决定）：A 订阅 B、B 订阅 A 会互相唤醒，这是使用者的事 |
| 保留期 | **不做**清理（先观察体积） |

**同一订阅重复登记 = 刷新，不是新增**：`kind=session` 的触发器以 `(source, target, on_events)`
为身份（`on_events` 用**规范形**：固定先 `done` 后 `ask`，`ask,done` 与 `done,ask` 是同一条订阅）。
刷新时 `times` 与 `prompt` 都是**三态**——不给 = **保持不变**，显式给了才覆盖。隐式登记
（`wing run -r` 的 notify）两者都不带，所以既不会把 `wing watch --times 3` 剩下的配额降级成 1，
也不会把 `wing watch -p "..."` 设的自定义正文清回内置信封（想主动清掉只能取消重建）。
被 stall 过的订阅刷新后重新武装。

**例外：身份含 `on_events`** —— `wing watch X --on done` 与隐式缺省的 `done,ask` 是**两条不同的
订阅**（意图不同：只要收口 vs 收口与提问都要）。同一次收口因此会被投递两封，受目标 inbox 的
drain-and-merge 缓解（多半并入同一轮）。这是刻意的：把「只看 done」与「都要看」合并成一行，等于
让后者的 `ask` 悄悄失效。`POST /api/wake/create` 的响应因此带 `created`（`false` = 本次只是刷新
了既有订阅）——调用方**不得**撤销一条 `created=false` 的订阅，那不是它建的。已存在同三元的 `active` 订阅时，`POST /api/wake/create` **不新增行**，而是把那条刷成
「下一次完成时告诉我」（保留 `id` 与 `fire_count`，配额与 `prompt` 取本次请求的值，清掉
`last_error`）。理由：一条 active 订阅表达的是**状态**，不是队列——多插一行会让同一个提问 /
同一个收口被投递多次（`ask` 从不消耗配额，这个放大在整个提问期间都成立）；父会话若照着两条
信封各答一次，第二次答复会因 waiter 已失效被拒（HTTP 400 或 WS `feedback_waiter_inactive`），
不会另起一轮。`wing run` 在**回答 ask**（带 `--tool-call-id`）时沿用派发时登记的触发器，
输出里会写明 `notify: off (answering an ask: ...)`。

**done 缺省配额是 1**：`wing watch <SID>` 的语义是「它下次静息时叫我」，叫完这条就完成
了。要盯多次用 `--times N`（N 次静息）；只盯提问用 `--on ask`（配额永远不被消耗，等于
常驻订阅）。「静息」的定义见 §1.2——它不等于「它这一轮说完了」。

## 1.2 done = 「这一层不会再自己动了」

单层编排里「这一轮说完了」与「这层交活了」同义；多级体系（manager → scheduler →
executor）里两者分叉：中间层派完一波活就结束本轮，那一次收口照旧投递的话，上层只会看到
"它刚派完"，而真正的终态因为**配额已被消耗**再没有人叫醒它——这不是多一次噪音，是信号
被偷走。

所以 `done` 的判据是**静息**：这一次收口之后，这一层还会不会被叫起来再跑一轮。

- **判据的输入都是已存事实**：①该会话**自己**还会不会再跑一轮（正在跑 / 卡在一个提问上 /
  inbox 里已经排好下一次输入）；②「谁欠谁一次叫醒」的连线——active 且订阅里有 `done` 的
  会话触发器（`wake_trigger` 本来就是这张账本）。它自己会跑就是"还会动"；否则沿连线逆向
  走一遍，撞见第一个会跑的会话就说明这条链还会把它叫起来。实现在
  `libs/core/wing/wake/quiescence.py`（纯函数）。
- **"自己还会跑"包含排队输入**：子会话在它这一轮**结束之前**完成、信封已经排进它的 inbox
  时，`status` 仍是 `idle`（worker 还没开始下一轮），但那一轮一定会跑——只看状态会把中间轮
  的 done 投出去，而那正是本节要修的那个坑的另一半。
- **押住 ≠ 丢弃**：不投递、**不扣配额**、触发器保持武装。它下一次收口会重新判，而"下一次
  收口"由机制自己保证——只要那条唤醒线还在武装，子会话的收口就会沿图把它叫醒。于是整条链
  **自底向上收敛**，一次静息都不需要额外定时器（也没有超时兜底：不收敛 = 那棵树本来就有
  重活，或者说它自己有自己的想法）。押住这件事在 `--list` 里看不出来（行仍是 `active`、
  `fire_count` 不动）；排查"为什么没被叫醒"看日志
  `wake: held done for <sid> (it is still moving)`。
- **`timer` 不参与**：心跳 / 定时自唤醒是「到点叫醒」的计划，不是「这一层还有活没干完」。
  计进来会让一棵带心跳的树永远不静息，所以一个 `wing wake --in 30m` 的自唤醒**不会**让这
  一层被押住——它照样可能在你还没收尾时收下一条 done。
- **`ask` 不参与**：`--on ask` 是常驻订阅（提问不消耗配额，一条订阅可能活很久），把它算进
  "还会动"等于让那棵树在整个订阅期内都不静息。代价是反方向的：只被 ask 连线挂着的中间层，
  可能在你还没收尾时就送来一条 done（它下一次被叫醒确实来自一个提问，而那条唤醒不在图里）。
- **没有唤醒线连着的子会话看不见**：`--no-notify` 派发的子会话收口不叫醒任何人，于是
  "这层不会再动"在机制上确实成立——判据如实回答会发生什么，不猜意图。
- **本进程已 stalled 的连线不进图**（§9 的"记账写失败"）：那条线不会再有投递，当成"还会动"
  会把整棵树挂住。
- **无防环**（§9）：A 订阅 B、B 订阅 A 时递归由 visited 收敛，绕回来一律按"不会再动"
  处理（宁可早一次投递，也不要把唤醒永久挂住）。

代价是时间上更晚、语义上更保守：中间层故意留一个长跑子会话、但自己已经交付的情形，
上层要等到那棵子树静下来才会被叫。要"派完就报"，就让中间层阻塞在工具调用里等（那时它是
`working`，压根不产生 `turn_result`），或者由它显式上报终态。

**押住之后不再重判的情形**——"下一次收口"其实没了：

- **进程重启**：押住是纯内存里的决定（不落库），`start()` 只补偿 timer；重启后那条触发器仍
  是 `active`、配额还在，但要等 source 下一次收口才会重新判；
- 叫醒它的那条订阅被 `--cancel`、源头或目标被归档（`cancel_for_session`）、那个子会话被
  interrupt（中断不发射 `turn_result`），或者它卡在一个永远没人回答的提问上。

这些情形下谁也不会再叫它一次。给它发一条消息（或 `wing run -r <sid> -p "..."`）跑完一轮，
判据就会重新判一次。这个边界是刻意用「不做超时兜底」换来的（§9）。

## 2. 时间语义（`kind=timer`）

| CLI | spec（存库字符串） | 次数 | 首轮 |
|---|---|---|---|
| `--in 30m` | `in:30m` | 1 | now+30m |
| `--at "2026-03-01 09:00"` | `at:<local iso>` | 1 | 该时刻（已在过去 → 下一 tick 立即触发） |
| `--every 30m [--times N]` | `every:30m` | N（缺省 ∞） | now+30m（不按墙钟对齐） |
| `--daily 07:00 [--times N]` | `daily:07:00` | N（缺省 ∞） | 下一个本地 07:00（已过则明天） |

- 时长语法：`30s` / `10m` / `2h` / `1d`，可组合 `1h30m`。CLI 与网关**各自**校验一次
  （手误在本机就报，不必等一次网关往返）。
- 时区：网关宿主本地时区；库里 `next_fire_at_ms` 存 epoch 毫秒（与时区无关），
  wire 上投影成本地 naive ISO（与 `last_turn_end` 同口径）。
- **夏令时**：`daily` 按本地墙钟的 `HH:MM` 解析（`datetime.replace` + `timestamp()`），
  于是跳变日会吃一次形变——春季 02:00→03:00 那天 `daily:02:30` 落在本地 `03:30`，
  秋季回拨日的 `daily:01:30` 只在第一次出现（下次是次日 01:30，相隔 25h）。行为可接受
  （不崩、不重复、不连发），一年两次、且只影响落在跳变窗口里的墙钟时刻。
  `every` 是**绝对间隔**（`1d` = 86400 秒），不受夏令时影响。
- **推进一律从 now 起算**：`every` 的下一次 = 触发时刻 + 间隔，`daily` 的下一次 = now
  之后的下一个本地 HH:MM。慢一拍、机器休眠、进程重启都不会「补发一串」。
- `remaining_done` 是**剩余触发预算**，含义按 `kind` 分岔：`session` = 还能送几次 done
  信封；`timer` = 还能触发几次（`NULL` = 无限）。表结构只有这一个预算列。
- `--times` 只对周期型合法：`in` / `at` 本来就只触发一次。

## 3. 重启恢复（错过补偿）

排期只存在 `wing.db`：进程内状态全丢，恢复只能读库。网关启动时（调度循环的第一棒）
扫一次 `active AND kind='timer' AND next_fire_at_ms <= now`：

- `in` / `at`（一次性）→ **立刻补发一次**，然后 `done`。不补就永久丢了——停机窗口里的
  触发没有任何其它补偿方；
- `every` / `daily`（周期型）→ **不补发**，`next_fire_at = advance(now)`（从启动时刻重新
  对齐）。错过的 tick 一律不追。
- 多条 missed 也不会连发：一次性只有一次投递，周期型一次都不投。

`session` 型触发器不需要补偿：它订阅的是**未来**的事件，进程重启后照样收。

## 4. 内置信封

投递内容（`prompt` 为空时）：

```
[wing] session <sid> finished (subtype=<subtype>, turns=<n>, <dur>s)

Last message:
<最后一条 assistant 文本，截断 2000 字符；无正文写 "(no text)">

Inspect:   wing tail <sid>
Continue:  wing run -r <sid> -p "..."
```

```
[wing] session <sid> is waiting for your answer (tool_call_id=<id>)

Question:
- [<header>] <question>  (<option1> / <option2> ...)

Answer: wing run -r <sid> --tool-call-id <id> -p "<header>: <answer>"
```

每题一行；多问时 `-p` 也按 `<header>: <answer>` 逐行。Bash 危险命令确认也是单问题的
同一形态（header 固定为 `Dangerous command`，选项 `y` / `n` / `yolo`，答复形如
`Dangerous command: y`）。


```
[wing] scheduled wake (<spec>, #<n>)

<prompt 原文>
```

用户给了 prompt 的 `session` 型触发器 → 正文**原样发送**（不做任何模板替换）。`timer` 型的
prompt 是必填，它总是出现在 `#<n>` 出处行的下面。

一个例外（属于投递通道的既有语义，不是信封）：prompt 以 `/` 开头且命中已注册的 prompt
命令时，会话的入站路径会把它当命令展开（`sm._post` 的行为，与用户手打命令完全一致）。
写 `/status` 这样的 prompt 时，目标会话收到的会是展开后的文本。

## 5. HTTP（`routes/wake.py`，3 个）

| 方法 | 路径 | 说明 |
|---|---|---|
| POST | `/api/wake/create` | body：`kind`（`session`\|`timer`）、`target_session_id`、`source_session_id?`、`on_events?`、`spec?`、`prompt?`、`times?`；响应 `{wake: WakeInfo}` |
| GET | `/api/wake/list` | `?all=true` 含已终结；响应 `{wakes: [...]}` |
| POST | `/api/wake/cancel` | body `{id}`；响应 `{ok, canceled}` |

错误映射：会话 / id 不存在 → **404**；非法参数（kind / spec / on_events / 自指 / times
组合）→ **400**；`wing.db` 不可用（唤醒整体未武装）→ **503**。

`WakeInfo` 字段：`id, kind, target_session_id, source_session_id, on_events, spec,
prompt, state, fire_count, last_fire_at, last_error, created_at, next_fire_at`（`last_fire_at` /
`created_at` / `next_fire_at` 三个时间字段是本地 naive ISO，`null` = 不适用；终态的 `next_fire_at`
恒为 `null`）。

`cancel` 一个已终结的触发器 = `200 {ok: true, canceled: false}`（幂等 no-op，不是错误）。

## 6. CLI

```sh
# 会话型：它收口 / 提问时叫我
wing watch <SID> [--to <SID>] [--on done,ask] [--times N] [-p TEXT] [--json]
wing watch --list [--all] [--json]
wing watch --cancel <ID> [--json]

# 时间型：到点叫我
wing wake (--in 30m | --at "2026-03-01 09:00" | --every 30m | --daily 07:00) \
          -p TEXT [--times N] [--to <SID>] [--json]
wing wake --list [--all] [--json]
wing wake --cancel <ID> [--json]

# 派活时顺手登记（默认开）
wing run -p "..." [--no-notify] [--notify-to <SID>] [--notify-on done,ask] [--notify-prompt TEXT]
```

- **目标缺省 = `WING_SESSION_ID`**（agent 的 shell 里有，见
  [session-lineage.md](session-lineage.md)）。显式命令（`watch` / `wake`）两者皆无 →
  exit 1 且消息可行动：`no target session: set WING_SESSION_ID or pass --to <sid>`；
  `wing run` 的隐式默认两者皆无 → **静默关闭**，文本输出 `notify: off (no parent session)`。
- `wing run` 的 notify 注册在 **发 prompt 之前**（子会话极快收口也漏不了），send 失败时
  best-effort 取消**本次新建**的触发器（响应 `created=false` = 只刷新了既有订阅，那一条不撤：
  它是用户显式建立的，撤掉会连同配额与正文一起销毁）；注册失败（网络 / `--notify-to` 指向子会话本身
  被 400 拦下）只 warn，`run` 不失败（与血缘的软机制同款）。
- 改时间 / 改 prompt = 取消旧的再建一条（没有「编辑」语义）。
- **stdio 参数过滤器**（`stdio::filter_unknown_args`）：`main.rs` 在 clap 之前按原始 argv
  判 stdio 模式（出现 `-p` 就算），所以 `wing wake --in 30m -p ping` 也会走那层过滤器。
  它现在认识**全部子命令 flag**（同名以顶层为准），于是这类子命令专属 flag 不会被当成
  外部 SDK flag 丢弃；放错位置的已知 flag 由 clap 响亮拒绝，而不是静默变成另一次调用
  （`-p` 在顶层与子命令上都有，就是这条兼容面的由来）。

## 7. 后端结构（`libs/core/wing/wake/`，L3）

```
spec.py        spec 语法 + 时间推进（纯函数，无 I/O）
model.py       WakeKind / 状态常量 / on_events 解析 / WakeTrigger（行 ↔ 对象）
store.py       WakeStore —— wake_trigger 的 SQL（唯一 SQL 处；走 wing.db）
envelope.py    信封渲染（纯函数）
quiescence.py  done 的静息判据（纯函数：状态 + 唤醒连线 → 还会不会再动）
scheduler.py   WakeScheduler —— 单 asyncio task + 可注入时钟 + notify()
ports.py       WakePorts Protocol（session_exists / is_archived / session_will_run_again / deliver）
service.py     WakeService —— 校验 / 生命周期 / 事件分发 / 投递 / 重启恢复
```

两条结构性选择：

- **窄 ports 而非直接依赖 runtime**：`wake` 是 L3，投递必须走 `runtime.post`（L4）、
  静息判据要读运行时事实。组合根（`WingRuntime._RuntimeWakePorts`）把这四个方法接上；
  `wake` 因此不 import `runtime` / `gateway`，也不持有会话对象——它需要的每一条运行时
  事实与每一个副作用都只有 ports 这一条通道，全部生命周期能用假 ports 在 pytest 里确定性
  覆盖。
- **`install()` 与 `start()` 分开**：`install()`（订阅 EventBus、DB 不可用就不武装）由
  `WingRuntime.__init__` 调用（那里没有事件循环）；`start()`（起调度 task，第一棒是重启
  恢复）由 gateway lifespan 调用，与 `BackgroundScheduler` / `SessionReaper` 同层。

事件路径的硬约束：EventBus 的订阅者**同步执行**，因此 handler 只判类型 + `create_task`，
绝不在 emit 调用栈里投递——source 的收口记录先落地，target 的一整轮 LLM 落在下一个 tick。

## 8. 归档联动

`WingRuntime.archive_session` / `archive_stale_sessions` 成功后调
`wake.cancel_for_session(sid)`（source 或 target 命中即 `canceled`）。联动只能发生在
`runtime.py`（L4）：`session_manager` 不反向依赖 `wake`。

## 9. 已知边界与取舍

- **TUI 不展示**待唤醒列表（`wing watch --list` 是唯一的查看口）；
- **无防环**：互相订阅会互相唤醒，日志里能看到事实，不做拦截；
- **无清理 / 保留期**：`wake_trigger` 只增不删（先观察体积）；
- **DB 不可用 = 唤醒整体不武装**：`wing.db` 打不开时 `install()` 只留一行 ERROR，创建
  回 503，列表为空，网关照常跑（与审计同款降级姿态）；
- **stdio（`wing -p`）不加 notify**：它是阻塞式前端，调用方本来就在等；
- **`wing wait` 不变**：作为「我就要阻塞等」的显式选择保留，它仍按 `idle` / `inactive`
  判定（不看子树是否静息）。要"等整棵树"就用唤醒（§1.2 的语义）；`wait` 提前返回是它的
  既有口径（`cmd/wait.rs` 的模块文档写明了"idle 即完成"）；
- **一台机器一个网关**：定时触发没有「认领」语义（`due_timers` 是纯读），同一个
  `WING_HOME` 上跑两个网关进程时，两条进程都会投递同一条到点的 timer 触发。部署假设
  与 `AGENTS.md` 的 worktree 纪律一致（本机只应存在一个网关）；
- **被 stall 的触发器在 `--list` 里仍显示 `active`**（状态机对外仍是封闭的四值，没有
  "stalled"）：看到 `NEXT` 在过去、日志里有 `wake: #N stalled` 就是它，`--cancel` 能把它清掉；
- **先投递、后记账**：投递链当前全程同步（没有挂起点），所以"读到写入"之间没有交错；
  将来若投递链里出现 await（锁 / 远程 target / await 式水合），预算就可能被超发一条
  （记账原子化只解决"永不终结"，不解决"多投一条"）；
- **记账写失败 = 本进程不再重试**：`wing.db` 的写是"失败即静默返回 `False`"的契约，
  投递成功但记账没落库时，那条触发器会被撤出调度（一行 ERROR，本进程内不再触发），
  而不是每 10ms 重投同一条消息；重启后按库里的旧排期重新判断。
