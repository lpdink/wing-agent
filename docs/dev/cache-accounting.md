# 缓存账本（KV 前缀缓存）

「这次请求的前缀指纹」与「provider 报的实际命中」放在同一张表上：**理论命中率**（若
provider 满兑现能做到的水位）+ **分叉归因**（第几段、哪个文件、可不可避免）。

这个能力**只观察**：不改写请求体、不改 `history.jsonl`、不加配置面、不做事前提醒。
所以它只回答一个问题——「这一轮的缓存为什么这样」——并让每个结论落到三个动作之一：
**我能避免 / 我该报 bug / 我什么都不用做**。

事实来源：机制 `libs/core/wing/schema/cache.py`（段 label / hash / `CacheCall` 的唯一声明处）+
`libs/core/wing/context/cache_ledger.py`（账本与归因）+ `libs/core/wing/context/cache_store.py`
（账本的唯一 SQL 处：`cache_call` / `cache_head`）+ `libs/core/wing/db/migrations.py`（v6）
+ `libs/core/wing/context/manager.py`（system 侧分段）+ `libs/core/wing/provider/`（wire 侧分段）；
端口径 `libs/core/wing/gateway/routes/session.py`（`GET /api/session/cache`）；人类视图
`crates/wing/src/cmd/cache.rs`；整机证据 `libs/wing-probe/scenarios/test_cache_ledger.py`
（A–I 九条红线）与 `libs/core/tests/test_cache_ledger.py`（单元口径）。
本文只讲 *why* 与判据，逐字段契约以代码与 `libs/core/tests/test_cache_ledger.py` 的断言为准。

## 1. 口径

### 分段（segment）——归因的最小单位

一次请求的前缀被切成**有序具名段** `{label, sha, chars, src?}`。段落序列 == provider
真正 tokenize 的顺序，因此「第 index 段起分叉」才有意义。

| label | 谁产 | 含义 |
|---|---|---|
| `system:base` | ContextManager | 模板自带的系统提示词主体 |
| `system:append` | ContextManager | 会话级附加系统提示（`append_system_prompt`） |
| `rules:<abs-path>` | ContextManager | 每个 rules 文件一段，按加载顺序（pattern 序 × glob 序） |
| `skills:<name>` | ContextManager | 每个 skill 一段，按加载顺序 |
| `system:wire` | ModelProvider | **封口段**：实际下发的 system 载荷（协议序列化后） |
| `tools:<name>` | ModelProvider | 每个**实际下发**的工具声明一段，按声明顺序 |
| `history:<uuid>:<role>` | ModelProvider | 模型视图里每条非 system 消息一段（role ∈ user/assistant/tool） |

- 顺序固定为 `system:base → system:append → rules:* → skills:* → system:wire → tools:* →
  history:*`。`system:wire` 之所以紧跟 system 段而不是放末尾：协议会拆块 / 打
  `cache_control` 断点，封口段要覆盖「实际下发的 system 字节」；放末尾则 history 一增长就
  恒判前缀破碎。
- `sha` = 该段**确定性规范形**（`json.dumps(sort_keys=True, ensure_ascii=False,
  separators=(",", ":"))`）的 sha256 前 16 位。文本段传字符串，协议段传序列化后的 dict
  ——同一套规则，不会出现「文本 / dict 两套口径」。
- `chars` = 该段的长度，**只用于估算代价**（`tokens_lost`），不参与判定：文本段是文本的
  字符数，协议段（tools / history / `system:wire`）是协议序列化后**规范形的长度**。
- **`cache_control` 断点与 hash 的关系是不对称的**：断点恒打在**本次请求的最后一帧消息**
  上（每轮都在移动），Anthropic 另在 `body["system"]` 块上打一个（位置稳定；openai 兼容协议
  没有独立 system 块，system 提示词本身就在 messages 里）。因此 `history:*` 的 hash 刻意取
  **打标记之前**的形态（计入移动断点会让内容完全没变的相邻两轮恒判 `prefix_broken` —— 假
  阳性，`test_cache_control_does_not_leak_into_history_hashes` 钉住）；Anthropic 的
  `system:wire` 含那个 system 断点（属于下发的真实字节）；`tools:*` 的 hash 就是实际下发的
  工具声明——两条协议的断点都不落在工具声明上。
- **`history:*` 覆盖的是链上的消息**（模型视图里每条非 system 消息一段），因此**段数 ≠ wire
  消息数**：provider 在请求期合成的媒体 followup user 消息（连续 tool 段之后那条带图消息）
  没有段。影响可忽略——那条消息的字节是「哪些媒体位被保留 + 顺序」的确定性投影，而同一个
  投影决策在驱逐某位时会把占位文本追加回**所属 tool 消息**（该段 hash 随之变化），媒体本身
  又是内容寻址的（字节变 ⇒ media id 变）。
- `src = {path, mtime, size}` 只在 `rules:*` / `skills:*` 上出现，**在加载时**采集一次
  （`load_rule_files` / `collect_skill_sources`）——每次 LLM 调用的热路径不扫目录、不 stat。
- 两侧分工：CM 知道文本与来源（system 侧），provider 知道真实字节（wire 侧）；分组经
  `RequestOptions.cache_parts` 传递，探针累积器（`CacheProbe`）由 caller 每次调用新建。
- **探针不可关**：`WingAgent.request_options()` 无条件挂一个 `CacheProbe()`。传 `None` 的
  调用点（不观察的路径）让 provider 一个段都不算——请求体因此逐字节不变。

指纹 `fp = sha256("|".join(f"{label}:{sha}"))[:16]`。参照调用的指纹等于本次前 n 段的
指纹，就视为本次的前缀。它也是端点返回的请求标识（64-bit 截断，几百条候选之间碰撞的概率可忽略）。

### 账本

进程级 `wing.db`（`$WING_HOME/core/wing.db`）中的活跃账本由两张表组成，SQL 归
`context/cache_store.py`。

- `cache_call` 每个会话保留最近 **200** 条调用（`MAX_CALLS`）。每行有指纹、段数、实际用量、
  参照指纹和 verdict。分叉行另存位点、估算代价和 `--why` 的两侧 sha、对照时刻、来源文件事实。
  端点只读这个窗口，summary 和依赖窗口的 compact 归因仍实时派生。
- `cache_head` 每个会话只保存最近一次调用的快照。按会话键覆盖写入，指纹用于核对快照与调用的对应关系。
  快照以一个版本字节开头，当前为 `0x01`，后接 zlib 打包的 JSON `[段键列表, 来源映射]`。
  段键为有序 `(label, sha)`，`src` 以段序为键。只有需要逐段比较时才解码。参照已通过指纹验证为本次
  调用的前缀，估算 `tokens_lost` 时直接使用本次分段里对应前缀的 `chars`。
- 一次记账在 `BEGIN IMMEDIATE` 内选参照、计算分叉、追加调用行、更新快照并裁剪调用窗口。
  任一语句失败则整体回滚。编码后的快照字节完全相同时跳过覆盖。记账和端点读账本都在线程池里执行，
  记账等写锁的预算为 250 ms。库打不开或无法升级时沿用 `Database` 的降级语义。
- v6 原地保留 `cache_call` 的调用窗口和索引。六个证据列在已有行上为 `null`，
  分叉证据从升级后的记录开始保存。旧 `cache_segment` 原样封存为 `cache_segment_v3`，
  `cache_head` 从空开始。查询、裁剪与会话清理仅访问活跃表。

**容量**

活跃分段存储随最近一次调用的段数线性增长。历史分叉的证据每行只占一对 sha、一个时间戳和
可选的来源事实。原结构每次上下文增长都得到新指纹，要重复写入整个前缀。在 200 条窗口填满前，
增长形态可达到 `O(轮数²)`，填满后仍有最多 200 份历史段列表。

运行合成增长会话可复现容量和耗时。脚本使用临时库，输出连接关闭后的 `wing.db` 字节数。
在升级前后的代码上用相同脚本与参数比较，或在同一版本上逐步增加 `--calls`。

```bash
uv run python scripts/dev/bench_cache_ledger.py --calls 200 --per-round 2
```

封存的 `cache_segment_v3` 仍占原有空间。要回收这部分空间，先停止网关并备份数据库，再删除封存表并整理数据库。
`DROP` 后只能从备份恢复被删除的段行。`VACUUM` 需要额外临时磁盘空间。

```bash
db="${WING_HOME:-$HOME/.wing}/core/wing.db"
backup_dir=$(mktemp -d "$HOME/wing-db-backup.XXXXXX")
cp -p "$db"* "$backup_dir/" && sqlite3 -bail "$db" 'DROP TABLE cache_segment_v3; VACUUM;'
```

### 三档 rate（`GET /api/session/cache` 的 `summary`）

```
theory_rate        = Σ expected（仅非 null）                       / Σ prompt
actual_rate        = Σ cached                                     / Σ prompt
provider_debt_rate = Σ max(0, expected - cached)
                     （仅 verdict ∈ {provider_underdelivered, block_granularity}） / Σ prompt
```

- 分母是**整本账本**的 `Σprompt`（不是最近 N 条）；端点的 `calls` 默认只回 20 条
  （`limit=200` 才是全量），`wing cache --limit 200` 同理——想手工对账就取全量。
- 分母为 0（空账本）→ 三个 rate 均为 `null`。首调用的 `prompt > 0` 而 `Σexpected = 0`，
  所以 `theory_rate` 是 **`0.0` 而不是 `null`**：有分母、没有理论水位，就是 0%。
- `expected` = 参照调用的 `prompt`（仅当前缀延续且未过期）；无参照（cold / 前缀破碎 /
  过期）一律 `null`——不发明数字。
- `provider_debt_rate` 是「能归咎于 provider 侧的损耗」：欠兑现 + 块粒度缺口。前缀破碎
  （我们这侧碎）**不算** provider 债务，它进 `forks`。

### 参照调用怎么找

倒序扫描本会话的调用行（新→旧），取最近一条满足「段列表是本次的**严格前缀**、且
`prompt > 0`」的调用；段列表与本次完全相同（重试 / 重放）也认作参照。判「是不是前缀」用
指纹：候选的段数 `n` 记在 `cache_call.segment_count` 上，`fp == 本次前 n 段的指纹` 即命中
——只读调用行，段数比本次长的候选连指纹都不算。找不到 → 无参照（`cold` /
`prefix_broken`）。参照与本调用时间差 > 72 小时（`CACHE_TTL_HOURS`，模块常量）→
`cold_expired`。

## 2. 判据

### verdict —— 这一轮的缓存算哪种情况

| verdict | 条件 | 我该做什么 |
|---|---|---|
| `cold` | 会话第一次调用，没有参照 | 什么都不用做 |
| `hit` | 参照存在且 `cached >= ref.prompt` | 什么都不用做 |
| `block_granularity` | 参照存在且 `0 < ref.prompt - cached <= tol` | 什么都不用做（缓存按块兑现，见下） |
| `provider_underdelivered` | 参照存在且 `cached < ref.prompt - tol` | **报 bug**：前缀没变而 provider 没兑现，本地无所作为 |
| `prefix_broken` | 前缀未延续，或慢路径缺少可比较的快照 | 有分叉证据时查看 `forks` 的 `blame` / `avoidable` |
| `cold_expired` | 参照调用超过 72 小时 | 什么都不用做（常量，不可调） |

`tol = max(256, ceil(0.02 × ref.prompt))`。优先级：`cold_expired` > `prefix_broken` > 其余；
有 fork 时 `expected = null`。

块粒度为什么不算 provider 的错：缓存按块兑现，差一个块的 token 数和块大小有关，provider
无权「部分兑现」。连续多轮都贴 `tol` 上限说明块很大——想知道确切块大小只能去 provider 侧核对。

### blame / avoidable —— 该怪谁，能不能避开

| 分叉处 label | blame | avoidable | 动作 |
|---|---|---|---|
| `rules:` / `skills:` | `external` | `true` | **我能避免**：改了规则文件 / skill 内容就让整段前缀失效；代价 ≈ `tokens_lost` |
| `tools:` | `tools` | `true` | **我能避免**：运行期改工具集（`POST /api/session/update`）会冻结声明集并注入 System Reminder，声明一变前缀就碎 |
| `system:base` / `system:append` / `system:wire` | `composition` | `false` | 什么都做不了（模板 / 协议层，不是用户输入） |
| `history:` 且参照与本调用之间有 `compact` | `compact` | `false` | 什么都不用做（压缩的必然代价） |
| 其它 `history:` | `composition` | `false` | 什么都做不了（链拓扑变化：rewind / fork / steer） |
| verdict `provider_underdelivered` | `provider` | `null` | 报 bug（当前口径下不可达，见下注） |
| verdict `cold` / `cold_expired` | `cold` | `null` | 什么都不用做（当前口径下不可达，见下注） |

`blame` 是读取侧现算的派生值，取决于 `fork.label`、`verdict` 以及参照和本调用之间仍在窗口里的压缩调用。

> **后两行为什么不可达**：`forks` 只收 `fork != null` 的调用，而 `fork` 只在「前缀没能
> 延续」时产生、`prefix_broken` / `cold_expired` 又优先于其余 verdict——所以
> `provider_underdelivered` 的调用永远带不上 fork，`cold` 更是首调用的判定。这两行留在
> 表里是因为契约给了它们位置（读取侧的 blame 派生规则）；实际输出里你只会看到前五行。
> 换句话说：欠账只进 `summary.provider_debt_rate`，分叉行只谈「前缀碎在哪一段」。

> **人类视图（`wing cache`）的过滤**：按 **verdict** 兜底——`hit` / `cold` / `cold_expired` /
> `block_granularity` / 未计算一律不出现。`composition` 行**会**出现在表里（它确实是分叉），
> 只是 `AVOIDABLE=no` 表示你无法行动——看到它不必当 CLI 的 bug。

### 分叉的形状

- `kind`：`S[k].label` 不在旧侧尾部 → `insert`；旧侧 `C[k].label` 不在新侧尾部 →
  `remove`；两侧 label 相同而 sha 不同 → `modify`。
- `index` = 公共前缀长度 k（第 index 段起分叉）；`label` = 分叉处的 label。
- `segments_affected` = **最近一条调用（分叉的对照侧）** fork 点之后的段数
  （`len(C) - k`，「碎了多少段」；不是参照侧的）。
- `tokens_lost = round(ref.prompt × (1 - chars_before / ref_total_chars))`，**估算值**，
  展示必须带 `≈`；无参照时 `null`。
- `detail`（`forks[].detail`）随分叉行保存。
  - `path` / `mtime` / `size` 只取与分叉 `label` 相同的段。新侧优先，同名修改时可回落到旧侧。
    删除时可用被删段的来源，新插入的段仅用自身来源。来源事实跟随具体调用。
  - `sha_before` / `sha_after` 是记录时对照调用和本次调用在分叉位点的 sha。
    某侧到达段列表末尾时，该侧的 sha 为 `null`。参照是本次的前缀，在同一位点无法提供不同的 sha。
  - `ref_ts` 是记录时对照调用的时刻。新分叉总会保存该值，对照调用滚出窗口后仍可显示。
    升级保留的旧分叉证据为 `null`。跨窗口的 `compact` 归因仍可退化为 `composition`。

## 3. 降级

| 情形 | 表现 | 消费方该怎么做 |
|---|---|---|
| 未计算 | `cache_expected_tokens` 为 null 且 `cache_verdict` 为空串（探针关闭 / 本次无参照） | 退回今天的单一命中率（TUI 显示 `67% cache`，而不是 `67% / 理论 88%`） |
| 无理论水位 | `cache_expected_tokens` 为 `null` 时**整个键不下发**（wire 出口剥 null） | 读到缺省即「无参照」，不显示理论值（不要当 0%） |
| 会话还没调用过 / 库里没有行 / 会话不存在 / 会话已归档 | 端点 200 + 空 `forks` / `calls` + `summary` 计数 0、三 rate `null` | 显示「还没数据」（`—`），**不要**显示 0%，也不要当错误处理 |
| 库打不开 / 降级（`ready=False`） | 查询返回空列表 → 端点 200 + 空账本；日志里是打开失败那一条 ERROR（`grep 'wing.db' <wing_*.log>`） | 不用管；库恢复后下一次调用会重建 |
| 记账没落库（写失败 / 库降级） | 只 WARNING，本轮 LLM 调用照常返回（无 `cache_*` 字段） | 不用管；磁盘 / 权限 / 库文件问题在日志里 |
| 快照缺失或损坏，且指纹快路径无法确认前缀延续 | 记为 `prefix_broken`、`expected=null`，该次调用没有分叉行。坏快照会记录 WARNING 并删除，本次成功记账后生成新快照 | 升级后首次需要比较快照时也适用。指纹能确认前缀延续的调用仍按正常规则判定 |
| 旧版本写下的 `<session-dir>/cache_ledger.json` | 不再读、也不删（文件留在原地，内容停在升级那一刻） | 想清掉就自己删；它已经与当前账本无关 |
| `memory` 后端（建会话时 `backend: memory`，不是配置字段） | 账本行仍写进程级 `wing.db`（与审计行同口径），只是会话本身不落盘；**端点**仍要能解析到会话才读得到（进程重启后 memory 会话不在内存里 → 空报告），直接查库能看到行 | 想跨重启读就用 `sqlite3` 查库，别指望端点 |
| 端点 404 | 运行中的网关**没有这个路由**（旧二进制 / 另一个 gateway 可执行文件） | 换当前 checkout 的网关；`wing cache` 的 404 只有这一个含义 |

## 4. 排错手册

| 症状 | 先看哪里 |
|---|---|
| 命中率突然掉 0%，`forks` 有一行 `rules:<path>` | 该文件是否刚被改 / 被别的工具重写：`wing cache <sid> --why <ts>` 看 `mtime` / `size` / `sha_before → sha_after`。`avoidable=YES` → 我能避免（改内容前先想清楚会碎前缀） |
| 0% 但 `forks` 为空 | 看 `calls` 末尾的 `verdict`：`provider_underdelivered` → 报 bug；`block_granularity` → 只是块粒度，什么都不用做；`cold` → 首调用。`prefix_broken` 但无分叉行时，检查上一份快照是否缺失或损坏 |
| 每轮都出现 `tools:…` 分叉 | 有东西在改工具集（编排器调 `/api/session/update`、hook、前端面板）。每次热切换都会冻结声明集 + 注入 reminder，前缀必然碎 |
| `history:…` 分叉后跟 `compact` 归因 | 压缩的必然代价，不用追 |
| `history:…` 分叉但没压缩 | 链拓扑变了（rewind / fork / steer）——回看那一轮的会话操作 |
| 理论值远高于实际，且 `provider_debt_rate` 大 | 报 bug：provider 没兑现我们这侧完整的前缀。附 `--json` 原始响应 |
| 端点 200 但 `calls` 空 | 会话真的没跑过模型调用；或 `WING_SESSIONS_PATH` 指到了别的目录（读的是另一个会话树） |
| 账本里只剩最近 200 条调用，更早的不见了 | 环形窗口按最旧先淘汰。仍在窗口内的分叉行保留 `--why` 证据，参照滚出窗口后，跨裁剪的 `compact` 归因可退化成 `composition` |
| 库里查不到某个会话的行，但调用在跑 | 记账 WARNING（`grep 'cache ledger'`）；或 `WING_HOME` 指到了别的目录（读的是另一个 `wing.db`） |
| 前端数字与 `wing cache` 不一致 | 两边都可能只取了部分行：`summary` 覆盖整本账本，`calls` 默认 20 条——端点 `limit=200` / `wing cache --limit 200` 取全量再对账 |
| 想知道某条结论怎么复现 | `make test-probe` 的 `scenarios/test_cache_ledger.py`（A–I 九条红线，假 Provider 剧本驱动） |

常用命令：

```bash
wing cache                            # 最近活跃会话（表头打印解析出的 id）
wing cache <sid> --limit 50           # 更多调用行
wing cache <sid> --why 1              # 展开第一条分叉：index/总段数、label、sha 对照、src、≈代价
wing cache <sid> --json               # 端点原始响应 + resolved_session_id
curl -s "http://127.0.0.1:<port>/api/session/cache?session_id=<sid>&limit=200" | jq .summary
```

账本在 `$WING_HOME/core/wing.db`，直接查比读端点更细（汇总不在表里，它是端点现算的投影）：

```bash
sqlite3 ~/.wing/core/wing.db "SELECT id, ts, prompt, cached, expected, verdict FROM cache_call
                               WHERE session_id='<sid>' ORDER BY id DESC LIMIT 5"
# 分叉行（没有分叉的调用 fork_kind 为 NULL）
sqlite3 ~/.wing/core/wing.db "SELECT ts, fork_kind, fork_index, fork_label, fork_segments_affected,
                                      fork_tokens_lost FROM cache_call
                               WHERE session_id='<sid>' AND fork_kind IS NOT NULL ORDER BY id DESC"
# 最新分段快照的编码字节数
sqlite3 ~/.wing/core/wing.db "SELECT fp, length(segments) AS snapshot_bytes FROM cache_head
                               WHERE session_id='<sid>'"
```

查看最新分段时，用 `hex(segments)` 导出版本字节和 zlib 内容，再解码为 JSON。

```bash
sqlite3 -readonly "${WING_HOME:-$HOME/.wing}/core/wing.db" "SELECT hex(segments) FROM cache_head WHERE session_id='<sid>'" |
  python3 -c 'import json, sys, zlib; blob = bytes.fromhex(sys.stdin.read()); assert blob[:1] == b"\x01", "missing or unknown cache snapshot"; print(json.dumps(json.loads(zlib.decompress(blob[1:])), ensure_ascii=False, indent=2))'
```

## 5. 已知边界

- **provider 侧不可见**：真实命中还取决于 provider 内部（cache TTL、块大小、请求被路由到
  哪台机器、按什么 key 分片）。账本只能把「我们这侧的前缀指纹」与「provider 报的缓存量」
  并排放，**无法解释** provider 内部为什么没兑现——这正是 `provider_underdelivered` 需要
  报 bug 而不是自行修复的原因。
- **估算值**：`tokens_lost` 按字符比例估算（展示带 `≈`）；`chars` 是字符数不是 token 数。
- **常量而非配置**：环形上界 200（`MAX_CALLS`）、`cache_ttl_hours=72`、`tol` 的 256 / 2%
  都是 `context/cache_ledger.py` 的模块常量。本功能只观察，不新增配置面。
- **行随会话生灭**：归档会清掉该会话的账本行（归档即冻结——端点读不到归档会话，留着
  只是让库随"曾经存在过"的会话线性长大）；建会话时也会清一次（同一个 id 的旧化身）。
  **手工删掉会话目录**不在任何钩子上，那些行会留在库里直到你手动 `DELETE`。
- **进程级共享**：所有会话的账本在同一个 `wing.db` 里。会话之间由 `session_id` 隔离
  （探针场景 G 钉住）；**删库 = 所有会话一起丢账本**（下一次调用重建）。
- **只记事实不存副本**：`src` 只有 path / mtime / size，没有文件内容——能点名「哪个文件变了」，
  不能告诉你「变了什么」。
- **粒度**：`history:*` 每条消息一段 → 任何消息内容变化只碎它之后的前缀；压缩 / rewind /
  fork 会让 history 段整体变化（归因落在 `compact` / `composition`）。
- **协议无关**：openai 兼容与 anthropic 两条路径产出同一套 label。`cache_control` 与 hash 的
  关系是**不对称**的（见 §1）：断点落在最后一帧消息（两条协议）与 Anthropic 的 system 块上；
  `history:*` 刻意取打标记之前的形态，`tools:*` 与断点无关。
- **会话内单位**：账本是会话级，没有跨会话汇总（`--all` 不存在）。
- **理论 ≠ 应然**：`theory_rate` 是「若 provider 满兑现能做到的水位」，不是「本该命中却没
  命中」的断言；只有 `provider_underdelivered` / `block_granularity` 才进 provider 债务。

## 6. 回滚

旧网关只认识 v5 或更早的 schema。用旧网关打开 v6 库会触发 `SchemaVersionTooNew`，
审计、唤醒和账本都会随整库降级。可以保留新网关，或先停止网关，再按以下步骤备份和回退。

升级前备份主库和现有的旁文件，并记下命令输出的备份目录。

```bash
db="${WING_HOME:-$HOME/.wing}/core/wing.db"
backup_dir=$(mktemp -d "$HOME/wing-db-pre-v6.XXXXXX")
cp -p "$db"* "$backup_dir/" && printf '%s\n' "$backup_dir"
```

回退时，先把升级后的库文件和旁文件一起移走。若要保留升级前的审计、唤醒与账本数据，
在启动旧网关前将备份目录中的 `wing.db*` 一起复制回原目录。原目录留空时，旧网关会新建空库。

```bash
db="${WING_HOME:-$HOME/.wing}/core/wing.db"
archive_dir=$(mktemp -d "$HOME/wing-db-v6.XXXXXX")
mv "$db"* "$archive_dir/"
# 要恢复旧库时，将下行路径换成升级前记录的备份目录。
# cp -p /path/to/wing-db-pre-v6.XXXXXX/wing.db* "$(dirname "$db")/"
```
