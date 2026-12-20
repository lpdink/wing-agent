# Wing 长期记忆

Wing 记忆在会话和工作目录之间共享。先列出或搜索摘要，再用显示的整数 ID 展开正文。回查到的发言、命令及结论反映当时的上下文，使用前要核对当前代码和适用条件。

| 来源 | 形成方式 | 读取 | 编辑和删除 |
|---|---|---|---|
| `explicit`（L1） | 人或 Agent 主动创建的笔记 | 列表、搜索、详情 | 支持 |
| `dream`（L2） | 会话空闲时由模型整理的笔记 | 列表、搜索、详情 | 支持，保留原始来源 |
| `trace`（L3） | 从完整文件会话历史生成的轨迹 | 列表、搜索、详情 | 只读，返回 `memory_trace_read_only` |

同一数据库里的 ID 在编辑、重启和重建全文索引后保持不变。定向重建 trace 投影会重新分配派生行 ID，核对时使用历史根、会话、消息 UUID、segment 和正文集合。删除已提交的记录后，该 ID 不会复用。换库、恢复旧备份或重新采集已清理的轨迹后，请重新查询 ID。删除笔记只移除该条及其索引。原会话、归档、其他记忆和备份仍保留，新一轮 Dream 也可能独立整理出类似结论。

## 命令行

```sh
wing memory create --summary '归档优先读 history.jsonl' \
  --content '仅在 plain 日志缺失时读取 history.jsonl.gz。'
wing memory list --workspace "$PWD" --source dream --source explicit --limit 10
wing memory search --source trace -- '--session-id'
wing memory get 1842 --json
wing memory update 1842 --content - < correction.md
wing memory delete 418
wing memory doctor --source trace --session-id 20260102-030405-a1b2c3d4
wing memory repair trace --session-id 20260102-030405-a1b2c3d4 --json
wing memory repair trace --session-id 20260102-030405-a1b2c3d4 --confirm --json
```

把示例 ID 换成查询结果中的 ID。八个命令都支持 `--json`。`create` 和 `update` 都接受 `--content -` 从标准输入读取 UTF-8 正文。`update` 至少给出 `--summary` 或 `--content`，指定字段整体替换，省略字段保留。实际改动后才记录 `updated_at` 并显示编辑标记。出现结果未确认、超时或断连时，创建后先搜索关键词，更新或删除后先按 ID 核对，再决定是否重试。

`memory doctor` 只读 trace 来源的结构化快照，包含历史根、会话、状态、暂停原因、游标、派生行数、投影版本和来源文件状态。省略 `--session-id` 时返回分页来源列表，可用 `--after` 和 `--limit` 继续查询。`memory repair trace` 默认打印 dry-run 计划并以非零退出码要求确认。确认执行需要 `--confirm`，也可以传入从 doctor 结果复制的 `--history-root`。确认后命令只清理目标 trace 行、FTS 词项和 cursor，并把存在的历史来源排回后台索引队列。

## 内置工具

在 Agent 模板的 `tools` 中启用 `MemoryQuery` 和 `MemoryWrite`。只需要读取时可以只启用 `MemoryQuery`。Wing 记忆由显式调用读取。

```python
MemoryWrite(action="create", summary="归档校验", content="解压时检查 CRC。")
MemoryQuery(workspace="/work/wing", sources=["dream"], since="2026-05-01T00:00:00+08:00")
MemoryQuery(text="history.jsonl.gz 归档", limit=10, offset=0)
MemoryQuery(id=1842)
MemoryWrite(action="update", id=1842, content="先读取 history.jsonl，缺失时再读 gzip。")
MemoryWrite(action="delete", id=418)
```

`MemoryQuery()` 列出最近记录，只给过滤和分页参数也可以。显式传入 `text` 时必须非空白，`id` 独用。摘要列表上方显示警告和 `next_offset`，详情包含来源及正文。大页触发通用工具输出截断时，可从原来的 `offset` 用更小的 `limit` 重查。需要补充或纠正轨迹中的结论时，可引用该轨迹新建笔记。

## 过滤、排序与分页

| 工具或 HTTP 字段 | CLI 参数 | 语义 |
|---|---|---|
| `sources` | 可重复的 `--source` | 非空来源数组，命中其中任一来源即可。省略时查全部来源 |
| `session_id`、`workspace` | `--session-id`、`--workspace` | 精确匹配记录中的来源会话和目录。目录区分大小写，按字符串比较 |
| `model_name`、`message_uuid` | `--model-name`、`--message-uuid` | 精确匹配模型调用名和来源消息 UUID |
| `since`、`until` | `--since`、`--until` | 按原始时间筛选，包含起点、排除终点。用带 `Z` 或时区偏移的 ISO 时间，任一端可省略 |
| `limit`、`offset` | `--limit`、`--offset` | 严格整数，`limit` 为 1–100，默认 5。`offset` 从 0 起，默认 0 |

不同字段的过滤同时生效。带过滤条件的字段必须有匹配值。会话与目录都以显式条件为准。列表按原始时间降序、同时间按 ID 降序，未知时间排在最后。编辑不会改变原始时间。轨迹保留有效的历史时间原文，旧日志没有时区时按采集机器的本地时区解释。

搜索使用全文检索，依次尝试精确代码词、拆分词全匹配和放宽匹配。同一条记录只在最早命中的阶段出现。阶段内按 BM25、来源优先级 `explicit` → `dream` → `trace`、原始时间降序及 ID 升序排列。BM25 词频以全库为准。`--json`、`C++` 等单个带标点的代码词走精确匹配。中文请使用至少两个相邻汉字，搜索词可用精确符号、短关键词或报错原文。

使用同样的筛选条件和返回的 `next_offset` 取下一页。字段省略表示没有下一页，偏移超出结果集返回空页。一次请求的结果和分页来自同一个数据库快照，随后取得的轨迹警告可能反映更新的状态。跨请求的列表是实时视图，并发改动可能导致翻页重复或漏项。热词和大偏移可能明显增加耗时。

## HTTP

CLI 使用以下路由，内置工具调用同一套记忆服务。发送 JSON 请求体时使用 `Content-Type: application/json`。路径末尾省略斜线。省略未使用的字段，未知字段与显式 `null` 会报结构错误。

| 方法和路径 | JSON 请求体示例 | 成功响应 |
|---|---|---|
| `POST /api/memory` | `{"summary":"归档校验","content":"解压时检查 CRC。"}` | `201` 回执 |
| `POST /api/memory/list` | `{"sources":["dream"],"limit":10}`，也可传 `{}` | `200` 摘要页 |
| `POST /api/memory/search` | `{"text":"history.jsonl.gz","offset":10,"limit":10}` | `200` 摘要页 |
| `GET /api/memory/1842` | 无 | `200` 一条详情 |
| `PATCH /api/memory/1842` | `{"content":"先读取 history.jsonl。"}` | `200` 回执 |
| `DELETE /api/memory/418` | 无 | `200 {"id":418}` |
| `GET /api/memory/status?source=trace&session_id=...` | 无 | `200 {"source":"trace","items":[...]}` |
| `POST /api/memory/trace/repair` | `{"session_id":"...","history_root":"..."}` | `200` dry-run 计划 |
| `POST /api/memory/trace/repair` | `{"session_id":"...","history_root":"...","confirm":true,"dry_run":false}` | `200` reset 与排队结果 |

回执含整数 `id`、`source`，并按已知情况附 `ts`、`updated_at`、`session_id`、`workspace`、`model_name` 和 `message_uuid`。摘要页在 `items` 中返回带 `summary` 的记录，还可附 `next_offset` 和 `warnings`。详情在回执基础上返回 `content`、有值时的 `summary`，轨迹还返回从 1 开始的 `segment`。轨迹状态警告可能随详情或空页返回。摘要最多 240 个 Unicode 码点，正文最多 8192，搜索 `text` 最多 512。文本必须可编码为 UTF-8、非空白且无 NUL，正文保留原换行和缩进。

错误响应包含 `error` 和 `detail`。业务参数错误为 `400`，传输结构错误为 `422`，不存在或不可见的记录为 `404`，编辑或删除轨迹为 `409 memory_trace_read_only`。`503 memory_busy` 表示本次写入未提交，稍后可重试。`503 memory_write_unconfirmed` 或写请求超时 `504` 表示应先查询确认结果。其他存储故障也可返回 `503`，旧库返回 `503 memory_schema_error`。维护接口还会返回 `409 memory_trace_disabled`、`400 memory_trace_root_mismatch`、`404 memory_trace_source_not_found`、`503 memory_trace_repair_busy` 和 `503 memory_trace_state_unavailable`。reset 超时会返回 `503 memory_write_unconfirmed`，提示先用 doctor 复核来源状态。这些结果表示请求没有报告为已完成。

人直接走 HTTP 时可省略 `origin`。要声明来源可传 `"origin":{"session_id":"s17","model_name":"model-a","workspace":"/work/project"}`，会话 ID 与模型调用名必填，目录未知时省略。Agent 调用内置工具或通过 Bash 运行 `wing memory create` 时，来源取当前工具批次的会话、实际调用模型及已知的会话目录。随后切换会话设置或在 Bash 执行 `cd` 均不改变该批次的来源。Gateway 采用通用访问规则。开启鉴权时，`tool_runtime` 角色无权访问记忆路由。未开启鉴权时，能访问网关的客户端都可以读取同库记忆并维护笔记。

## 后台开关与完整历史

在 `$WING_HOME/core/config.yaml` 设置 `memory` 并重启 Gateway。未设置 `WING_HOME` 时使用 `~/.wing`。两个开关独立，默认 `dream_idle_seconds: null` 和 `index_history: false`。显式创建、查询和笔记维护无需开启后台功能。

```yaml
memory:
  dream_idle_seconds: 270
  index_history: true
```

- `dream_idle_seconds` 取有限正数时启用 Dream。文件会话累计至少六次新增的、已提交且正常结束的主调用后开始判断空闲。等待答复、压缩或待处理输入会影响准入。Gateway 串行整理，一批最多三条笔记，也可返回空批次。旁路生成有 120 秒期限。超时、失效或部分写入会有可见通知，已确认写入的条目仍可查。旧 Dream 笔记在关闭后仍可维护。整理会额外向 Provider 发送可见上下文并可能产生费用。
- `index_history` 控制文件会话采集。关闭时停止追新，仍可读取上次索引快照中的有效轨迹。再次开启后从已确认进度续读。涉及轨迹的读取可能显示停采、积压或存储状态警告。默认从未开启且无轨迹的库不显示停采警告。

已提交的完整 ReAct 历史包含已归档、回退前和压缩前的记录。投影保留真实用户发言、助手可见正文及配对的工具动作与可见结果。思考、内部事件、压缩节点、孤立工具结果和内置记忆工具回显被跳过。通过 Bash 执行 `wing memory get` 的可见输出沿用普通 Bash 投影规则，可能形成另一份轨迹。长证据按段保存，详情返回投影正文及定位信息。列表取开头，搜索取命中附近片段。只有来源历史根与当前配置相同时，才能直接用详情中的来源会话和消息 UUID 回查当前根的文件历史。公开详情省略历史根。跨根排查可按下文的离线流程核对库内来源坐标。

采集优先读取 `history.jsonl`，缺失时再读 `history.jsonl.gz`。活跃日志尚未写完的尾部和工具组会等待完整提交。崩溃重放沿用已有 ID。短暂读不到来源时保留进度并重试。确认历史缩短、前缀改变或来源坐标冲突后，该来源暂停，列表和搜索隐藏其轨迹。涉及轨迹的查询会显示整个记忆库的暂停提示，当前历史根的详细告警会注明范围。空页也可能带警告。按 ID 查询时，被隐藏的轨迹和不存在的记录均返回 `404`。库中有暂停来源时，两者都会附上同样的恢复或重建提示。恢复原前缀后可以续采。归档、回退或一次读不到文件不会自动清除轨迹。

`WING_SESSIONS_PATH` 指定历史根，默认 `$WING_HOME/core/sessions`。换历史根不会撤回同一库已保存的内容。该库可跨目录查询，工作目录过滤用于检索。同一可信使用者可以共享一套数据目录，需要隔离时用独立的 `WING_HOME` 和历史根。轨迹可能含私有路径、凭据和过期信息，采集没有通用脱敏。

## 旧库与低层离线逃生方案

日常的单来源维护使用 `memory doctor`、dry-run 和 `memory repair trace --confirm`。下面的 SQLite 操作保留给维护在线入口不可用的兼容性场景，执行前需要备份并核对来源坐标。

**记忆库路径为 `$WING_HOME/core/memory/memory.db`，默认 `~/.wing/core/memory/memory.db`。** 若出现 `memory_schema_error`，停止使用该目录的 Gateway，完整备份 `core/memory`（包括存在的 `memory.db-wal`、`memory.db-shm` 和 `memory.db-journal`），将旧库及其旁文件移到该目录之外，再启动新版 Gateway 初始化。旧库不会自动迁移。根据需要从备份的旧 `memory_documents` 表只读导出 `explicit` 和 `dream` 的 `summary`、`content`，并将所需内容手动新建为笔记。开启采集可从仍可读的会话历史重建轨迹，新建或重采记录会分配新 ID。

对当前格式的数据库，分词指纹变化会在下一次开库时从主表重建全文索引，保留正文、ID 和轨迹游标。大库的首次索引重建可能超出请求等待时间。

历史前缀可以恢复时，优先恢复原文件并让采集继续。只有确认某个会话历史已永久替换或移除时，才对该历史根与会话做定向重建。先停 Gateway，等待采集和在途写入结束，备份整个记忆目录。可以用 SQLite 的只读模式打开数据库并核对来源坐标。历史文件被移除后，仍可在库中找到原来的路径和会话。

```sql
SELECT history_root, session_id FROM memory_documents WHERE source = 'trace'
UNION
SELECT root, session_id FROM trace_cursors;
```

用当前版 `wing-gateway` 的 Python 环境，传入实际的数据库路径以及已核对的原历史根和会话 ID，执行以下离线操作。

```sh
python - /path/to/core/memory/memory.db /original/history/root session-id <<'PY'
import asyncio
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

from wing.memory.sqlite import SQLiteKernel


def source_state(db_path: Path, root: str, session_id: str) -> tuple[int, int]:
    with closing(sqlite3.connect(f"{db_path.as_uri()}?mode=ro", uri=True)) as db:
        docs, cursors = db.execute(
            """SELECT (SELECT count(*) FROM memory_documents
                       WHERE source = 'trace' AND history_root = ? AND session_id = ?),
                      (SELECT count(*) FROM trace_cursors WHERE root = ? AND session_id = ?)""",
            (root, session_id, root, session_id),
        ).fetchone()
    return docs, cursors


async def reset_trace(db_path: str, history_root: str, session_id: str) -> None:
    path = Path(db_path).resolve(strict=True)
    root = str(Path(history_root).resolve())
    docs, cursors = source_state(path, root, session_id)
    if not (docs or cursors):
        raise SystemExit(f"No trace rows or cursor for {root!r}, session {session_id!r}. Check the recorded coordinates.")
    kernel = SQLiteKernel(path)
    try:
        store = kernel.trace_cursors(Path(root))
        await store.initialize()
        await store.reset(session_id)
    finally:
        await kernel.close()
    if source_state(path, root, session_id) != (0, 0):
        raise SystemExit("Trace reset verification failed.")
    print(f"Removed {docs} trace rows and {cursors} cursor rows for {root!r}, session {session_id!r}.")


asyncio.run(reset_trace(*sys.argv[1:]))
PY
```

操作在一个事务内移除该来源的轨迹正文、词项和游标，其他历史来源及两类笔记保留。有替换后的历史时，按正确的历史根以 `index_history: true` 启动 Gateway，从头采集该会话。已永久移除的来源保持为空。重建后以新结果中的轨迹 ID 为准。

## 观测记忆和模型输出

启用 `gateway.metrics.enabled` 后从 Gateway 的 `/metrics` 抓取指标。以下计数在进程内结算，重启后清零。标签使用固定枚举，适合查看窗口增量及趋势。

| 指标 | 计数口径 |
|---|---|
| `wing_memory_hits_total{source}` | HTTP 和内置工具的列表及搜索中，服务返回的每条入页摘要加一，计数发生在工具输出截断之前。翻页探测多取的一条及内部查找不计 |
| `wing_memory_reads_total{source}` | HTTP 和内置工具每次成功按 ID 展开加一。重复展开重复计数 |
| `wing_aside_started_total{purpose}`、`wing_aside_finished_total{purpose,outcome}` | 实际发起旁路及其生成终局。`purpose` 为 `btw`、`dream` 或 `other`，终局为 `success`、`error` 或 `cancelled` |
| `wing_dream_started_total`、`wing_dream_finished_total{outcome}` | 获准进入整理的批次及其最终处置。`saved` 是非空整批确认提交，`empty` 是合法空批次。其他终局有 `timeout`、`cancelled`、`generation_error`、`invalid`、`unconfirmed`、`partial` 和 `write_error` |
| `wing_dream_notes_total{outcome}` | 整批通过解析验证后每条候选结算一次，分为 `inserted`、`failed`、`unconfirmed`、`skipped`。只有 `inserted` 表示已确认写入，包括部分成功的批次 |
| `wing_compaction_started_total{mode}`、`wing_compaction_generation_total{mode,outcome}` | 手动或自动上下文压缩的实际生成次数及终局。`generated` 表示续作摘要已生成，另外有 `missing_tags`、`no_response`、`provider_error`、`cancelled`、`internal_error` |
| `wing_compaction_output_total{mode,format}` | 每个收到的最终响应分类一次。按优先级区分 `missing_tags`、`empty_summary`、`tool_attempted`、`noncanonical`、`valid`。Provider 没有返回响应时无格式样本 |
| `wing_compactions_total{mode,outcome}` | 上下文处置为 `applied`、`discarded`、`failed` 或 `cancelled`。`applied` 表示已写入且切换消息链。自动摘要可跨多个回合等待换入 |
| `wing_compaction_duration_seconds{mode}`、`wing_compaction_tokens_total{mode,kind}` | 压缩生成耗时及已报告的 prompt、completion 用量 |

旁路 `success` 或 `aside_done` 只表明生成结束，Dream 仍可能返回空批次、验证失败或写入未确认。迟到提交不会重记已结算的计数。记忆命中数和展开数衡量读取，无法反映模型最终是否采用内容。压缩格式 `valid` 要求去掉首尾空白后的可见响应恰为一个非空摘要块，且没有内嵌模板标签或工具尝试。格式指标无法判断事实或续作质量。现有提取与换入规则仍可采用格式有偏差的摘要。压缩指上下文摘要，与归档文件 gzip、旁路及主调用的计数各自独立。

```promql
sum by (source) (increase(wing_memory_hits_total[1h]))
sum by (source) (increase(wing_memory_reads_total[1h]))
sum by (purpose, outcome) (increase(wing_aside_finished_total[1h]))
sum by (outcome) (increase(wing_dream_finished_total[1h]))
sum(increase(wing_dream_notes_total{outcome="inserted"}[1h]))
sum by (mode) (increase(wing_compaction_output_total{format="valid"}[1h]))
  / sum by (mode) (increase(wing_compaction_output_total[1h]))
sum by (mode) (increase(wing_compactions_total{outcome="applied"}[1h]))
```

格式合规率只在有响应的窗口有定义。生成与最终换入可能落在不同窗口，分别查看其分布。进程指标可用于监控趋势，持久审计还需要保留相应记录。

## 本地性能复测

从仓库根目录运行。基准使用隔离临时目录、本机 Gateway、假 Provider 和固定合成数据。

```sh
uv sync --locked --no-install-package wing-cli
uv run --no-sync python scripts/perf/bench_memory.py --quick --out /tmp/wing-memory-quick.json
uv run --no-sync python scripts/perf/bench_memory.py --out /tmp/wing-memory-full.json
uv run --no-sync python scripts/perf/bench_memory.py --long-zh --out /tmp/wing-memory-long-zh.json
```

完整档用 10 万条短记录测量列表、关键词搜索、详情和后台追赶。首轮单路分页包含稀有词、热词、5/10/100 条页、深页、时间及工作目录过滤。混合负载在 1 路与 8 路交替查询摘要和三种来源的详情，并分别测量静止库和回填。JSON 保存逐请求耗时、p50/p95/p99、网关峰值 RSS、库文件大小、索引进度和加载情况。另有 60 道合成标注题在三种来源组合下评估前五条的命中。快速档用 500 条记录走同一路径。`--long-zh` 使用 500 条底库记录，测量 8192 汉字分词和 48 条高密度轨迹的并发回填。复测时在相同机器和 Python、SQLite 版本上运行，尽量避开其他高负载任务。
