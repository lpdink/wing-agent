# Ask：提问与结算（两个事件类型的契约）

一次「agent 问用户问题」在链上是**两条不同类型的记录**：`ask`（提问发生，waiter 挂着）+
`ask_settled`（这次提问怎么收场的）。本文是这条链路的完整契约——后端怎么产出、重放怎么
过滤、前端怎么渲染。**前端只从事件渲染，不得拿 ask 去关联 tool_calls / 工具结果**：那是
跨源耦合，且 Bash 确认 / cancel / 超时这三种收场反推不出来。

本文是**有转录面的前端**（TUI / web（wing-app））照抄的契约，可独立阅读；ACP 与编排
脚本只需 §1–§4.4 里「只有 `ask` 可答」这一条。

## 1. 事件形状（唯一权威）

`libs/core/wing/event/react.py`：

```python
class AskEvent(WingEvent):              # 提问：这一轮还开着
    type: Literal["ask"] = "ask"
    tool_call_id: str = ""
    questions: list[dict]               # AskQuestion.model_dump(by_alias=True) 列表

AskEndState = Literal["answered", "cancelled", "expired", "interrupted"]

class AskSettledEvent(WingEvent):       # 结算：这一轮怎么收场的
    type: Literal["ask_settled"] = "ask_settled"
    tool_call_id: str = ""
    questions: list[dict]               # 再带一份（结算必须自包含）
    state: AskEndState                  # 必填
    answer: str | None = None           # 仅 answered；None 时线上没有该键
```

- `questions` 的元素形状是 `AskQuestion`（`id` / `header` / `question` /
  `multiSelect` / `options[{label, description}]`）——`AskUserQuestion` 与 Bash 危险命令
  确认**共用**这一种形状（一次确认 = 一条单选题）。
- **为什么必须分成两个类型**（而不是给 `ask` 加一个 `state` 字段）：
  1. `ask` 的形状与含义**一个字节都没变**——改动前写下的 `history.jsonl` 照常加载，
     不需要任何读侧分支（给旧类型加必填字段会让旧记录加载失败，加缺省值又等于留一条
     兼容债；两种都不需要了）；
  2. **非法状态在类型上不可表示**：`AskEndState` 里没有 `pending`——"还开着"就是
     `ask` 事件本身。没有"state 写错成 pending 的结算记录"这种状态可被表达出来。
- `state` **必填且严格**：客户端（Rust）的 `AskEndState` 没有缺省值，缺键或未知值 =
  版本错配，整条事件解码失败。所以**新增一个结算态 = 破坏性协议变更**，必须三端同版本
  一起发；不要把它当兼容性 bug 修。
- `answer` 为 None 时线格式上**没有该键**（与 `wire_dump` 的既有 null 剥离一致），
  所以 `answer` 的判据是键的存在。

### 一次 ask 轮次 = 两条记录

| 记录 | 何时发 | 字段 |
|---|---|---|
| `ask` | 工具调 `ctx.ask_feedback()` 时（waiter 注册前后） | `tool_call_id` + `questions` |
| `ask_settled` | 这次 ask 结束时（**恰好一条**） | `tool_call_id` + `questions` + `state`（answered 才有 `answer`） |

两条记录**共用** `tool_call_id`，结算记录**再带一份 `questions`**：结算记录必须
**自包含**——只凭这一条就能渲染出问题与答案，不必回头找 `ask` 记录配对（那等于把耦合
换个地方）。`ask` 记录不被改写（append-only：它是「当时确实提问了」的事实）。

## 2. 四个结算态

`AskEndState` 只有四个值（**没有 `pending`**：还没收场就是 `ask` 事件本身）。

| state | 含义 | `answer` |
|---|---|---|
| `answered` | 用户答了（含 Bash 确认答了但选项不认识——那是「这轮 ask 结束了」，工具可以再问一轮） | 答复原文，逐字 |
| `cancelled` | 用户点了取消（前端回写 `__wing_ask_cancelled__` 哨兵） | 无（哨兵**不外泄**） |
| `expired` | 等到 `FEEDBACK_TIMEOUT` 超时 | 无 |
| `interrupted` | 轮次被打断 / waiter 被丢弃 | 无 |

发射点唯一：`WingAgent.ask_feedback`（所有 ask 的唯一漏斗）的退出路径
（`agent/core.py::_settle_ask`）。结算走 sink 的降级窗口（落盘失败降级为日志，绝不把
原始异常换成落盘错误）；`interrupted` 里"不是取消、也不是超时"的那一支会额外记一条带栈
的 ERROR——否则内部 bug 与"被用户打断"在日志里长得一模一样。

### 答复原文的形状

`answer` 是用户答复的**原文**，逐行 `header: answer`（面板的 tab label 作前缀；多选 =
选项 label 以 `", "` 连接；未答 = `(user did not answer)`）。剥前缀的规则与后端
`ask_user._answer_text` 相同：第 i 行对应第 i 问，剥掉 `header: ` 或 `id: ` 前缀；没有
前缀的行原样使用。

## 3. 重放规则（`ContextManager.get_active_events`）

- `ask_settled` **一律下发**：它是链上的事实，前端据它渲染已结算卡。
- `ask` 按 `pending_ask_ids`（= `Inbox._feedback_waiters` 的键集合）过滤：只下发
  **仍挂着**的提问（回一条失效的记录会渲染出活卡，用户回答进虚空）。
  调用方没给待答集合（`None`）= 一条 `ask` 都不下发。

**`ask` 只下发该 `tool_call_id` 的最后一笔记录**：Bash 确认的重问复用同一个 id，链上是
`ask → ask_settled → ask → ask_settled`，而 waiter 集合只有键（不看轮次）。不做这层归并，
重放会把上一轮那条**已被结算取代**的提问也下发，前端就为它注册出一个答完的幽灵面板
（键盘归旧轮、答复发给下一轮）。

因此：一条已答的 ask 在一次快照里只出现**一条**记录（`ask_settled`）；一条仍在等的 ask
出现 `ask` 那条；重问序列出现「上一轮的结算 + 本轮的 `ask`」。并发多条 ask 时各自独立
（同一客户端可能同时收到「一问已答 + 一问等答」）。

**已知边界**：崩溃残留的 `ask`（进程被杀，`ask` 记录后面没有结算记录）**不可见**——链上
那条不在 waiter 集合里。读路径不写盘（不引入「加载期补写结算」这种写路径）。这是刻意的
保守行为，不是 bug。

代价要摆明：因为 `AskUserQuestion` 的**工具卡也不渲染**（§4.1），这种会话恢复后转录里
连"agent 曾在这里问过一个问题"的痕迹都没有（改动前至少还剩一张 `⦁ AskUserQuestion`
卡片）。同一条不可见同样出现在结算落盘降级时（磁盘故障 → 链上只有 `ask`）。

**升级说明**：改动前写下的历史里的 `ask` 记录与"崩溃残留"形状完全相同（有 `ask`、无
结算记录、不在 waiter 集合里），所以升级后那些会话原有的 ask 卡**也不再显示**。这是本
设计的代价，不是 bug（0.x 不提供兼容）；按项目版本原则三端同步升级即可。

## 4. 前端渲染契约

### 4.1 一张 ask 只留一张卡

`AskUserQuestion` 的**工具卡不渲染**，它的卡就是 ask 事件的那张。抑制面覆盖六个落点：
live 的 `tool_call_stream` / `tool_call` / `tool_call_result`（结果不得凭空补一张孤儿卡 /
不得触发"拿到结果就移除 ask 卡"）+ `handle_tool_result` 早退，resume 的
`replay_messages` 的 `tool_calls` 循环与它对应的工具结果；六处共用**同一个判据**
（`app::draws_tool_card`），漏一个落点不会被编译器发现，所以规则只有一处。Bash 危险
命令确认仍保留 Bash 工具卡（确认卡是它之外的临时卡）。

按这张卡的 `tool_call_index` 寻址的一切（工具耗时、diff 锚定、工具结果回填）必须对
「卡不存在」安全（no-op），**不得凭空补一张**。

### 4.2 `ask`：可交互卡

建 `AskPanel`（tab 栏 + 当前页 + footer 键位提示），注册进待答队列。**注意力是强制的**
（TUI 的取值：抢占键盘 / 状态为 `blocked` / 未聚焦时桌面通知 / 滚到底；其它前端给等价物）。

答复经 `POST /api/session/send` + `tool_call_id` 定向解析 waiter。

**`questions` 为空的 `ask` 必须立刻回 cancelled**（`ASK_CANCEL_CONTENT`），并留一行提示，
**不要**渲染空表单：空表单会抢键盘、回一个空串（非法选项，后端会重问），而什么都不做会让
这一轮一直挂到 `FEEDBACK_TIMEOUT`（6000 秒）。生产者目前不会发空 ask（`AskUserQuestion`
校验 ≥1 问、Bash 恒 1 问），但 `ctx.ask_feedback` 是工具上下文的一部分——远程工具能发。
同一个输入在 live 与 resume 两边留下**同一行**提示（重放时由那条 `ask_settled` 负责）。

### 4.3 `ask_settled`：只读的问答记录

**同一入口**：live 事件与 resume 重放都调用 `ChatView::settle_ask`（TUI）；其他前端照此
实现。它做两件事：

1. 按**链序**找到**最老的一张未结算**同 id 的卡，把它改成结算态（不注册进待答队列、
   不抢键盘、不通知）；
2. 找不到未结算卡时，用该事件自带的 `questions` **补一张已结算卡**，放在**这条 ask 所在
   那次工具调用的位置**——即 `tool_call_id` 指向的那次调用（`AskUserQuestion`，或 Bash
   危险命令确认的那次 **Bash** 调用）所在消息的全部 cell 之后，也就是 live 里卡片出现的
   地方；**不是**追加到转录末尾，否则 resume 的会话读起来会把问答记录排到回答它的那段
   文字之后。

**结算记录到达时必须收回已经打开的可交互面**：如果这条 ask 的面板还在待答队列里（用户
没答就超时 / 被打断，或用另一个客户端答完了），必须同时把它摘出队列、关闭模态、复位
状态指示。只做"不新增交互"是不够的——那个浏览器里的模态会一直开着，用户还能提交，而
提交会拿到 `feedback_waiter_inactive`（waiter 早就没了）。

「未结算」的判据是**这笔记录没被结算事件认领过**，不是「本地是否已答」：用户点 Submit
的瞬间面板就变终态了，但它的 `ask_settled` 随后才到，此时它仍必须能被认领。

**Bash 重问的成对序列**：Bash 危险命令确认的重问复用同一个 `tool_call_id`，链上是
`ask → ask_settled → ask → ask_settled`。所以必须按下标/链序配对（结算最老的一张未
结算卡），不能按「最新同名」。

**已结算卡的布局**（用户拍板）：

```
? 配色方案 > 测试项                     ← tab 栏保留（header 序列，无 Submit tab）
                                        
配色方案                                ← 每题一段：题头（header，dim/bold）
这周的额度往哪烧？可以多选…              ← 问题原文（markdown，按宽度换行）
  → 清小 bug 包（#262/…）                ← 答案（与问题按序配对；多选一选项一行）
  → crash-safety 红线（#103+#149 合流）
                                        
测试项
多选交互要不要？
  → (user did not answer)               ← 占位（dim）
                                        
✗ / ⏱ 状态行（仅非 answered 时；answered 没有这一行）  ← 见下
```

- 答案配对（**权威实现在后端 `ask_user._answer_text`，前端必须逐字对齐**）：先把整段
  `answer` **trim**，再按行切分；第 *i* 行 ↔ 第 *i* 问；只剥**该问的 tab label 前缀**
  （`header`，缺省 `id`，即 `<label>: `），没有该前缀的行原样使用；**中间的空行保留**
  （它也占一个下标，不能因为过滤空行让后面的答案整体前移）。行数少于问题数时其余按未答
  显示（`(user did not answer)`，dim）；`answered` 但答复为空（或只有空白）等于「什么都没
  答」，每题都显示占位。判例：

| `answer` | 配对结果 |
|---|---|
| `配色方案: 深色\n测试项: 多选, 预览` | 问0=`深色`；问1=两行（多选按 `", "` 拆） |
| `配色方案: 深色\n\n名字: wing` | 问0=`深色`；问1=空（渲染为空）；问2=`wing` |
| `\n配色方案: 深色` | 前导空行被 trim 掉：问0=`深色` |
| `""` / `"   "` | 每题都是 `(user did not answer)` |
| `裸答案` | 问0=`裸答案`（无前缀，原样）；其余未答 |
| `配色方案: 深色\nline2`（1 问） | 问0 两行：`深色` / `line2` |
| `配色方案: 深色\nline2\nline3`（2 问） | 问0=`深色`；问1 两行：`line2` / `line3` |

**行数多于问题数**时，多余的行**夹逼进最后一问**（后端 `_answer_text` 用
`questions[min(i, n-1)]` 取前缀，逐行输出；前端把它渲染成该问的多行 `→`）——不是丢弃。
行边界与 Python 的 `str.splitlines()` 一致（`\r` / `\x0b` / `\x0c` / `\x1c`–`\x1e` /
`\u0085` / `\u2028` / `\u2029` 都算换行，`\r\n` 只算一次）——外部客户端（ACP 自由文本、
`wing run -p "多行答复"`）能送来这种形状。

- 结算记录的 `state` 决定结尾一行：`answered` → 没有；`cancelled` →
  `✗ Cancelled — the agent was told you cancelled.`；`expired` →
  `⏱ No answer — the ask timed out.`；`interrupted` → `✗ Interrupted before an answer.`
  （三种都仍显示问题原文，且**不**给未答问题补占位）。
- 未选中的选项**不**列出（只显示选中答案），不伪造标记；不显示 footer 键位提示。

### 4.4 只有 `ask` 是「待答」

`wing asks`（含 `--wait`）、ACP 的 `classify` / `default_answer`、任何「等下一个 ask」
的轮询都只认 `ask` 事件——`ask_settled` 是另一支事件类型，天然落不到这些分类里。结算是
历史：它的 `tool_call_id` 解析不到任何 waiter。ACP 侧尤其如此——ACP 没有「历史卡片」的
概念，结算记录只是噪声。

## 5. 代码坐标

| 关注点 | 位置 |
|---|---|
| 两个事件类型 / `AskEndState` | `libs/core/wing/event/react.py` |
| 结算发射点（唯一漏斗） | `libs/core/wing/agent/core.py::ask_feedback` → `_settle_ask` |
| 重放规则 | `libs/core/wing/context/manager.py::get_active_events` |
| 两个产出方 | `libs/core/wing/tools/builtin/ask_user.py` · `builtin/bash.py::_handle_dangerous_command` |
| 面板模型 / 结算态 | `crates/wing/src/shared/panels/ask.rs`（`AskPanel::settle`） |
| 结算卡渲染 | `crates/wing/src/ui/cells/ask_msg.rs`（`settled_lines`） |
| live 与 replay 的同一入口 | `crates/wing/src/ui/chat_view/model.rs::settle_ask` |
| live 投影 / 重放 | `crates/wing/src/app/projection.rs` · `app/replay.rs` |
| 待答查询 | `crates/wing/src/cmd/asks.rs` · `crates/wing/src/acp/ask.rs` |

## 6. 测试面

- pytest：`libs/core/tests/test_ask_settlement.py`（四条退出路径各恰好一条结算记录 /
  重放规则 / 事件形状）、`test_interrupt_commit.py`（真 interrupt 路径落盘）。
- probe：`libs/wing-probe/scenarios/test_ask_settlement.py`（真网关 + 假 Provider：
  answered / cancelled / interrupted 三条收场 + 快照投影）、
  `test_dangerous_command_confirm.py`（Bash 重问的成对序列）、
  `test_midjoin_sync.py`（中途订阅只看到结算记录）。
- Rust：`crates/wing/src/app/tests/projection.rs`（live == resume 逐字节相等 +**落位一致**
  （AskUserQuestion 与 Bash 确认各一条）、工具卡两条路径都不出现、Bash 卡照旧、重问配对、
  重问 resume 只注册仍 `ask` 的那一轮）、`ui/cells/ask_msg.rs`（四态渲染 + 答案配对）、
  `protocol/events.rs`（两个类型各自的形状 / 缺 state 与未知 state 都解码失败）、
  `cmd/asks.rs`、`acp/ask.rs`（结算记录不会被当成待答）。
- 反向验证过的断言（改坏对应实现就会红）：落位锚点（去掉 → live/resume 顺序不一致）、
  重问配对方向（改成最新优先 → 两轮答案对调）、pending 归并（去掉 → 幽灵面板）、
  结算的 `state` 必填（去掉 → 缺键帧被当合法）、空答复占位、中断必落盘。
