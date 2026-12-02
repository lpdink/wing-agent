# 上下文压缩（compaction）

两条路径、一套口径：

- **自动（early）压缩**：上下文涨到 `context_window_tokens - keep_recent_tokens` 时，
  后台把**触发那次测量覆盖的前缀**算成一份摘要（pending），到 `context_window_tokens` 时
  把它换入消息链——两个阈值之间的那 `keep_recent_tokens` 是留给异步摘要的余量，换入时
  "触发之后新增的那段"正好成为保留区；
- **手动压缩**（`/compact` / `wing compact` / `POST /api/session/compact`）：**全量**压缩
  ——把操作前的整个上下文窗口换成一条摘要，可带一段"保留什么"的侧重指令。
  它是**会话级独占操作**：与 turn 互斥、期间不处理任何输入、可被 interrupt 取消。

代码：`libs/core/wing/context/compaction.py`（阈值 / 切点 / 摘要 prompt / 节点正文的槽位模板）·
`context/manager.py`（pending 状态机 / 换入 / 链改写）· `agent/core.py`（手动路径的准入与
互斥）· `agent/inbox.py`（取出口闸门）。

## 1. token 口径：服务端 usage 优先，估算是兜底

`resolve_context_tokens(messages, server_tokens)` 是**唯一**口径：一次请求组装时，最后一条
可信 assistant 的 `usage.prompt_tokens` 就是"上下文有多大"（服务端说了算），没有才退回
`TokenCounter`（CJK 0.7 / 非 CJK 0.3 的本地估算）。`/api/session/info` 的
`context_stats` 与自动压缩的两个阈值（触发 / 换入）全部走它——否则会出现"面板显示没超、
却触发了压缩"。

**可信**的范围由链上的 `usage_boundary_uuid` 界定（`ContextManager._usage_trust_start`）：
压缩换入 / 手动压缩 / rewind 都会重置窗口，重置之前产生的 usage 度量的是**已经不存在的
窗口**（保留区整条复制时 `usage` 随行，是审计事实，不是当前大小）。读法是"所有可解析
边界里最靠后的那个起点"，边界悬空（被 rewind 剪断 / 日志损坏）则**一条都不采信**、退回
估算并留 WARNING。

已知边界：`TokenCounter.estimate_message` 只估算 message（不含 system prompt 与 tools
声明），而阈值是整个请求的窗口——所以触发与换入两个阈值都锚在服务端 usage 上，本地估算
只在"一条可信 usage 都没有"时兜底（见下）。

换入与新用户输入同时发生时，阈值计算包含这条输入。摘要、重链接保留区和输入一次写入，输入 UUID 同时成为 usage 边界。换入成功的请求直接使用更新后的窗口，后续模型请求才重新检查 early 阈值。已有订阅端会收到包含有效 UUID 的 `session_history_refreshed`。

## 2. 自动压缩的切点：触发那次测量覆盖的前缀

`compaction.pick_cut(messages, measured_end=…)` 返回保留区起点。`measured_end` 是**携带
触发用的那条 `prompt_tokens` 的 assistant 的窗口下标**——它的度量只覆盖**它之前**的窗口：
不含它自己的 reasoning / content / tool_calls，也不含其后的工具结果与本轮输入。压缩区间
严格取它之前，多压一条就超出了这次测量的边界。

为什么切在这里（两条都指向同一个位置）：

- **换入只能替换被摘要过的区间**。摘要在 `window - keep_recent` 触发、在 `window` 换入，
  两者之间新增的那段（按服务端口径正好 `keep_recent`）此刻还不存在、无法进摘要，所以它
  必然是保留区。摘要要覆盖到触发那次测量为止，保留区才恰好是"测量之后新增的那段"。
- **压缩请求不得越过被上游接受过的那份前缀**。`口径 + max_tokens ≤ 窗口` 是上一条主请求
  被接受的前提，所以"口径 + 压缩 prompt"不会溢出；一旦把未测量的产出叠进去，这条推理就
  断了（一个大的工具结果就能把请求顶过窗口），保留区也随之被那段吃掉。

```
window=600k, keep_recent=100k
500k  触发：这个 500k 是 T-1 那条 assistant 的 prompt_tokens，度量到它之前为止
            → 压缩请求 = system + 这 500k + 压缩 prompt（T-1 的产出与之后的结果不进摘要）
600k  换入：摘要节点取代那 500k，保留区 = 后 100k（= T-1 的产出 + 之后新增的一切）
      → 窗口 ≈ 提示词(SKILL/rules) + 摘要节点 + 100k
```

反向的错误各有各的账：切点往回退（`total - keep_recent`，"压缩时留一段不摘要"）会让保留区
在换入后**翻倍**（触发时留的 `keep_recent` + 随后新增的 `keep_recent`），窗口稳定在
2×`keep_recent`，摘要丢掉的还是最新的一段；切点越过测量末端（压到当前窗口末尾）则让压缩
请求比"被接受过的前缀"更大、保留区小于 `keep_recent`。红线场景
`scenarios/test_auto_compact.py::test_cut_stops_where_the_trigger_measurement_stops` 用 11
轮微缩剧本（1000/400）钉住正确位置：压缩请求 = 那 11 条测量覆盖的消息、换入后触发时被摘要
的消息一条不剩、保留区按服务端口径正好 400。

- **阈值的口径与切点同源**：两者都是"最后一条可信 usage"（`ContextManager._usage_anchor`），
  所以不存在"按服务端触发、按别的切"的混单位问题。
- **一条可信 usage 都没有时**（阈值按本地估算）：估算覆盖整个窗口，切点取整窗末端；末尾
  那条 `user` 消息除外——正常的请求组装总以它结尾（本轮输入；也可能是工具热切换注入的
  System Reminder），原话留在链上。节点正文的 `last-user` 槽取的是**区间内**最后一条用户
  原话，所以那条末尾输入不在槽里，别把它当副本。
- **工具配对构造性闭合**：区间总在一条 assistant 之前结束，`tool_result` 不会变成孤儿，
  不需要"先切再向后扩展补闭合"的修补。
- **已知边界**：换入时保留区的大小 = `总窗口 − 触发时的服务端口径`。若触发之后、换入之前
  的增量超过 `keep_recent`（某一轮突发大量 token / 一段很长的工具结果），保留区会大于目标
  值（下一次压缩会把它收回去，链始终自洽）；反之某一轮把窗口一口气顶过 `window` 时，压缩
  请求本身仍可能超出模型窗口——那是单轮激增的固有风险，与切点无关。
- **这份余量同时要装压缩 prompt 与摘要 completion**：压缩请求 ≈ `触发时的口径 + prompt`
  （≈500 token）。上一条主请求能被上游接受，说明"口径 + 该模型的 max_tokens"还在窗口内，
  所以常规配置下不会溢出；但 `keep_recent` 配得比 `prompt + max_tokens` 还小的组合（小窗口
  模型）会让后台压缩每次都被上游拒绝——配置层只校验 `keep_recent < context_window_tokens`
  （见 `config/problems.py`）。
- **换模型 / usage 陈旧时的口径漂移**（既有）：`set_model` 只换阈值、不重置信任边界，历史
  usage 是旧 tokenizer 的口径；网关若干轮不回带 usage 时切点跟着最后那条可信测量走，保留区
  可能大于目标值。表现是"压得比预期早 / 晚、留得比预期多"，不会损坏链。

切点算好之后就固化成 `PendingCompact`（`start_uuid` / `end_uuid` + 摘要正文），由
`MessageLog` 的 aux 通道以 `pending_compact` 为键保存，文件后端写入会话目录下的
`pending_compact.json`。

**自校验先在，阈值在后**：每次请求组装都先按 uuid 检查区间是否还完整地留在活跃链上，
找不到就**当场丢弃**（rewind 改过链 / 手动压缩换过链），不看 apply 阈值。这个顺序是契约的
一部分：等到窗口涨到 `context_window` 才丢弃，等于让一个永远不会生效的 pending 挡住整段
early 压缩（红线：`scenarios/test_rewind.py::test_rewind_discards_the_pending_compaction`）。

**压缩节点的形状**：一条普通的 **user 消息**——`role="user"` + 扁平 `content`（正文以
`[Compact] ` 开头），**不带** `content_blocks`（块数组是 assistant 的唯一存储，非 assistant
携带它会被 `Message` 的存储路由直接拒绝）。它取代整段历史，对模型来说是"一段被压缩的历史
陈述"，而不是 agent 自己以前的发言；Anthropic 协议也因此不会出现"首条消息是 assistant"
的违约形状。链拓扑编码不变：根节点 `parent_uuid=None`、区间末消息记在 `unzip_last_uuid`、
窗口边界记在 `usage_boundary_uuid`。

**正文是模板**（`render_compact_node`，自动与手动共用 `Compactor.do_compact` 这一条实现）：

```
[Compact] {summary}

<last-user-message>
{最后一条用户原话，逐字}
</last-user-message>

<read-files>
{path}
</read-files>

<modified-files>
{path}
</modified-files>
```

四个槽位：`summary`（本轮 LLM 输出）· `last-user-message` · `read-files` · `modified-files`。
规则是**有则替换、无则继承（仅 last-user）、空则整块省略**——不是渲染成空标签，而是标签连
内容一起消失；块顺序固定、块间一个空行。`[Compact]` 前缀保留（fork / rewind / `wing tail`
/ 人工识别都依赖它）。因为槽位只替换不累积，节点大小不随压缩次数增长。

- **last-user**：压缩区间里**最后一条用户原话**的原文（`_last_user_text` 倒序扫描）。机器
  生成的 user 消息跳过：压缩节点（否则单轮长任务会把上一轮的整份摘要抄进这个槽）与
  `[System Reminder]`（工具热切换注入的工具 schema）。正文无文本（纯图 / 纯空白）的也跳过。
  区间里没有原话（典型的单轮长任务第二次压缩）→ 沿用上一节点解析出来的同名块
  （`parse_last_user_slot` 只解析这一个块：文件清单不继承）；上一节点也没有 → 整块消失。
  继承与原样写入**逐字节一致**：定界符包含模板自己补的那对换行，块内内容一个字都不动
  （缩进、首尾空白都保留），所以第二轮起节点不会"重新排版"原话。
- **文件清单**：只认区间内 `role="tool"` 且 `tool_success is True` 的消息，按 `tool_call_id`
  回查 assistant 的 `tool_calls` 取工具名与 `arguments["path"]`。只收 `Read` / `Write` /
  `Edit`（`ReadImage` / `Glob` / `Grep` / `Bash` 不算——它们不表示"动过这个文件"）。
  这三个是 LLM 可见的工具名（同 Rust 侧 `shared/constants.rs`），改名会让清单静默变空
  （单测与 probe 兜底）。
  `Write` / `Edit` → modified；`Read` 且不在 modified → read（读改互斥，改过的不降级）。
  两个列表各自去重，都按**最后一次触碰**倒序（最近在前）。`path` **原样**（不绝对化、不
  归一、不 resolve）——它是模型写下的事实，换 workspace 后仍可读。`tool_success is None`
  （旧记录 / 未执行）不纳入。
- **摘要**：嵌入前过 `strip_compact_tags`，剥掉 `<summary>`（输出契约）与本模板三个块的标签
  ——模型复述标签会污染下一轮的解析与前端渲染。
- **节点判据** `is_compact_node`（`role="user"` + `[Compact]` 前缀 + `parent_uuid is None`）
  是**内容**判据的全仓单点定义（链拓扑上另有一套 `unzip_last_uuid` 编码，服务 fork / rewind
  候选，不是同一件事）；只解析 `<last-user-message>`，解析失败 / 不存在即视为空（旧节点自然
  退化，不做兼容分支）。正文的唯一组装点是 `build_compact_node`（区间 + 摘要进，节点正文出；
  区间不含 system）。
- **两个保留字**：正文以 `[Compact]` / `[System Reminder]` 开头的 user 消息不会进 last-user 槽；
  用户原话里**行首**出现 `</last-user-message>` 时，下一轮的继承在那一处截断——原话逐字嵌入、
  不转义，定界符因此要求闭合标签前有一个换行。行内出现的同名标签不触发；槽位正文**第一行**
  开头的也不触发（它前面那个换行属于定界符）。

这个形状有三处**按 role 挑选文本**的消费面跟着变（它们目前都没有"跳过压缩节点"的判据；
前端渲染另说——TUI / ACP 的历史回放会把它画成 user 气泡）：

- `wing tail` / `wing head` 的 `--filter` / `-t` 元素按 role 选行：压缩节点算一条
  **user 文本**（`-t user` 会输出整段节点正文——含 last-user 与文件块；`-t assistant`
  不再包含它）；
- `wing wait` 的 `last_text` 取最后一条**非空 assistant 正文**：压缩节点不再命中（摘要不再
  冒充助手回复；自动压缩把保留区整条复制进新链，所以那里的 assistant 正文照旧算数——只有
  链上一条 assistant 正文都没有时才为空）；
- 会话列表的标题回退（`first_user_title`，仅当 `metadata.session_name` 为空）取**文件里
  第一条非空文本 user 记录**：压缩节点排在原首条用户消息之后，正常会话的标题不受影响；
  只有"窗口里没有任何文本用户消息就被压缩"的会话会把摘要当标题（此前它无名、会被列表隐藏，
  纯图会话则是 `[image message]` → 摘要）。

旧记录（`assistant` + `content_blocks` 的压缩节点）读侧照旧可加载（`Message` 的 assistant
分支），但**没有单独的展示分支**：`get_branch_targets` 只列 user 消息，这类节点因此不再
出现在 /branches 候选里；下一次压缩产出新形态。

**已知边界**（都不改行为，但排错时要能对上号）：

- **带媒体的区间不满足缓存前缀红线**：压缩请求为摘要而生，`_for_summary` 会剥掉媒体引用、
  把纯图消息换成 `[image message]` 短标记（空 content 会被部分兼容网关直接 400）。因此
  **只要压缩区间里有一条带媒体的消息**，压缩请求的消息序列就不再逐字节等于
  `[system] + msgs[:cut]`：从第一条带媒体消息起与主请求不同，带图会话的压缩请求可能整条不
  命中缓存（纯文本区间满足红线）。这是与模板无关的既有行为——图片字节对摘要无用、不剥只会
  让请求体更大——保留现状，由 `test_compact_node_template.py` 的媒体用例钉住。
- **文件清单同样无长度上界**：`path` 原样嵌入，含换行会把一行拆成两行（模型写下的路径
  通常不含换行，这里只登记边界、不做转义）。
- **`last-user` 没有长度上界**：原话逐字保留，所以节点正文**至少**有那么大。极端情况下
  最后一条原话本身 ≥ `context_window_tokens − keep_recent_tokens` 时，节点自己就跨过 early
  阈值——之后能不能释放空间全看切点能覆盖多少：区间里有**更新的原话**（正常的多轮对话每轮
  都会产生新的 user 消息与 usage）→ 槽位被替换、节点随之缩小；区间里没有更新的原话（单轮长
  任务继续时就停在这个形态）→ 压掉的是节点自己，新节点继承同一份原话、大小不变，压缩反复
  触发也释放不出空间；窗口里只剩节点（一条 user 消息）时 `pick_cut` 直接返回 0，连压缩都不
  发生。这是"不限制槽位长度"的代价（`test_huge_last_user_is_inherited_without_bound` 钉住后
  两种形态），不是崩溃；真遇到时只能手工 `rewind` / 开新会话。

**换入**（`_apply_pending_compact`）：摘要节点取代 `msgs[:end_idx+1]`，`unzip_last_uuid`
编码被压缩区间；保留区（tail）**整条复制**、只换链坐标（`uuid` / `parent_uuid`）——上下文
事实与审计字段（provider 的 `usage` / `stop_reason`、工具执行的 `tool_success`）、媒体引用都随行。摘要和保留区由
`extend_detached` 批量追加，成功后 `set_tip` 指向批末。文件后端遇到写入错误时尝试回截，
回截失败时当前 store 的读端只暴露已确认前缀，续写前重试回截。上界只保留在进程内，
崩溃重启后的文件可能含完整的批次前缀或截断行。

## 3. 手动压缩

预期行为：**全量**。取操作前的整个窗口（`get_context_window()`）走一次 LLM 摘要，结果成为
新链的根（`unzip_last_uuid` = 操作前链末消息，`usage_boundary_uuid` = 自己），保留区为空
——节点形状与自动压缩换入的同一条（user 消息 + 扁平 `content` + 同一份模板渲染）。侧重指令走
`do_compact(instruction=…)`：条件渲染在摘要主体与 `<summary>` 格式约束之间；没有指令时 prompt
与默认策略逐字节一致。prompt 的三段顺序是 **no-tools 禁令（`## CRITICAL`）→ 摘要主体
[+ 侧重指令] → `<summary>` 格式约束**：禁令在前，格式约束保持末位 recency
（`_extract_compact_result` 强提取标签，格式失守即整次压缩报废）。tools 声明与模型一律不动。

### 准入（`WingAgent.compact`）

| 情形 | 结果 |
|------|------|
| 会话未水合（不在内存） | 404 `session not found`（CLI 走"404 → resume → 重试一次"） |
| 在跑 turn / 等用户回答 ask（`status != idle`） | 409 `SessionBusyError`，先 `interrupt` |
| inbox 里有已投递、未被取走的输入 | 409，同上（那也是一轮即将开始的 turn） |
| 已有手动压缩在飞 | 409 `compaction already in progress` |
| 压缩被 `interrupt` / `shutdown` 取消 | 409 `compaction interrupted` |
| 压缩期间链被改动（热切工具注入 reminder 等） | 409 `CompactionAborted`，可原样重试 |

准入判据与"取出口闸门"之间没有 await：`status` / `has_pending` 检查与 `Inbox.hold()` 都是
同步调用，单线程事件循环下原子。

### 独占的另一半：改链入口

压缩的执行形态是"取窗口快照 → await 一次可达分钟级的 LLM 摘要 → 用快照写链"，所以**任何在
压缩期间改链的动作都会被收口时的 `set_tip` 覆盖**。除 inbox 闸门（挡"输入驱动的新 turn"）
之外：

- **`rewind` 被拒**（`SessionBusyError` → 409）：它改链，放它进来就等于让它被静默覆盖；
- 压缩写链前还要**自校验窗口未变**（`do_manual_compact` 在 `append_detached` 之前比对快照
  与当前窗口的 uuid 序列）——不一致就整次放弃（`CompactionAborted` → 409，可原样重试），
  绝不落半份摘要。这是兜住"未来又长出一个改链入口"的网，不是 rewind 专用；
- **热切工具**（`POST /api/session/update` 的 `tools`）是个已知的活口子：链非空时它走
  `ContextManager.on_tools_changed` 向链上**注入 System Reminder**，与压缩并发时上面那条
  自校验会命中——压缩作废（409，摘要作废但链未损），重试即可。不在压缩期间禁用热切，
  是因为它的语义本来就是"下一轮生效"，让压缩退让比让工具集等待更便宜；
- `fork` 不受影响：它只读源链生成子会话（快照语义本就允许）；
- 逐出 / 归档 / release 由 `SessionManager._blocked_reason` 的 `compacting` 一条钉住；唤醒
  判据（`session_will_run_again`）**不看** `compacting`——压缩不产生轮次，它只是把之后的
  输入推迟到收口后处理。

### 与 turn 的互斥：inbox 取出口闸门

`Inbox.hold()` / `release()` 是压缩期间**不把输入交给 worker** 的闸门：

- 压缩期间到达的消息**留在队列里**（`has_pending` 为真——逐出 / 归档据此钉住会话），
  worker 停在下一次 `get()` 的等锁上；
- `release()` 之后 worker 立刻拿到它、正常开轮——"消息进 inbox、压缩结束才开始处理"；
- 闸门边界上已经被取到手的条目原样放回**队首**（顺序不被打乱）；
- `status` 在压缩期间仍是 `idle`（压缩不是 turn）：`SessionManager._blocked_reason` 另加
  一条 `compacting` 判据，逐出 / 归档 / release 一律钉住。

### 可中断

压缩本体跑在独立 task 里（`WingAgent._run_compact`），`interrupt()` / `shutdown()` 取消它
（与 worker 同款的取消阶梯：`cancel` → 有界等待 → 重投，吸收型取消被击穿）。压缩只在
**最后一个 await 之后**写链（`append_detached` / `set_tip` 之间没有挂起点），所以取消不会
半提交：链零变更，aux 也没有残留。

"压缩在飞"（`compacting`）与取出口闸门只由 task 的**终局回调**（`_on_compact_finished`）
释放——不挂在调用方的 `finally` 上：取消可能被吸收，阶梯耗尽后压缩仍会写链，那时闸门必须
继续持有（新 turn 不得先跑起来）。子 task 被外部取消（interrupt / shutdown，调用方自身没
被取消）时转成 `SessionBusyError` → 409 `compaction interrupted`；调用方自己被取消（客户端
断连，`current_task().cancelling() > 0`）时连带收掉子 task 再退出。

### 前端（TUI）

- `/compact [侧重]`：`turn.working` / 有 pending 消息 / 已有压缩在飞 → 拒绝并 toast 原因；
  通过 → 置 `compacting`、弹出**持久** toast「Compacting context…」；
- 压缩期间**禁止发送**：`submit_message` 把整份提交产物（正文 + 图片 chip）原样还回草稿
  并提示（后端另有一层：消息会留在 inbox 直到压缩收口）；
- 回执收口：`CompactDone` → 解除拦截 + 「Compact done: A → B tokens」；`CompactFailed`
  （409 的文案直接给"先中断"这类可行动结论）→ 解除拦截 + 错误 toast。**两个回执都在会话
  守卫之前分派**（与 composer 的其它在飞回执同款）：守卫一旦丢掉它，本地"压缩在飞"就再也
  没人清、发送被永久拦在草稿里；
- 会话身份变化（新建 / 恢复 / fork / 重连换成新会话 / sync 的 `switched` 分支）一律走
  `App::finish_compaction()`：在飞的是切换前的会话，回执已认不到，标记视为过期；
- 没有连接时 `/compact` 不静默丢 intent——直接投一条失败回执（否则同样会卡住）。

`POST /api/session/compact` 的客户端超时必须单独放宽（`wing-api-client` 里 1300s）：client
级 60s 会让长压缩"客户端先失败、后端照样把链换掉"。

## 4. 测试面

- 单测：`libs/core/tests/test_compactor.py`（`pick_cut` 的判据：切在测量末端 / 无测量时
  退回整窗 / 估算路径末尾 user 不进摘要 / 切点 0）、
  `test_agent_compaction.py`
  （inbox 闸门阻塞 / 保序 / 取消不丢输入 + agent 的准入与取消）、
  `test_compact_token_baseline.py`（口径边界）、`test_manual_compact.py`（链形状 / pending
  丢弃 / 失败不半提交）、`test_compact_node_role.py`（节点是 user 消息 + 扁平 content、压缩后
  请求首条对话消息是 user；块数组守卫与它在加载侧的后果在 `test_message_single_storage.py` /
  `test_tracked_list.py`）、
  `test_compact_node_template.py`（模板 / 槽位：渲染与解析、节点判据、文件清单口径、
  `last-user` 三态与继承（含首尾空白跨轮逐字节）、变长摘要下节点只按摘要增量增长、摘要标签
  剥离、手动与自动换入同形状、压缩请求仍是 `[system] + 区间` + prompt（同一批对象）与带媒体
  区间的既有例外、超大原话下的切点形态（`pick_cut` 为 0 / 整窗））、`test_gateway_http.py`
  （409 的路由映射）。
- probe（整机红线，`libs/wing-probe/scenarios/`）：`test_auto_compact.py`（early → pending →
  apply、**切点 = 触发那次测量覆盖的前缀**（11 轮微缩剧本：压缩请求恰好是被度量的 11 条 +
  换入后只留测量之后新增的那段）、跨进程重启、口径不回落）、`test_compact.py`（手动压缩的链形状、指令渲染、失败零
  变更、**忙碌 409**、**手动丢弃 pending**、**压缩期间投递的消息排在压缩之后**、**interrupt
  取消压缩**、**压缩期间 rewind 被拒**）、`test_compact_node_template.py`（空槽不渲染标签、
  `last-user` 替换 / 继承 / 消失、连续三次压缩节点逐字节不增长、单轮长任务不得把摘要当
  原话、文件清单口径、压缩请求与主调用请求的消息序列逐条同形）、`test_fork.py` /
  `test_rewind.py`（在保留区 / 回退点上的口径）。
- TUI：`crates/wing/src/app/tests/commands.rs`（忙碌拒绝 / 重复压缩拒绝 / 压缩中发送回填 /
  回执解除拦截 / 切换前会话的回执照样解除）与 `runner.rs` 的 `compact_failure_message`（409 → 人话）。
